//! Only return fields needed by the bundled dashboard.
use crate::{
    accounts, auth,
    bridge::text,
    catalog::{Catalog, keys, read},
    local, meter,
    server::App,
    settings::{self, OptionId},
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value as V, json};
use std::path::Path;
const DOCS: &str = "https://developers.openai.com/codex/app/";
fn home(dir: &Path) -> std::path::PathBuf {
    if keys::host(dir) {
        dir.parent().unwrap().into()
    } else {
        dir.join("isolated-home/.codex")
    }
}
fn pool(a: &App) -> Result<V> {
    let dir = &a.cat.dir;
    let s = accounts::snapshot(dir)?;
    let mut rows = json!({});
    let mut selected = None;
    for r in s["accounts"].as_array().unwrap() {
        let id = text(&r["id"]);
        if r["selected"] == true && s["enabled"] == true && s["mode"] != "pool" {
            selected = Some(id)
        }
        let path = dir.join("chatgpt-accounts").join(id).join("auth.json");
        let subscription = auth::dashboard_subscription(&path);
        let live = a.activity.lock().unwrap().profile_window(id);
        let windows=live.or_else(||Some((r["remaining"].as_u64()?,text(&r["period"])))).map(|(left,name)|json!({"limit":100,"remaining":left,"name":name,"windowDurationMins":match name{"5h"=>300,"weekly"=>10080,_=>43200}})).into_iter().collect::<Vec<_>>();
        rows[id] = json!({"id":id,"label":r["label"],"state":"active","paused":r["paused"],"subscription":subscription,"quota":{"windows":windows}});
    }
    Ok(
        json!({"version":1,"policy":{"mode":s["mode"],"enabled":s["enabled"],"strategy":s["strategy"],"selectedAccountId":selected},"accounts":rows,"sessions":{"count":s["sessionCount"]}}),
    )
}
fn vision(c: &Catalog) -> Result<V> {
    let mut v = local::vision_setting(c, "status")?;
    let mut paid = vec![];
    let mut native = vec![];
    for m in &c.listed {
        let id = text(&m["id"]);
        if c.supports_images(id) {
            let entry = json!({"slug":id,"displayName":c.name(id)});
            if m["owned_by"] == "openai" && !id.contains('/') {
                native.push(entry)
            } else {
                paid.push(entry)
            }
        }
    }
    v["paidEngines"] = json!(paid);
    v["nativeEngines"] = json!(native);
    if v["model"].is_string() {
        v["local"] = json!({"model":v["model"]})
    }
    if v["engine"].is_string() {
        v["resolvedEngineName"] = json!(c.name(text(&v["engine"])))
    }
    Ok(v)
}
fn snapshot(c: &Catalog) -> Result<V> {
    let d = &c.dir;
    let mut models = c.inventory();
    for m in &mut models {
        m["slug"] = m["id"].take();
        m["displayName"] = m["name"].take();
        m["enabled"] = m["available"].clone();
    }
    for m in &c.listed {
        let id = text(&m["id"]);
        if !id.contains('/') && !models.iter().any(|r| r["slug"] == id) {
            models.push(json!({"slug":id,"displayName":c.name(id),"provider":"openai","enabled":true,"visible":true,"native":true,"contextWindow":c.window(id),"inputModalities":if c.supports_images(id){vec!["text","image"]}else{vec!["text"]}}));
        }
    }
    let mut events = meter::recent(&d.join("usage-events.jsonl"));
    events.reverse();
    for row in &mut events {
        if let Some(o) = row.as_object_mut() {
            o.retain(|k, _| {
                matches!(
                    k.as_str(),
                    "model"
                        | "at"
                        | "provider"
                        | "status"
                        | "streamError"
                        | "inputTokens"
                        | "outputTokens"
                        | "totalTokens"
                        | "cachedInputTokens"
                        | "durationMs"
                        | "firstTokenMs"
                        | "responseStartMs"
                        | "retries"
                        | "meteringVersion"
                        | "toolResultBytesSaved"
                )
            });
        }
    }
    let bytes: u64 = events
        .iter()
        .filter_map(|v| v["toolResultBytesSaved"].as_u64())
        .sum();
    let settings = settings::snapshot(d);
    let config = std::fs::read_to_string(home(d).join("config.toml"))
        .ok()
        .and_then(|s| s.parse::<toml_edit::DocumentMut>().ok());
    let configured = config
        .as_ref()
        .and_then(|doc| doc.get("model_catalog_json")?.as_str())
        .is_some_and(|p| Path::new(p) == d.join("merged-models.json"));
    let selected = config.as_ref().and_then(|doc| doc.get("model")?.as_str());
    let sub = json!({"mode":"proven","enabled":[],"disabled":[]});
    let picker = json!({"hidden":models.iter().filter(|v|v["visible"]==false).map(|v|&v["slug"]).collect::<Vec<_>>()});
    let aging = json!({"enabled":settings["external"],"nativeEnabled":settings["native"],"environmentOverride":std::env::var("CODEX_ROUTER_TOOL_RESULT_AGING").as_deref()==Ok("0"),"stats":{"bytesSaved":bytes,"estimatedTokensSaved":bytes/4,"requests":events.len()}});
    let target = json!({"target":"codex","configured":configured,"active":configured,"signedRouting":configured,"selectedModel":selected,"enabledProviders":c.enabled,"providers":c.dashboard_providers(),"models":models,"usageEvents":events,"discovery":keys::discovery(d),"failover":settings["failover"],"modelSettings":{"picker":picker,"subagents":sub,"visionBridge":vision(c)?,"localModels":{},"toolResultAging":aging}});
    Ok(json!({"targets":{"codex":target}}))
}
fn sessions(dir: &Path) -> V {
    let mut seen = std::collections::HashSet::new();
    let rows=meter::recent(&home(dir).join("session_index.jsonl")).into_iter().filter_map(|r|{
 let id=uuid::Uuid::parse_str(text(&r["id"])).ok()?.to_string();
 if !seen.insert(id.clone()){return None}
 Some(json!({"id":id,"title":r["thread_name"].as_str().unwrap_or("Codex"),"updatedAt":text(&r["updated_at"]),"harnessId":"codex","archived":false,"resumable":true}))
 }).collect::<Vec<_>>();
    json!({"sessions":rows,"fetchedAt":chrono::Utc::now().to_rfc3339(),"counts":{"total":rows.len(),"codex":rows.len(),"deepcode":0,"archived":0}})
}
fn open(dir: &Path, url: &str) -> Result<V> {
    ensure!(keys::host(dir), "Unavailable in isolated mode");
    ensure!(
        std::process::Command::new("/usr/bin/open")
            .arg(url)
            .status()?
            .success(),
        "Could not open application"
    );
    Ok(V::Null)
}
pub async fn call(app: &App, method: &str, args: Vec<V>) -> Result<V> {
    let c = app.cat.current()?;
    let d = &c.dir;
    let arg = |i: usize| args.get(i).context("missing argument");
    let string = |i| arg(i)?.as_str().context("expected text");
    let flag = |i| arg(i)?.as_bool().context("expected a switch");
    let consent = "native-session-consent.json";
    match method {
        "getHealth" => Ok(app.health()),
        "getSnapshot" => snapshot(&c),
        "getProviders" => Ok(json!({"providers":c.dashboard_providers()})),
        "getProviderUsage" => app
            .usage
            .get_or_init(|| crate::tray_usage::Cache::start(d))
            .dashboard(&c),
        "getChatGptAccountPool" => pool(app),
        "getAccountUsage" => {
            let p = pool(app)?;
            let id = text(&p["policy"]["selectedAccountId"]);
            let r = &p["accounts"][id];
            let w = &r["quota"]["windows"][0];
            let (left, label) = if id.is_empty() {
                let activity = app.activity.lock().unwrap();
                let row = activity
                    .active
                    .values()
                    .rev()
                    .find(|r| r["provider"] == "openai")
                    .unwrap_or(&activity.last);
                (
                    if row["provider"] == "openai" {
                        crate::quota::display(row)
                    } else {
                        None
                    },
                    row["quotaWindow"].clone(),
                )
            } else {
                (w["remaining"].as_u64(), w["name"].clone())
            };
            let primary=left.filter(|n|*n<=100).map(|n|json!({"kind":"quota","label":label,"remainingPercent":n,"usedPercent":100-n,"windowDurationMins":match text(&label){"5h"=>300,"weekly"=>10080,_=>43200}}));
            Ok(
                json!({"primary":primary,"accountSelection":id,"fetchedAt":chrono::Utc::now().to_rfc3339()}),
            )
        }
        "getChatGptSession" => {
            let path = home(d).join("auth.json");
            let shared = read(&d.join(consent))
                .is_ok_and(|v| v["version"] == 1 && v["sharing"] == "enabled");
            Ok(
                json!({"sharing":if shared{"enabled"}else{"disabled"},"present":path.exists(),"session":if auth::session(&path).is_some(){"usable"}else{"unavailable"}}),
            )
        }
        "setChatGptSessionSharing" => {
            let on = flag(0)?;
            ensure!(!on || keys::discovery(d), "Enable credential access first");
            settings::atomic(
                d,
                consent,
                &json!({"version":1,"sharing":if on{"enabled"}else{"disabled"}}),
            )?;
            Ok(V::Null)
        }
        "setDiscovery" => {
            settings::atomic(
                d,
                "discovery-mode.json",
                &json!({"version":1,"discovery":if flag(0)?{"enabled"}else{"disabled"}}),
            )?;
            Ok(V::Null)
        }
        "setChatGptAccountPoolMode" => {
            let mode = string(0)?;
            if mode == "switch" {
                return accounts::change(d, "mode", "off");
            }
            ensure!(
                mode == "pool"
                    && keys::discovery(d)
                    && pool(app)?["accounts"]
                        .as_object()
                        .unwrap()
                        .values()
                        .any(|r| r["paused"] == false && r["subscription"]["usable"] == true),
                "Sign in to a saved account and enable credential access first"
            );
            accounts::change(d, "mode", "pool")
        }
        "setChatGptAccountPoolStrategy" => accounts::change(d, "strategy", string(0)?),
        "setChatGptAccountSelection" => match string(0)? {
            "auto" => accounts::change(d, "mode", "pool"),
            id => accounts::change(d, "select", id),
        },
        "setChatGptAccountPaused" => {
            accounts::change(d, if flag(1)? { "pause" } else { "resume" }, string(0)?)
        }
        "addChatGptSubscriptionAccount" => accounts::change(
            d,
            "add",
            match string(0)?.trim() {
                "" => "ChatGPT",
                name => name,
            },
        ),
        "removeChatGptSubscriptionAccount" => accounts::change(d, "remove", string(0)?),
        "loginChatGptSubscriptionAccount" => {
            accounts::browser_login(d, string(0)?).await?;
            Ok(V::Null)
        }
        "setToolResultAging" | "setNativeToolResultAging" | "setFailover" => {
            let opt = match method {
                "setFailover" => OptionId::Failover,
                "setToolResultAging" => OptionId::External,
                _ => OptionId::Native,
            };
            opt.set(d, flag(0)?)?;
            Ok(V::Null)
        }
        "setSignedRouting" => {
            crate::setup::connect(&c, flag(0)?)?;
            Ok(V::Null)
        }
        "setProviderEnabled" => c.set_provider(string(0)?, flag(1)?),
        "setPickerModel" => {
            ensure!(string(0)? != "*", "invalid model");
            c.set_model(string(0)?, flag(1)?)
        }
        "setPickerModels" => c.set_model("*", flag(0)?),
        "connectProvider" => {
            let id = string(0)?;
            let result = crate::oauth::command(d, id, "login").await?;
            ensure!(result["configured"] == true, "Sign-in incomplete");
            c.set_provider(id, true)
        }
        "saveProviderCredential" => c.dashboard_key(string(0)?, Some(string(1)?.into())),
        "removeProviderCredential" => c.dashboard_key(string(0)?, None),
        "discoverProviderModels" => {
            let id = string(0)?;
            let result = c.discover(id, None).await?;
            let rows = result["models"].as_array().context("invalid model list")?;
            let ids = |registered: Option<bool>| {
                rows.iter()
                    .filter(|m| registered.is_none_or(|b| m["registered"] == b))
                    .map(|m| &m["id"])
                    .collect::<Vec<_>>()
            };
            Ok(
                json!({"provider":id,"discovered":ids(None),"registered":ids(Some(true)),"unregistered":ids(Some(false)),"addable":ids(Some(false)),"blocked":{},"unavailable":[]}),
            )
        }
        "addProviderModels" => {
            let p = string(0)?;
            let ids = arg(1)?.as_array().context("missing models")?;
            ensure!(ids.len() <= 100, "Select up to 100 models");
            let result = c.discover(p, None).await?;
            for id in ids {
                let m = result["models"]
                    .as_array()
                    .context("invalid list")?
                    .iter()
                    .find(|m| m["id"] == *id)
                    .context("Model not advertised")?;
                app.cat.current()?.register(
                    p,
                    text(id),
                    m["context"].as_u64().unwrap_or(131072),
                    m["images"] == true,
                )?;
            }
            Ok(V::Null)
        }
        "getLocalModels" => {
            let list = local::action(&local::client()?, local::OLLAMA, false, "list", "").await;
            let running = list.is_ok();
            let inventory = c.inventory();
            let rows=list.unwrap_or_default()["models"].as_array().into_iter().flatten().map(|m|json!({"tag":m["id"],"sizeGb":m["size"].as_f64().map(|n|n/1e9),"installed":true,"enabled":inventory.iter().any(|v|v["provider"]=="local"&&v["upstream"]==m["id"]&&v["visible"]==true)})).collect::<Vec<_>>();
            Ok(
                json!({"runtime":{"running":running},"models":rows,"totalGb":rows.iter().filter_map(|m|m["sizeGb"].as_f64()).sum::<f64>()}),
            )
        }
        "controlLocalRuntime" if string(0)? == "start" => open(d, "/Applications/Ollama.app"),
        "setLocalModelEnabled" if !flag(1)? => {
            let rows = c.inventory();
            let id = string(0)?;
            let m = rows
                .iter()
                .find(|m| m["provider"] == "local" && m["upstream"] == id)
                .context("Model unavailable")?;
            c.set_model(text(&m["id"]), false)
        }
        "installLocalModel"
        | "uninstallLocalModel"
        | "benchmarkLocalModel"
        | "setLocalModelEnabled"
        | "benchmarkVisionModel"
        | "downloadVisionModel" => {
            let op = match method {
                "installLocalModel" | "downloadVisionModel" => "pull",
                "uninstallLocalModel" => "remove",
                "setLocalModelEnabled" => "publish",
                _ => "benchmark",
            };
            let mut args = vec!["local".into(), op.into(), string(0)?.into()];
            if op == "remove" {
                args.push("--yes".into())
            }
            local::cli(&c, args.into_iter()).await
        }
        "getVisionBridge" => vision(&c),
        "useLocalVisionModel" => local::vision_setting(&c, string(0)?),
        "setVisionBridgeEnabled" | "setVisionBridgeEngine" => {
            let v = vision(&c)?;
            let choice = if method == "setVisionBridgeEngine" {
                string(0)?
            } else if flag(0)? {
                text(&v["engine"])
            } else {
                return local::vision_setting(&c, "off");
            };
            ensure!(
                !choice.is_empty() && choice != "auto",
                "Choose an image reader first"
            );
            if choice == "local" {
                local::vision_setting(&c, text(&v["model"]))
            } else {
                local::vision_setting(&c, &format!("model={choice}"))
            }
        }
        "getHarnesses" => Ok(
            json!({"platform":"darwin","terminalAvailable":false,"harnesses":[{"id":"codex","displayName":"Codex","ownership":"openai","cliInstalled":Path::new("/Applications/Codex.app/Contents/Resources/codex").is_file(),"appInstalled":Path::new("/Applications/Codex.app").exists(),"configured":!c.listed.is_empty(),"canInstall":false,"docsUrl":DOCS}]}),
        ),
        "getContextSessions" => Ok(sessions(d)),
        "launchHarness" if string(0)? == "codex" && string(1)? == "app" => {
            open(d, "/Applications/Codex.app")
        }
        "openHarnessSession" if string(0)? == "codex" && string(2)? == "app" => open(
            d,
            &format!("codex://threads/{}", uuid::Uuid::parse_str(string(1)?)?),
        ),
        "openExternal" if string(0)? == DOCS => open(d, DOCS),
        _ => bail!("Unsupported dashboard command"),
    }
}

#[cfg(test)]
#[tokio::test]
async fn dashboard_isolated() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let d = tmp.path();
    Catalog::init(d)?;
    settings::atomic(
        d,
        "merged-models.json",
        &json!({"models":[{"slug":"gpt-demo","display_name":"GPT Demo","input_modalities":["image"]}]}),
    )?;
    let app = App::new(Catalog::load(d.into())?)?;
    let event = json!({"at":chrono::Utc::now().to_rfc3339(),"model":"gpt-demo","provider":"openai","inputTokens":82,"outputTokens":18,"status":200,"token":"private-test-string"});
    std::fs::write(d.join("usage-events.jsonl"), format!("{event}\n"))?;
    app.activity.lock().unwrap().last =
        json!({"provider":"openai","remaining":61,"quotaWindow":"5h"});
    let mut results = json!({});
    for method in [
        "getSnapshot",
        "getHealth",
        "getProviders",
        "getChatGptSession",
        "getChatGptAccountPool",
        "getAccountUsage",
        "getProviderUsage",
        "getContextSessions",
        "getHarnesses",
    ] {
        results[method] = call(&app, method, vec![]).await?;
    }
    let payload = results.to_string();
    assert!(
        !payload.contains("private-test-string") && !payload.contains(&app.cat.current()?.caller)
    );
    assert_eq!(
        results["getAccountUsage"]["primary"]["remainingPercent"],
        61
    );
    assert_eq!(
        results["getSnapshot"]["targets"]["codex"]["usageEvents"][0]["inputTokens"],
        82
    );
    assert_eq!(
        results["getProviderUsage"]["providers"][0]["last24hTokens"],
        100
    );
    assert!(
        call(&app, "openExternal", vec![json!("file:///")])
            .await
            .is_err()
    );
    assert!(call(&app, "setFailover", vec![json!("off")]).await.is_err());
    call(&app, "setFailover", vec![json!(false)]).await?;
    assert!(!OptionId::Failover.enabled(d));
    if let Some(path) = std::env::var_os("CODEX_SWITCH_TEST_FIXTURE") {
        std::fs::write(path, payload)?;
    }
    Ok(())
}
