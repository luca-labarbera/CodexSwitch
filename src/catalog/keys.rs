use super::*;
use std::io::{IsTerminal, Read};
pub fn discovery_setting(dir: &Path) -> Result<Option<bool>> {
    let path = dir.join("discovery-mode.json");
    match path.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
        Ok(_) => {}
    }
    let mode = read(&path)?;
    match (mode["version"].as_u64(), mode["discovery"].as_str()) {
        (Some(1), Some("enabled")) => Ok(Some(true)),
        (Some(1), Some("disabled")) => Ok(Some(false)),
        _ => anyhow::bail!("invalid discovery setting"),
    }
}
pub fn discovery_override() -> Option<bool> {
    if cfg!(test) {
        return None;
    }
    match std::env::var("CODEX_ROUTER_NO_DISCOVERY").as_deref() {
        Ok("1") => Some(false),
        Ok("0") => Some(true),
        _ => None,
    }
}
pub fn discovery(dir: &Path) -> bool {
    discovery_override().unwrap_or_else(|| discovery_setting(dir).is_ok_and(|v| v.unwrap_or(true)))
}
pub fn host(dir: &Path) -> bool {
    !cfg!(test)
        && std::env::var_os("BETTER_CODEX_STATE").is_none()
        && std::env::var_os("CODEX_SWITCH_STATE").is_none()
        && std::env::var_os("HOME")
            .is_some_and(|h| dir == PathBuf::from(h).join(".codex/codex-router"))
}
pub trait Vault {
    fn get(&self, service: &str) -> Option<String>;
    fn put(&self, service: &str, key: &str) -> Result<()>;
    fn delete(&self, service: &str) -> Result<()>;
}
pub struct System;
#[cfg(target_os = "macos")]
impl Vault for System {
    fn get(&self, service: &str) -> Option<String> {
        let data = security_framework::passwords::get_generic_password(service, "default").ok()?;
        String::from_utf8(data).ok()
    }
    fn put(&self, service: &str, key: &str) -> Result<()> {
        security_framework::passwords::set_generic_password(service, "default", key.as_bytes())
            .map_err(|_| anyhow::anyhow!("Keychain write failed"))
    }
    fn delete(&self, service: &str) -> Result<()> {
        security_framework::passwords::delete_generic_password(service, "default")
            .map_err(|_| anyhow::anyhow!("Keychain deletion failed"))
    }
}
#[cfg(not(target_os = "macos"))]
impl Vault for System {
    fn get(&self, _: &str) -> Option<String> {
        None
    }
    fn put(&self, _: &str, _: &str) -> Result<()> {
        anyhow::bail!("macOS required")
    }
    fn delete(&self, _: &str) -> Result<()> {
        anyhow::bail!("macOS required")
    }
}
fn clean(s: String) -> Option<String> {
    let s = s.trim();
    (!s.is_empty() && s.len() <= 16384 && s.bytes().all(|b| b.is_ascii_graphic()))
        .then(|| s.to_owned())
}
impl Credential {
    pub(super) fn resolve(&self, dir: &Path, vault: Option<&dyn Vault>) -> Option<String> {
        if !discovery(dir) {
            return None;
        }
        if host(dir)
            && let Some(key) = self
                .environment
                .iter()
                .find_map(|k| std::env::var(k).ok().and_then(clean))
        {
            return Some(key);
        }
        let files = std::iter::once(&self.file)
            .chain(self.legacy.iter())
            .filter(|f| Path::new(f).file_name() == Some(f.as_ref()));
        files
            .filter_map(|f| secret(&dir.join(f)).ok().and_then(clean))
            .next()
            .or_else(|| {
                self.services
                    .iter()
                    .find_map(|service| vault?.get(service).and_then(clean))
            })
    }
}
impl Catalog {
    pub fn dashboard_providers(&self) -> Vec<Value> {
        self.providers().into_iter().map(|p|{
            let id=p["id"].as_str().unwrap();
            let def=&self.providers[id];
            let oauth=crate::oauth::endpoint(id).is_some();
            let kind=if oauth{"oauth"}else if matches!(def.auth_mode.as_str(),"anonymous"|"per-model"){&def.auth_mode}else if def.keyless{"anonymous"}else{"api"};
            let configured=if oauth{crate::oauth::available(&self.dir,id)}else{def.keyless||kind=="anonymous"||p["enabled"]==true||def.credential.as_ref().is_some_and(|c|c.resolve(&self.dir,None).is_some())};
            let sources=if (def.kind=="openai-compatible"&&kind!="per-model")||id==crate::devin::ID {json!([{"id":id,"displayName":p["name"],"kind":"models-endpoint"}])}else{json!([])};
            json!({"id":id,"displayName":p["name"],"kind":kind,"configured":configured,"signIn":oauth,"action":if oauth{"Sign in"}else{"Add key"},"catalogSources":sources})
        }).collect()
    }
    pub fn dashboard_key(&self, id: &str, key: Option<String>) -> Result<Value> {
        ensure!(
            host(&self.dir) && discovery(&self.dir),
            "Enable credential access in Settings first"
        );
        let cred = self
            .providers
            .get(id)
            .and_then(|p| p.credential.as_ref())
            .context("No API key for this provider")?;
        ensure!(
            cred.resolve(&self.dir, None).is_none(),
            "This key is managed by a file or environment variable"
        );
        let svc = cred.services.first().context("No Keychain service")?;
        if let Some(key) = key {
            System.put(svc, &clean(key).context("Invalid key")?)?;
            self.set_provider(id, true)
        } else {
            self.set_provider(id, false)?;
            self.keychain(id, "delete")
        }
    }
    pub fn keychain(&self, id: &str, action: &str) -> Result<Value> {
        ensure!(
            host(&self.dir) && discovery(&self.dir),
            "Keychain unavailable for this profile"
        );
        let p = self.providers.get(id).context("unknown provider")?;
        let c = p
            .credential
            .as_ref()
            .context("provider does not use a key")?;
        let svc = c.services.first().context("no registered service")?;
        match action {
            "set" => {
                let mut key = String::new();
                ensure!(
                    !std::io::stdin().is_terminal(),
                    "provide a key over private stdin"
                );
                std::io::stdin().take(16386).read_to_string(&mut key)?;
                let key = clean(key).context("invalid key")?;
                System.put(svc, &key)?;
            }
            "delete" => System.delete(svc)?,
            "status" => {}
            _ => anyhow::bail!("expected set, status or delete"),
        }
        Ok(json!({"provider":id,"stored":System.get(svc).is_some()}))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[derive(Default)]
    struct Fake(std::cell::RefCell<HashMap<String, String>>);
    impl Vault for Fake {
        fn get(&self, k: &str) -> Option<String> {
            self.0.borrow().get(k).cloned()
        }
        fn put(&self, k: &str, v: &str) -> Result<()> {
            self.0.borrow_mut().insert(k.into(), v.into());
            Ok(())
        }
        fn delete(&self, k: &str) -> Result<()> {
            self.0.borrow_mut().remove(k);
            Ok(())
        }
    }
    #[test]
    fn precedence_and_discovery() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path();
        let v = Fake::default();
        let c = Credential {
            services: vec!["test".into()],
            file: "test.secret".into(),
            ..Default::default()
        };
        v.put("test", "fake-key").unwrap();
        assert_eq!(c.resolve(dir, Some(&v)).unwrap(), "fake-key");
        fs::write(dir.join("test.secret"), "fake-file").unwrap();
        assert_eq!(c.resolve(dir, Some(&v)).unwrap(), "fake-file");
        fs::write(
            dir.join("discovery-mode.json"),
            r#"{"version":1,"discovery":"disabled"}"#,
        )
        .unwrap();
        assert!(c.resolve(dir, Some(&v)).is_none());
        v.delete("test").unwrap();
        assert!(v.get("test").is_none());
    }
}
