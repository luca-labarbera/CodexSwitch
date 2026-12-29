use crate::{
    catalog::{keys, read},
    pool::valid_id,
    settings::{atomic, private_file},
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value as V, json};
use std::path::Path;
const FILE: &str = "chatgpt-account-pool.json";
pub(crate) fn state(dir: &Path) -> Result<V> {
    let path = dir.join(FILE);
    let data = if path.try_exists()? {
        read(&path)?
    } else {
        json!({"version":1,"accounts":{},"policy":{"enabled":false,"mode":"switch","strategy":"quota","sticky":true,"stickyLimit":50,"pausedAccountIds":[]},"sessions":{},"roundRobinCursor":0})
    };
    ensure!(
        data["version"] == 1 && data["accounts"].is_object() && data["policy"].is_object(),
        "invalid account settings"
    );
    Ok(data)
}
fn paused(v: &V, id: &str) -> bool {
    v["accounts"][id]["paused"] == true
        || v["policy"]["pausedAccountIds"]
            .as_array()
            .is_some_and(|ids| ids.iter().any(|k| k == id))
}
pub fn snapshot(dir: &Path) -> Result<V> {
    let data = state(dir)?;
    let policy = &data["policy"];
    let mut list = vec![];
    for (id, a) in data["accounts"].as_object().unwrap() {
        if !valid_id(id) || a["state"] != "active" {
            continue;
        }
        let label = a["label"].as_str().unwrap_or("ChatGPT");
        list.push(json!({"id":id,"label":label,"paused":paused(&data,id),"selected":policy["selectedAccountId"]==*id,
 "period":crate::quota::stored(&a["quota"]).best().map(|x|x.1),"status":a["subscription"]["status"],"remaining":crate::quota::stored(&a["quota"]).best().map(|x|x.0)}));
    }
    Ok(
        json!({"accounts":list,"sessionCount":data["sessions"].as_object().map_or(0,|m|m.len()),"enabled":policy["enabled"]==true,"strategy":policy["strategy"],"mode":policy["mode"]}),
    )
}
pub fn change(dir: &Path, op: &str, id: &str) -> Result<V> {
    let lock = private_file(&dir.join(".account-settings.lock"), false)?;
    lock.lock()?;
    let mut data = state(dir)?;
    match op {
        "add" => {
            ensure!(
                data["accounts"].as_object().unwrap().len() < 64,
                "account limit reached"
            );
            let name = id.trim();
            ensure!(
                !name.is_empty() && name.len() <= 120 && !name.chars().any(char::is_control),
                "invalid account label"
            );
            let id = format!("acct_{}", uuid::Uuid::new_v4().simple());
            let folder = dir.join("chatgpt-accounts").join(&id);
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder.create(&folder)?;
            data["accounts"][&id] = json!({"id":id,"label":name,"state":"active","paused":false,"createdAt":chrono::Utc::now().to_rfc3339(),"health":{"state":"healthy"},"subscription":{"status":"pending"}});
        }
        "mode" => {
            ensure!(matches!(id, "pool" | "switch" | "off"), "unknown mode");
            data["policy"]["enabled"] = json!(id != "off");
            data["policy"]["mode"] = json!(if id == "off" { "switch" } else { id });
        }
        "strategy" => {
            ensure!(
                matches!(id, "quota" | "round-robin" | "fill-first"),
                "unknown strategy"
            );
            data["policy"]["strategy"] = json!(id);
        }
        "pause" | "resume" | "select" | "remove" => {
            ensure!(
                valid_id(id) && data["accounts"][id]["state"] == "active",
                "account unavailable"
            );
            if op == "select" {
                ensure!(!paused(&data, id), "account paused");
                ensure!(
                    keys::discovery(dir)
                        && crate::auth::session(
                            &dir.join("chatgpt-accounts").join(id).join("auth.json")
                        )
                        .is_some(),
                    "login required"
                );
                data["policy"]["selectedAccountId"] = json!(id);
                data["policy"]["mode"] = json!("switch");
                data["policy"]["enabled"] = json!(true);
            } else {
                if op == "remove" {
                    data["accounts"].as_object_mut().unwrap().remove(id);
                } else {
                    data["accounts"][id]["paused"] = json!(op == "pause");
                }
                if let Some(ids) = data["policy"]["pausedAccountIds"].as_array_mut() {
                    ids.retain(|i| i != id);
                    if op == "pause" {
                        ids.push(json!(id))
                    }
                }
                if op != "resume" && data["policy"]["selectedAccountId"] == id {
                    data["policy"]["selectedAccountId"] = V::Null;
                    if data["policy"]["mode"] == "switch" {
                        data["policy"]["enabled"] = json!(false)
                    }
                }
            }
        }
        _ => bail!("unknown account operation"),
    }
    data["sessions"] = json!({});
    atomic(dir, FILE, &data)?;
    snapshot(dir)
}
pub async fn login(dir: &Path, id: &str) -> Result<()> {
    sign_in(dir, id, true).await
}
#[cfg(target_os = "macos")]
pub async fn browser_login(dir: &Path, id: &str) -> Result<()> {
    sign_in(dir, id, false).await
}
async fn sign_in(dir: &Path, id: &str, device: bool) -> Result<()> {
    ensure!(
        keys::host(dir) && keys::discovery(dir),
        "login unavailable for this profile"
    );
    let data = state(dir)?;
    ensure!(
        valid_id(id) && data["accounts"][id]["state"] == "active" && !paused(&data, id),
        "account unavailable"
    );
    let home = dir.join("chatgpt-accounts").join(id);
    ensure!(home.is_dir() && !home.is_symlink(), "invalid account home");
    let binary = "/Applications/Codex.app/Contents/Resources/codex";
    let mut cmd = tokio::process::Command::new(if !device && Path::new(binary).is_file() {
        binary
    } else {
        "codex"
    });
    cmd.arg("login");
    if device {
        cmd.arg("--device-auth");
    } else {
        cmd.stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
    }
    let status = cmd
        .env("CODEX_HOME", home)
        .env_remove("OPENAI_API_KEY")
        .env_remove("CODEX_API_KEY")
        .kill_on_drop(true)
        .status()
        .await
        .context("Codex client unavailable")?;
    ensure!(status.success(), "authentication failed");
    Ok(())
}
