use crate::{
    bridge::text,
    catalog::{Wire, keys, read},
    local::{bounded, client},
    settings::{atomic, private_file},
};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{Client, RequestBuilder, Url};
use serde_json::{Value as V, json};
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

const GOOGLE_ID: &str = "1071006060591-tmhssin2h21lcre235vtolojh4g403ep.apps.googleusercontent.com";
const KIMI_ID: &str = "17e5f671-d194-4dfb-9706-5516cb48c098";
const REDIRECT: &str = "http://localhost:51121/oauth-callback";
pub const GOOGLE: &str = "antigravity-oauth";
pub const KIMI: &str = "kimi-oauth";
pub const GROK: &str = "grok-oauth";
pub fn endpoint(id: &str) -> Option<(Wire, &'static str)> {
    match id {
        KIMI => Some((Wire::Chat, "https://api.kimi.com/coding/v1")),
        GROK => Some((Wire::Responses, "https://cli-chat-proxy.grok.com/v1")),
        crate::devin::ID => Some((Wire::Chat, crate::devin::BASE)),
        GOOGLE => Some((Wire::Chat, "https://cloudcode-pa.googleapis.com")),
        _ => None,
    }
}
fn profile(dir: &Path, id: &str) -> Result<PathBuf> {
    ensure!(keys::discovery(dir), "credential discovery disabled");
    let home = if keys::host(dir) {
        PathBuf::from(std::env::var_os("HOME").context("no home")?)
    } else {
        dir.join("isolated-home")
    };
    Ok(match id {
        crate::devin::ID => home.join(".local/share/devin/credentials.toml"),
        KIMI => home.join(".kimi-code/credentials/kimi-code.json"),
        GROK => home.join(".grok/auth.json"),
        GOOGLE => dir.join("antigravity-oauth.json"),
        _ => bail!("unknown OAuth provider"),
    })
}
fn record(path: &Path, id: &str) -> Result<V> {
    if id == crate::devin::ID {
        return Ok(json!({"access_token":crate::devin::token(path)?,"expires_at":4102444800u64}));
    }
    let value = read(path)?;
    if id == GROK {
        let v = value
            .as_object()
            .and_then(|o| {
                o.iter()
                    .find(|(k, v)| k.starts_with("https://auth.x.ai::") && v["key"].is_string())
            })
            .context("missing Grok session")?
            .1;
        return Ok(json!({"access_token":v["key"],"expires_at":v["expires_at"]}));
    }
    Ok(value)
}
fn expires(v: &V) -> i64 {
    let x = &v["expires_at"];
    if let Some(n) = x.as_i64() {
        if n > 10_000_000_000 { n / 1000 } else { n }
    } else {
        chrono::DateTime::parse_from_rfc3339(text(x)).map_or(0, |t| t.timestamp())
    }
}
pub fn available(dir: &Path, id: &str) -> bool {
    profile(dir, id)
        .and_then(|p| record(&p, id))
        .is_ok_and(|v| !text(&v["access_token"]).trim().is_empty())
}
pub struct Session {
    pub token: String,
    pub project: String,
    device: Option<String>,
}
impl Session {
    pub fn apply(
        &self,
        r: RequestBuilder,
        id: &str,
        model: &str,
        thread: Option<&str>,
    ) -> RequestBuilder {
        let r = r.bearer_auth(&self.token);
        match id {
            KIMI => kimi_headers(r, self.device.as_deref().unwrap_or_default()),
            GROK => {
                let sid = thread
                    .map(|t| format!("{:x}", Sha256::digest(t.as_bytes())))
                    .unwrap_or_else(|| Uuid::new_v4().to_string());
                r.header("x-xai-token-auth", "xai-grok-cli")
                    .header("x-authenticateresponse", "authenticate-response")
                    .header("x-grok-client-mode", "headless")
                    .header("x-grok-client-identifier", "grok-shell")
                    .header("x-grok-client-version", env!("CARGO_PKG_VERSION"))
                    .header("x-grok-model-override", model)
                    .header("x-grok-session-id", &sid)
                    .header("x-grok-conv-id", &sid)
                    .header("x-grok-req-id", Uuid::new_v4().to_string())
                    .header("x-grok-agent-id", Uuid::new_v4().to_string())
                    .header("x-grok-turn-idx", "1")
            }
            _ => r.header("accept", "text/event-stream"),
        }
    }
}
fn kimi_headers(r: RequestBuilder, device: &str) -> RequestBuilder {
    r.header(
        "user-agent",
        concat!("codex-switch/", env!("CARGO_PKG_VERSION")),
    )
    .header("x-msh-platform", "codex")
    .header("x-msh-version", env!("CARGO_PKG_VERSION"))
    .header("x-msh-device-model", std::env::consts::ARCH)
    .header("x-msh-os-version", std::env::consts::OS)
    .header("x-msh-device-id", device)
}
async fn cli(program: &str, args: &[&str], interactive: bool) -> Result<()> {
    ensure!(!cfg!(test), "external login disabled during tests");
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args).kill_on_drop(true).env_remove("XAI_API_KEY");
    if !interactive {
        use std::process::Stdio;
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
    }
    let exit = tokio::time::timeout(
        Duration::from_secs(if interactive { 300 } else { 30 }),
        cmd.status(),
    )
    .await??;
    ensure!(exit.success(), "official client did not authenticate");
    Ok(())
}
fn google_id() -> String {
    std::env::var("ANTIGRAVITY_CLIENT_ID").unwrap_or_else(|_| GOOGLE_ID.to_owned())
}
async fn exchange(
    client: &Client,
    endpoint: &str,
    params: &[(&str, &str)],
    device: Option<&str>,
    mut existing: V,
) -> Result<V> {
    let mut request = client
        .post(endpoint)
        .timeout(Duration::from_secs(30))
        .form(params);
    if let Some(d) = device {
        request = kimi_headers(request, d)
    }
    let answer = bounded(request.send().await?, 128 * 1024).await?;
    let ttl = answer["expires_in"]
        .as_i64()
        .filter(|v| (1..=31536000).contains(v))
        .context("invalid token lifetime")?;
    ensure!(
        !text(&answer["access_token"]).is_empty(),
        "missing access token"
    );
    if !text(&answer["refresh_token"]).is_empty() {
        existing["refresh_token"] = answer["refresh_token"].clone()
    }
    ensure!(
        !text(&existing["refresh_token"]).is_empty(),
        "missing refresh token"
    );
    existing["access_token"] = answer["access_token"].clone();
    existing["expires_at"] = json!(chrono::Utc::now().timestamp() + ttl);
    existing["expires_in"] = json!(ttl);
    Ok(existing)
}
pub async fn resolve(
    dir: &Path,
    id: &str,
    client: &Client,
    token_url: Option<&str>,
) -> Result<Session> {
    let path = profile(dir, id)?;
    let device = if id == KIMI {
        let s =
            std::fs::read_to_string(path.parent().unwrap().parent().unwrap().join("device_id"))?;
        ensure!(!s.trim().is_empty(), "missing device ID");
        Some(s.trim().to_owned())
    } else {
        None
    };
    let mut v = record(&path, id)?;
    let now = || chrono::Utc::now().timestamp();
    if expires(&v) <= now() + 90 {
        let lock = private_file(&dir.join(format!(".{id}.refresh.lock")), false)?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(35);
        loop {
            match lock.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) => {
                    ensure!(tokio::time::Instant::now() < deadline, "refresh busy");
                    tokio::time::sleep(Duration::from_millis(100)).await
                }
                Err(e) => return Err(e.into()),
            }
        }
        v = record(&path, id)?;
        if expires(&v) <= now() + 90 {
            let renewed = async {
                if id == GROK {
                    ensure!(keys::host(dir), "interactive login required");
                    cli("grok", &["models"], false).await?;
                    return record(&path, id);
                }
                let refresh = v["refresh_token"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .context("login required")?;
                let gid = google_id();
                let client_id = if id == KIMI { KIMI_ID } else { &gid };
                let mut params = vec![
                    ("client_id", client_id),
                    ("grant_type", "refresh_token"),
                    ("refresh_token", refresh),
                ];
                let secret;
                if id == GOOGLE {
                    ensure!(
                        v["session_source"] != "agy-keychain",
                        "refresh using account owner"
                    );
                    secret = std::env::var("ANTIGRAVITY_CLIENT_SECRET")?;
                    params.push(("client_secret", &secret));
                }
                let url = if cfg!(test) {
                    token_url.context("test refresh requires a mock")?
                } else if id == GOOGLE {
                    "https://oauth2.googleapis.com/token"
                } else {
                    "https://auth.kimi.com/api/oauth/token"
                };
                let refreshed =
                    exchange(client, url, &params, device.as_deref(), v.clone()).await?;
                let latest = record(&path, id)?;
                if latest != v {
                    return Ok(latest);
                }
                atomic(
                    path.parent().unwrap(),
                    path.file_name().unwrap().to_str().unwrap(),
                    &refreshed,
                )?;
                Ok(refreshed)
            }
            .await;
            match renewed {
                Ok(new) => v = new,
                Err(_) if expires(&v) > now() => {}
                Err(e) => return Err(e),
            }
        }
    }
    ensure!(
        expires(&v) > now() && !text(&v["access_token"]).is_empty(),
        "expired session"
    );
    Ok(Session {
        token: text(&v["access_token"]).into(),
        project: text(&v["project_id"]).into(),
        device,
    })
}
fn callback(target: &str, state: &str) -> Result<String> {
    let url = Url::parse(&format!("http://localhost:51121{target}"))?;
    ensure!(
        url.path() == "/oauth-callback" && url.host_str() == Some("localhost"),
        "unexpected callback"
    );
    let param = |name: &str| {
        url.query_pairs()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.into_owned())
    };
    ensure!(
        param("state").as_deref() == Some(state),
        "invalid callback state"
    );
    param("code")
        .filter(|c| !c.is_empty())
        .context("authorization refused")
}
async fn google_login(dir: &Path) -> Result<()> {
    let secret = std::env::var("ANTIGRAVITY_CLIENT_SECRET")?;
    let gid = google_id();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:51121").await?;
    let state = Uuid::new_v4().to_string();
    let verifier = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let mut url = Url::parse("https://accounts.google.com/o/oauth2/v2/auth")?;
    let scope = [
        "cloud-platform",
        "userinfo.email",
        "userinfo.profile",
        "cclog",
        "experimentsandconfigs",
    ]
    .map(|s| format!("https://www.googleapis.com/auth/{s}"))
    .join(" ");
    url.query_pairs_mut().extend_pairs([
        ("client_id", gid.as_str()),
        ("response_type", "code"),
        ("redirect_uri", REDIRECT),
        ("scope", &scope),
        ("code_challenge", &challenge),
        ("code_challenge_method", "S256"),
        ("state", &state),
        ("access_type", "offline"),
        ("prompt", "consent"),
    ]);
    eprintln!("Apri il link per accedere a Google\n{url}");
    let code=tokio::time::timeout(Duration::from_secs(300),async{
 loop{
 let (mut socket,_)=listener.accept().await?;
 let mut buf=vec![0;16384];let mut len=0;
 while len<buf.len()&&!buf[..len].contains(&b'\n'){
 let Ok(Ok(n))=tokio::time::timeout(Duration::from_secs(3),socket.read(&mut buf[len..])).await else{break};
 if n==0{break}len+=n;
 }
 let line=std::str::from_utf8(&buf[..len]).unwrap_or_default();
 let Some(target)=line.strip_prefix("GET ").and_then(|s|s.split_once(' ')).map(|p|p.0)else{continue};
 let Ok(code)=callback(target,&state)else{let _=socket.write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n").await;continue};
 let _=socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\nTorna a Codex Switch.").await;
 return Ok::<_,anyhow::Error>(code)
 }
 }).await??;
    let token = exchange(
        &client()?,
        "https://oauth2.googleapis.com/token",
        &[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("client_id", &gid),
            ("client_secret", &secret),
            ("code_verifier", &verifier),
            ("redirect_uri", REDIRECT),
        ],
        None,
        json!({}),
    )
    .await?;
    atomic(dir, "antigravity-oauth.json", &token)
}
pub async fn command(dir: &Path, id: &str, op: &str) -> Result<V> {
    let path = profile(dir, id)?;
    match op {
        "login" => {
            ensure!(keys::host(dir), "login unavailable for isolated profiles");
            match id {
                crate::devin::ID => cli("devin", &["auth", "login"], true).await?,
                GOOGLE => google_login(dir).await?,
                KIMI => cli("kimi", &["login"], true).await?,
                GROK => cli("grok", &["login", "--oauth"], true).await?,
                _ => bail!("unsupported provider"),
            }
        }
        "refresh" => {
            let _ = resolve(dir, id, &client()?, None).await?;
        }
        "status" => {}
        _ => bail!("expected login, refresh or status"),
    }
    let v = record(&path, id).unwrap_or_default();
    Ok(
        json!({"provider":id,"configured":!text(&v["access_token"]).is_empty(),"valid":expires(&v)>chrono::Utc::now().timestamp()}),
    )
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn oauth_callback_must_match_state() {
        assert_eq!(
            callback("/oauth-callback?state=ok&code=c", "ok").unwrap(),
            "c"
        );
        assert!(callback("/oauth-callback?state=wrong&code=c", "ok").is_err());
        assert!(callback("/other?state=ok&code=c", "ok").is_err());
    }
}
