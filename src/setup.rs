//! An explicit, reversible connection. Never replace another provider.
use crate::{
    catalog::{Catalog, read},
    settings::{atomic, private_file},
};
use anyhow::{Context, Result, ensure};
use std::{fs, io::Write, path::Path};
use toml_edit::{DocumentMut, table, value};
fn save(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_file_name(format!(".switch-{}", uuid::Uuid::new_v4()));
    let mut f = private_file(&tmp, true)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    drop(f);
    fs::rename(tmp, path)?;
    Ok(())
}
pub fn connect(cat: &Catalog, enable: bool) -> Result<()> {
    let home = cat.dir.parent().context("missing Codex home")?;
    let path = home.join("config.toml");
    ensure!(!path.is_symlink(), "configuration is a symlink");
    let lock = private_file(&cat.dir.join(".connect.lock"), false)?;
    lock.lock()?;
    let original = if path.try_exists()? {
        fs::read_to_string(&path)?
    } else {
        String::new()
    };
    let mut doc = original
        .parse::<DocumentMut>()
        .map_err(|_| anyhow::anyhow!("could not parse Codex configuration"))?;
    let key = "codex-switch";
    let url = format!("http://127.0.0.1:4202/_codex-router/{}/v1", cat.caller);
    let selected = doc.get("model_provider").and_then(|v| v.as_str());
    let catalog = cat.dir.join("merged-models.json");
    let file = catalog.to_str().context("invalid path")?;
    let active = selected == Some(key)
        && doc
            .get("model_providers")
            .and_then(|m| m.get(key))
            .and_then(|p| p.get("base_url"))
            .and_then(|s| s.as_str())
            == Some(&url);
    let prior = cat.dir.join("before-connect.toml");
    ensure!(
        doc.get("model_providers").is_none_or(|t| t.is_table()),
        "unsupported provider table"
    );
    if enable {
        if active {
            return Ok(());
        }
        ensure!(
            selected.is_none() || selected == Some("openai"),
            "a different model provider is configured"
        );
        ensure!(
            doc.get("model_catalog_json").is_none()
                && doc.get("openai_base_url").is_none()
                && doc
                    .get("model_providers")
                    .and_then(|v| v.get(key))
                    .is_none(),
            "custom routing already configured"
        );
        if cat.listed.is_empty() {
            let cache = read(&home.join("models_cache.json"))
                .context("Sign in to Codex and load the model picker first")?;
            ensure!(
                cache["models"]
                    .as_array()
                    .is_some_and(|v| !v.is_empty() && v.iter().all(|m| m["slug"].is_string())),
                "empty Codex cache"
            );
            let native = serde_json::json!({"models":cache["models"]});
            atomic(&cat.dir, "native-models.json", &native)?;
            atomic(&cat.dir, "merged-models.json", &native)?;
        }
        ensure!(
            !prior.exists(),
            "a previous connection backup already exists"
        );
        save(&prior, original.as_bytes())?;
        doc["model_provider"] = value(key);
        doc["model_catalog_json"] = value(file);
        if !doc.contains_key("model_providers") {
            doc["model_providers"] = table();
        }
        ensure!(
            doc["model_providers"].is_table(),
            "unsupported provider table"
        );
        doc["model_providers"][key] = table();
        let p = &mut doc["model_providers"][key];
        p["name"] = value("Codex Switch");
        p["base_url"] = value(url);
        p["wire_api"] = value("responses");
        p["requires_openai_auth"] = value(true);
        p["supports_websockets"] = value(true);
        p["supports_standalone_web_search"] = value(true);
    } else {
        ensure!(
            active && doc.get("model_catalog_json").and_then(|s| s.as_str()) == Some(file),
            "active provider is not managed by Codex Switch"
        );
        let old = fs::read_to_string(&prior)?
            .parse::<DocumentMut>()
            .map_err(|_| anyhow::anyhow!("invalid connection backup"))?;
        doc.remove("model_catalog_json");
        doc.remove("model_provider");
        if let Some(previous) = old.get("model_provider") {
            doc["model_provider"] = previous.clone();
        }
        let providers = doc["model_providers"]
            .as_table_mut()
            .context("invalid provider table")?;
        providers.remove(key);
        if providers.is_empty() && !old.contains_key("model_providers") {
            doc.remove("model_providers");
        }
    }
    save(&path, doc.to_string().as_bytes())?;
    if !enable {
        fs::rename(
            prior,
            cat.dir
                .join(format!("disconnected-{}.toml", uuid::Uuid::new_v4())),
        )?;
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reversible_connection_and_custom_provider_guard() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let dir = home.join("codex-router");
        Catalog::init(&dir).unwrap();
        let c = Catalog::load(dir).unwrap();
        let p = home.join("config.toml");
        fs::write(&p, "model_provider='third'\n").unwrap();
        assert!(connect(&c, true).is_err());
        assert_eq!(fs::read_to_string(&p).unwrap(), "model_provider='third'\n");
        fs::write(&p, "# hello\nmodel = 'my-model'\n[other]\nkey = 1\n").unwrap();
        fs::write(
            home.join("models_cache.json"),
            r#"{"models":[{"slug":"my-model"}]}"#,
        )
        .unwrap();
        connect(&c, true).unwrap();
        connect(&c, true).unwrap();
        let txt = fs::read_to_string(&p).unwrap();
        assert!(txt.contains("supports_websockets = true"));
        assert!(txt.contains("codex-switch") && txt.contains("# hello"));
        fs::write(&p, txt.replace("key = 1", "key = 2")).unwrap();
        connect(&c, false).unwrap();
        let txt = fs::read_to_string(&p).unwrap();
        assert!(txt.contains("key = 2") && !txt.contains(&c.caller));
    }
}
