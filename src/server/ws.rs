//! One authenticated upstream connection per Codex socket. Only the handshake
//! can fall back to HTTP. Once a frame is sent, never replay it here.
use super::*;
use anyhow::{Result, ensure};
mod ingress;
use axum::http::request::Parts;
use hyper_util::rt::TokioIo;
use ingress::Ingress;
use tungstenite::protocol::Role;
type Client = WebSocketStream<Ingress<TokioIo<hyper::upgrade::Upgraded>>>;
use futures_util::SinkExt;
use tokio::time::timeout;
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config,
    tungstenite::{self, Message as Up, client::IntoClientRequest, protocol::WebSocketConfig},
};

type Remote = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;
const CLIENT_LIMIT: usize = 96 * 1024 * 1024;
const REMOTE_LIMIT: usize = 32 * 1024 * 1024;

type Chat = [u8; 32];
#[derive(Default)]
pub(super) struct LargeChats(
    std::sync::Mutex<std::collections::VecDeque<(Chat, std::time::Instant)>>,
);
impl LargeChats {
    fn remember(&self, chat: Option<Chat>) {
        if let Some(key) = chat {
            let mut chats = self.0.lock().unwrap();
            chats.retain(|(id, _)| *id != key);
            if chats.len() == 64 {
                chats.pop_front();
            }
            chats.push_back((key, std::time::Instant::now()));
        }
    }
    fn prefer_http(&self, chat: Option<Chat>) -> bool {
        chat.is_some_and(|key| {
            self.0
                .lock()
                .unwrap()
                .iter()
                .any(|(id, t)| *id == key && t.elapsed() < Duration::from_secs(300))
        })
    }
}
fn chat_id(h: &HeaderMap, meta: &V) -> Option<Chat> {
    use sha2::{Digest, Sha256};
    let id = ["thread-id", "session-id", "session_id"]
        .into_iter()
        .find_map(|k| h.get(k).filter(|v| !v.is_empty()).map(|v| v.as_bytes()))
        .or_else(|| {
            meta["thread_id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::as_bytes)
        })?;
    Some(Sha256::digest(id).into())
}
const SEND: Duration = Duration::from_secs(30);

fn fallback() -> Response {
    (StatusCode::UPGRADE_REQUIRED, [("connection", "close")]).into_response()
}
fn model_route(cat: &Catalog, model: &str) -> Option<catalog::Route> {
    if !model.starts_with("gpt-") || model == "gpt-image-2" || resolve_model(cat, model) != model {
        return None;
    }
    cat.route(model, false)
        .ok()
        .filter(|r| r.wire == Wire::Native)
}

// A socket must not silently survive a profile switch or revocation.
fn policy(cat: &Catalog) -> [Option<std::time::SystemTime>; 4] {
    [
        "discovery-mode.json",
        "chatgpt-account-pool.json",
        "chatgpt-profile-switch.json",
        "native-session-consent.json",
    ]
    .map(|name| cat.dir.join(name).metadata().ok()?.modified().ok())
}
struct Session {
    app: Arc<App>,
    chat: Option<Chat>,
    cat: Arc<Catalog>,
    policy: [Option<std::time::SystemTime>; 4],
    profile: Option<(std::path::PathBuf, Option<std::time::SystemTime>)>,
    account: Option<String>,
    scope: crate::quota::Scope,
    quota: crate::quota::Windows,
    headers: HeaderMap,
    substitute: bool,
    model: String,
}

pub(super) async fn upgrade(app: Arc<App>, cat: Arc<Catalog>, mut parts: Parts) -> Response {
    if parts.headers.contains_key("origin") || parts.headers.contains_key("sec-fetch-site") {
        return err(403, "Browser requests denied");
    }
    let Some(meta) = parts
        .headers
        .get("x-codex-turn-metadata")
        .and_then(|v| serde_json::from_slice::<V>(v.as_bytes()).ok())
    else {
        return fallback();
    };
    let chat = chat_id(&parts.headers, &meta);
    if app.large_chats.prefer_http(chat) {
        return fallback();
    }
    let model = bridge::text(&meta["model"]);
    let Some(route) = model_route(&cat, model) else {
        return fallback();
    };
    let Some(upgrade) = parts.extensions.remove::<hyper::upgrade::OnUpgrade>() else {
        return fallback();
    };
    let request = axum::http::Request::from_parts(parts, ());
    let Ok(mut response) =
        tungstenite::handshake::server::create_response_with_body(&request, Body::empty)
    else {
        return fallback();
    };
    let (parts, _) = request.into_parts();
    let Ok(slot) = app.sockets.clone().try_acquire_owned() else {
        return fallback();
    };
    let stamp = policy(&cat);
    let Ok((mut headers, substitute, account)) = auth::native(&cat, &parts.headers, &app.pool)
    else {
        return fallback();
    };
    let profile = account
        .as_ref()
        .map(|id| cat.dir.join("chatgpt-accounts").join(id).join("auth.json"))
        .or_else(|| substitute.then(|| cat.dir.parent().unwrap_or(&cat.dir).join("auth.json")))
        .map(|path| {
            let time = path.metadata().and_then(|m| m.modified()).ok();
            (path, time)
        });
    let scope = native_scope(&headers, account.as_deref());
    for name in [
        "user-agent",
        "x-codex-exclude-stream-fields",
        "x-codex-exclude",
    ] {
        if let Some(value) = parts.headers.get(name) {
            headers.insert(name, value.clone());
        }
    }
    // Never use a host, redirect, or URL supplied by the caller.
    let url = format!("{}/responses", route.base.replacen("https://", "wss://", 1));
    #[cfg(test)]
    let url = match app.mock.as_ref() {
        Some(base) if url == "wss://chatgpt.com/backend-api/codex/responses" => {
            format!("{}/responses", base.replace("http://", "ws://"))
        }
        _ => return fallback(),
    };
    let Ok(mut request) = url.into_client_request() else {
        return fallback();
    };
    request.headers_mut().extend(headers);
    let config = WebSocketConfig::default()
        .read_buffer_size(16384)
        .write_buffer_size(0)
        .max_frame_size(Some(REMOTE_LIMIT))
        .max_message_size(Some(REMOTE_LIMIT));
    let (remote, reply) = match timeout(
        Duration::from_secs(8),
        connect_async_with_config(request, Some(config), true),
    )
    .await
    {
        Ok(Ok(pair)) => pair,
        Ok(Err(tungstenite::Error::Http(res))) => {
            if let Some(id) = &account {
                app.pool.observe(id, res.status().as_u16(), res.headers())
            }
            return fallback();
        }
        _ => return fallback(),
    };
    let mut quota = account
        .as_deref()
        .map(|id| crate::quota::cached(&cat.dir, id))
        .unwrap_or_default();
    quota.merge(crate::quota::headers(reply.headers()));
    let mut trace = HeaderMap::new();
    for key in ["session-id", "session_id", "thread-id"] {
        if let Some(v) = parts.headers.get(key) {
            trace.insert(key, v.clone());
        }
    }
    let session = Session {
        app,
        cat,
        policy: stamp,
        chat,
        profile,
        account,
        scope,
        quota,
        headers: trace,
        substitute,
        model: model.into(),
    };
    tokio::spawn(async move {
        let _slot = slot;
        let Ok(io) = upgrade.await else { return };
        let reader = Ingress::new(TokioIo::new(io), session.app.ws_budget.clone());
        let config = WebSocketConfig::default()
            .max_frame_size(Some(CLIENT_LIMIT))
            .max_message_size(Some(CLIENT_LIMIT))
            .read_buffer_size(16384)
            .write_buffer_size(0);
        let client = WebSocketStream::from_raw_socket(reader, Role::Server, Some(config)).await;
        let _ = session.relay(client, remote).await;
    });
    for key in [
        "x-codex-turn-state",
        "x-request-id",
        "x-models-etag",
        "x-reasoning-included",
        "x-server-model",
    ] {
        if let Some(v) = reply.headers().get(key) {
            response.headers_mut().insert(key, v.clone());
        }
    }
    response
}

#[derive(serde::Deserialize)]
struct Command {
    #[serde(rename = "type")]
    kind: String,
    model: Option<String>,
    generate: Option<bool>,
}
enum Progress {
    Streaming,
    Finished,
    Failed,
}
impl Session {
    fn prepare(&self, data: Bytes, model: &str, generate: bool) -> Result<(Up, Option<Turn>)> {
        let current = self.app.cat.current()?;
        ensure!(
            Arc::ptr_eq(&current, &self.cat)
                && policy(&current) == self.policy
                && model_route(&current, model).is_some(),
            "routing changed"
        );
        if let Some((path, time)) = &self.profile {
            ensure!(
                path.metadata().and_then(|m| m.modified()).ok() == *time,
                "login changed"
            );
        }
        let permit = self.app.slots.clone().try_acquire_owned()?;
        let size = data.len();
        let (data, images) = crate::image_replay::reduce(data)?;
        let envelope = serde_json::from_slice::<crate::replay::Envelope>(&data)?;
        let plan = crate::replay::Edits::plan(
            &data,
            envelope.input,
            crate::settings::OptionId::Native.enabled(&self.cat.dir),
        )?;
        let saved = plan.saved;
        let omitted = plan.omitted;
        let mut pieces =
            plan.native(data, model, crate::replay::Mode::WebSocket, self.substitute)?;
        if pieces.iter().map(Bytes::len).sum::<usize>() > REMOTE_LIMIT {
            self.app.large_chats.remember(self.chat);
            anyhow::bail!("use HTTP for oversized history")
        }
        let body = if pieces.len() == 1 {
            pieces.pop().unwrap()
        } else {
            Bytes::from(pieces.concat())
        };
        let frame = Up::Text(body.try_into()?);
        // Codex warms the connection with generate=false. It isn't a billable turn.
        let turn = generate.then(|| {
            let mut t = Turn::new(
                self.app.activity.clone(),
                model,
                "openai",
                self.cat.dir.join("usage-events.jsonl"),
                Arc::new(permit),
            );
            t.identify(&self.headers, size);
            t.websocket();
            t.bind_quota(self.scope, self.quota);
            t.images = images;
            t.saved = saved;
            t.omitted = omitted;
            t.phase("upload");
            t
        });
        Ok((frame, turn))
    }
    fn observe(&mut self, data: &Bytes, turn: &mut Option<Turn>) -> Result<Progress> {
        let v: V = serde_json::from_slice(data)?;
        let kind = bridge::text(&v["type"]);
        let quota = crate::quota::event(&v);
        self.quota.merge(quota);
        if matches!(kind, "response.failed" | "error") {
            let status = v["status"]
                .as_u64()
                .filter(|n| (400..600).contains(n))
                .map(|n| n as u16);
            if let Some(mut t) = turn.take() {
                t.quota(quota);
                t.stream_failure(&v, status);
            }
            if let (Some(id), Some(code)) = (&self.account, status) {
                self.app.pool.observe(id, code, &HeaderMap::new());
            }
            return Ok(Progress::Failed);
        }
        let status = match kind {
            "response.completed" | "response.incomplete" | "response.done" => Some(200),
            "response.cancelled" | "response.canceled" => Some(0),
            _ => None,
        };
        if let Some(t) = turn.as_mut() {
            if t.response_ms.is_none() {
                t.headers()
            }
            t.progress();
            t.quota(quota);
            if matches!(
                kind,
                "response.output_text.delta" | "response.function_call_arguments.delta"
            ) {
                t.first()
            }
            if let Some(code) = status {
                t.usage.update(&v);
                t.set_status(code);
            }
        }
        if let Some(code) = status {
            if let Some(id) = &self.account {
                self.app.pool.observe(id, code, &HeaderMap::new())
            }
            turn.take();
        }
        Ok(if status.is_some() {
            Progress::Finished
        } else {
            Progress::Streaming
        })
    }

    async fn relay(mut self, mut client: Client, mut remote: Remote) -> Result<()> {
        let mut turn: Option<Turn> = None;
        let mut pending = false;
        let mut deadline = tokio::time::Instant::now() + Duration::from_secs(300);
        loop {
            tokio::select! {
                _=tokio::time::sleep_until(deadline)=>{
                    if let Some(t)=turn.as_mut(){t.set_status(504)}
                    break
                }
                frame=client.next()=>{
                    let Some(frame)=frame else{break};
                    let frame=match frame {
                        Ok(frame)=>frame,
                        Err(err)=>{
                            if client.get_mut().rejected || matches!(err,tungstenite::Error::Capacity(_)){
                                self.app.large_chats.remember(self.chat);
                            }
                            break
                        }
                    };
                    match frame{
                        Up::Close(_)=>break,
                        Up::Ping(_)|Up::Pong(_)=>continue,
                        _=>{}
                    }
                    let data=frame.into_data();
                    let _reservation=client.get_mut().take_message();
                    let command:Command=serde_json::from_slice(&data)?;
                    if command.kind=="response.cancel" && pending {
                        timeout(SEND,remote.send(Up::Text(data.try_into()?))).await??;
                        continue
                    }
                    ensure!(!pending && command.kind=="response.create","unexpected request");
                    let model=command.model.unwrap_or_else(||self.model.clone());
                    let generate=command.generate!=Some(false);
                    let (frame,mut next)=if data.len()>crate::image_replay::THRESHOLD && tokio::runtime::Handle::current().runtime_flavor()==tokio::runtime::RuntimeFlavor::MultiThread{
                        tokio::task::block_in_place(||self.prepare(data,&model,generate))?
                    }else{self.prepare(data,&model,generate)?};
                    if !matches!(timeout(SEND,remote.send(frame)).await,Ok(Ok(()))){
                        if let Some(t)=next.as_mut(){t.set_status(502)}
                        break
                    }
                    turn=next;
                    pending=true;
                }
                event=remote.next()=>{
                    let data=match event {
                        Some(Ok(Up::Text(s)))=>Bytes::from(s),
                        Some(Ok(Up::Binary(b)))=>b,
                        Some(Ok(Up::Ping(_)|Up::Pong(_)))=>continue,
                        _=>{if let Some(t)=turn.as_mut(){t.set_status(502)} break}
                    };
                    let progress=self.observe(&data,&mut turn)?;
                    if matches!(progress,Progress::Finished){pending=false}
                    timeout(SEND,client.send(Up::Text(data.try_into()?))).await??;
                    if matches!(progress,Progress::Failed){break}
                }
            }
            deadline =
                tokio::time::Instant::now() + Duration::from_secs(if pending { 180 } else { 300 });
        }
        Ok(())
    }
}
