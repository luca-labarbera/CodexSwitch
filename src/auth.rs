use crate::catalog::{Catalog, read};
use axum::http::{HeaderMap, StatusCode};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::Value;
use subtle::ConstantTimeEq;

pub fn leaf<'a>(path: &'a str, caller: &str) -> Option<&'a str> {
    let (candidate, route) = path.strip_prefix("/_codex-router/")?.split_once('/')?;
    bool::from(candidate.as_bytes().ct_eq(caller.as_bytes())).then_some(route)
}
fn claims(token: &str) -> Option<Value> {
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(token.split('.').nth(1)?).ok()?).ok()
}

pub(crate) fn session(path: &std::path::Path) -> Option<(String, Option<String>)> {
    profile_session(path, None)
}

fn profile_session(
    path: &std::path::Path,
    supplied: Option<&str>,
) -> Option<(String, Option<String>)> {
    let auth = read(path).ok()?;
    let tokens = &auth["tokens"];
    let token = tokens["access_token"].as_str()?;
    let saved = claims(token)?;
    let account = tokens["account_id"].as_str();
    let now = chrono::Utc::now().timestamp();
    // Only the same Codex login can supersede the selected profile's snapshot.
    if let Some(new) = supplied.filter(|s| *s != token)
        && let Some(live) = claims(new)
        && live["exp"].as_i64().is_some_and(|exp| exp > now)
        && matches!((live["iat"].as_i64(), saved["iat"].as_i64()), (Some(a), Some(b)) if a > b)
        && ["session_id", "sub"].iter().all(|k| {
            saved[k]
                .as_str()
                .is_some_and(|v| !v.is_empty() && live[k] == v)
        })
        && account.is_some_and(|id| {
            !id.is_empty() && live["https://api.openai.com/auth"]["chatgpt_account_id"] == id
        })
    {
        return Some((format!("Bearer {new}"), account.map(str::to_owned)));
    }
    (saved["exp"].as_i64()? > now).then(|| (format!("Bearer {token}"), account.map(str::to_owned)))
}

// Display only. Routing and authentication never use names or email addresses.
#[cfg(target_os = "macos")]
pub(crate) fn dashboard_subscription(path: &std::path::Path) -> Value {
    let auth = read(path).unwrap_or_default();
    let tokens = &auth["tokens"];
    let decode = |key: &str| tokens[key].as_str().and_then(claims).unwrap_or_default();
    let access = decode("access_token");
    let identity = decode("id_token");
    let profile = &access["https://api.openai.com/profile"];
    let sources = [&identity, profile, &access];
    let field = |key: &'static str| {
        sources
            .iter()
            .filter_map(move |s| s[key].as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 320 && !s.chars().any(char::is_control))
    };
    let email = field("email").find(|s| {
        !s.contains(char::is_whitespace)
            && s.split_once('@').is_some_and(|(local, domain)| {
                !local.is_empty() && domain.contains('.') && !domain.contains('@')
            })
    });
    let username = ["preferred_username", "username", "name"]
        .into_iter()
        .find_map(|k| field(k).next());
    let usable = access["exp"]
        .as_i64()
        .is_some_and(|t| t > chrono::Utc::now().timestamp());
    serde_json::json!({"email":email,"username":username,"usable":usable,"expired":!usable && path.exists()})
}

pub fn native(
    c: &Catalog,
    headers: &HeaderMap,
    pool: &crate::pool::Pool,
) -> Result<(HeaderMap, bool, Option<String>), StatusCode> {
    let missing = StatusCode::UNAUTHORIZED;
    let unavailable = StatusCode::SERVICE_UNAVAILABLE;
    let mut out = HeaderMap::new();
    for name in [
        "openai-beta",
        "originator",
        "session_id",
        "session-id",
        "thread-id",
        "x-client-request-id",
        "x-codex-beta-features",
        "x-codex-installation-id",
        "x-codex-parent-thread-id",
        "x-codex-turn-metadata",
        "x-codex-turn-state",
        "x-codex-window-id",
        "x-oai-attestation",
        "x-openai-subagent",
        "x-responsesapi-include-timing-metrics",
    ] {
        if let Some(h) = headers.get(name) {
            out.insert(name, h.clone());
        }
    }
    let supplied = headers
        .get("authorization")
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.split_once(' '))
        .filter(|(kind, v)| {
            kind.eq_ignore_ascii_case("bearer")
                && !v.trim().is_empty()
                && v.trim() != c.caller
                && v.trim() != c.internal
        });
    // A damaged policy must not silently route a selected account through the client.
    let discovery = if let Some(enabled) =
        crate::catalog::keys::discovery_setting(&c.dir).map_err(|_| unavailable)?
    {
        enabled && crate::catalog::keys::discovery_override() != Some(false)
    } else {
        // Legacy installations without saved routing may use the caller's own session.
        if crate::accounts::state(&c.dir).map_err(|_| unavailable)?["policy"]["enabled"] != false
            || c.dir
                .join("chatgpt-profile-switch.json")
                .try_exists()
                .map_err(|_| unavailable)?
        {
            return Err(unavailable);
        }
        false
    };
    let mut pair = None;
    let mut account = None;
    if let Some((_, bearer)) = supplied
        && discovery
    {
        let state = crate::accounts::state(&c.dir).map_err(|_| unavailable)?;
        let policy = &state["policy"];
        if !policy["enabled"].is_boolean() {
            return Err(unavailable);
        }
        let path = c.dir.join("chatgpt-profile-switch.json");
        let profile = if path.try_exists().map_err(|_| unavailable)? {
            let v = read(&path).map_err(|_| unavailable)?;
            if !v["pending"].is_boolean() {
                return Err(unavailable);
            }
            v
        } else {
            Value::Null
        };
        let pin = if profile["pending"] == true {
            Some(profile["desired"].as_str().ok_or(unavailable)?)
        } else {
            None
        };
        if policy["enabled"] == true
            && policy["mode"] == "switch"
            && let Some(desired) = pin
            && policy["selectedAccountId"] != desired
        {
            return Err(unavailable);
        }
        if pin.is_some() || policy["enabled"] == true {
            let (id, credentials) = pool
                .select(&state, pin, headers, |id| {
                    profile_session(
                        &c.dir.join("chatgpt-accounts").join(id).join("auth.json"),
                        Some(bearer.trim()),
                    )
                })
                .ok_or(unavailable)?;
            account = Some(id);
            pair = Some(credentials);
        }
    }
    if let Some((_, token)) = supplied {
        if pair.is_none() {
            pair = Some((
                format!("Bearer {}", token.trim()),
                headers
                    .get("chatgpt-account-id")
                    .and_then(|x| x.to_str().ok())
                    .map(str::to_owned),
            ))
        }
    } else if discovery {
        let marker = read(&c.dir.join("native-session-consent.json")).unwrap_or_default();
        if std::env::var("CODEX_ROUTER_NATIVE_SESSION_FALLBACK").map_or(
            marker["version"] == 1 && marker["sharing"] == "enabled",
            |v| v == "1",
        ) {
            let path = if crate::catalog::keys::host(&c.dir) {
                c.dir.parent().ok_or(missing)?.join("auth.json")
            } else {
                c.dir.join("isolated-home/.codex/auth.json")
            };
            pair = session(&path);
        }
    }
    let (token, id) = pair.ok_or(missing)?;
    out.insert("authorization", token.parse().map_err(|_| missing)?);
    if let Some(id) = id {
        out.insert("chatgpt-account-id", id.parse().map_err(|_| missing)?);
    }
    Ok((out, supplied.is_none(), account))
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn dashboard_only_exposes_display_fields() {
    use serde_json::json;
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("auth.json");
    let jwt = |v: Value| format!("header.{}.private", URL_SAFE_NO_PAD.encode(v.to_string()));
    let mut tokens = json!({"id_token":jwt(json!({"email":" demo@example.com ","preferred_username":"demo","sub":"private"})),"access_token":jwt(json!({"exp":1,"https://api.openai.com/profile":{"email":"alt@example.com"}}))});
    let display = |tokens: &Value| {
        std::fs::write(&file, json!({"tokens":tokens}).to_string()).unwrap();
        dashboard_subscription(&file)
    };
    assert_eq!(
        display(&tokens),
        json!({"email":"demo@example.com","username":"demo","usable":false,"expired":true})
    );
    tokens["id_token"] = json!("invalid");
    assert_eq!(display(&tokens)["email"], "alt@example.com");
    tokens["access_token"] = json!(jwt(
        json!({"name":"Example","exp":chrono::Utc::now().timestamp()+3600})
    ));
    assert_eq!(
        display(&tokens),
        json!({"email":null,"username":"Example","usable":true,"expired":false})
    );
}
