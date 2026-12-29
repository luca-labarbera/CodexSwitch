mod ws;
use crate::{
    auth, bridge,
    catalog::{self, Catalog, Wire},
    gemini,
    meter::{Shared, Turn},
    stream::{Bridge, Lines},
};
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::{Request, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::{Value as V, json};
use std::{sync::Arc, time::Duration};
use tokio::sync::Semaphore;
use tower_http::decompression::RequestDecompressionLayer;
const BODY: usize = 256 * 1024 * 1024;
pub struct App {
    pub cat: catalog::Store,
    #[cfg(target_os = "macos")]
    pub usage: std::sync::OnceLock<crate::tray_usage::Cache>,
    pub activity: Shared,
    sockets: Arc<Semaphore>,
    ws_budget: crate::transport::Budget,
    large_chats: ws::LargeChats,
    slots: Arc<Semaphore>,
    budget: crate::transport::Budget,
    priority: crate::transport::Budget,
    light: Arc<Semaphore>,
    pool: crate::pool::Pool,
    cooldowns: crate::failover::Cooldowns,
    client: reqwest::Client,
    pub(crate) captions: crate::cache::Captions,
    #[cfg(test)]
    pub mock: Option<String>,
}
impl App {
    pub fn new(cat: Catalog) -> anyhow::Result<Self> {
        Ok(Self {
            cat: catalog::Store::new(cat),
            #[cfg(target_os = "macos")]
            usage: Default::default(),
            activity: Shared::default(),
            pool: Default::default(),
            captions: Default::default(),
            cooldowns: Default::default(),
            budget: crate::transport::Budget::new(352 * 1024 * 1024),
            priority: crate::transport::Budget::new(32 * 1024 * 1024),
            light: Arc::new(Semaphore::new(4)),
            sockets: Arc::new(Semaphore::new(12)),
            ws_budget: crate::transport::Budget::new(512 * 1024 * 1024),
            large_chats: Default::default(),
            slots: Arc::new(Semaphore::new(12)),
            client: reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .tcp_keepalive(Duration::from_secs(25))
                .tcp_keepalive_interval(Duration::from_secs(8))
                .tcp_keepalive_retries(3)
                .connect_timeout(Duration::from_secs(8))
                .read_timeout(Duration::from_secs(180))
                .pool_idle_timeout(Duration::from_secs(20))
                .pool_max_idle_per_host(2)
                .build()?,
            #[cfg(test)]
            mock: None,
        })
    }
    #[cfg(test)]
    pub(crate) fn reserve_bulk_for_test(&self) -> tokio::sync::OwnedSemaphorePermit {
        self.slots.clone().try_acquire_many_owned(12).unwrap()
    }
    pub fn health(&self) -> V {
        json!({"service":"codex-router","version":env!("CARGO_PKG_VERSION"),"ok":true,"router":"ready","degraded":[],"activity":self.activity.lock().unwrap().view(),"runtime":"rust"})
    }
    pub fn router(self: Arc<Self>) -> Router {
        Router::new()
            .fallback(handle)
            .layer(RequestDecompressionLayer::new())
            .with_state(self)
    }
}
fn err(code: u16, msg: &str) -> Response {
    (
        StatusCode::from_u16(code).unwrap(),
        Json(json!({"error":{"type":"router_error","message":msg}})),
    )
        .into_response()
}
fn json_type(h: &HeaderMap) -> bool {
    h.get("content-type")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("application/json"))
}
async fn handle(State(app): State<Arc<App>>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let h = &parts.headers;
    let path = parts.uri.path();
    if parts.method == "GET" && path == "/health" {
        return Json(app.health()).into_response();
    }
    let Ok(snapshot) = app.cat.current() else {
        return err(503, "Catalog unavailable");
    };
    let cat = snapshot.as_ref();
    let Some(leaf) = auth::leaf(path, &cat.caller) else {
        return err(401, "Caller capability required");
    };
    let leaf = leaf.strip_prefix("v1/").unwrap_or(leaf);
    if parts.method == "GET" {
        // Codex switches to HTTP streaming on 426, but retries a 404 with backoff.
        if leaf == "responses"
            && h.get("upgrade")
                .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"websocket"))
        {
            return ws::upgrade(app, snapshot, parts).await;
        }
        if leaf.trim_end_matches('/') == gemini::PREFIX {
            return gemini::list(cat);
        }
        return match leaf {
            "health" => Json(app.health()).into_response(),
            "models" => Json(json!({"object":"list","data":cat.listed})).into_response(),
            "providers" => Json(json!({"providers":cat.providers()})).into_response(),
            "settings" => Json(crate::settings::snapshot(&cat.dir)).into_response(),
            "stats" => {
                let days = parts
                    .uri
                    .query()
                    .and_then(|q| q.strip_prefix("days="))
                    .unwrap_or("1")
                    .parse::<u32>();
                let Ok(days @ 1..=366) = days else {
                    return err(400, "expected 1 to 366 days");
                };
                let Ok(_permit) = app.slots.clone().try_acquire_owned() else {
                    return err(503, "Busy");
                };
                let dir = cat.dir.clone();
                return match tokio::task::spawn_blocking(move || {
                    let _hold = _permit;
                    crate::meter::summary(&dir, days)
                })
                .await
                {
                    Ok(Ok(v)) => Json(v).into_response(),
                    _ => err(500, "Usage unavailable"),
                };
            }
            "usage" => {
                Json(crate::meter::recent(&cat.dir.join("usage-events.jsonl"))).into_response()
            }
            _ => err(404, "Unknown route"),
        };
    }
    if h.contains_key("origin") || h.contains_key("sec-fetch-site") {
        return err(403, "Browser requests denied");
    }
    if parts.method == "OPTIONS" {
        return StatusCode::NO_CONTENT.into_response();
    }
    let gemini_path = leaf.strip_prefix("gemini/v1beta/models/");
    if parts.method != "POST"
        || gemini_path.is_none()
            && !matches!(
                leaf,
                "responses"
                    | "responses/compact"
                    | "images/generations"
                    | "images/edits"
                    | "alpha/search"
            )
    {
        return err(404, "Unknown route");
    }
    if !json_type(h) {
        return err(415, "Expected application/json");
    }
    let small = h
        .get("content-length")
        .and_then(|v| v.to_str().ok()?.parse::<u64>().ok())
        .is_some_and(|n| n <= 2 * 1024 * 1024);
    let slot = if small {
        app.light
            .clone()
            .try_acquire_owned()
            .or_else(|_| app.slots.clone().try_acquire_owned())
    } else {
        app.slots.clone().try_acquire_owned()
    };
    let Ok(permit) = slot else {
        return err(503, "Too many active requests");
    };
    let budget = if small { &app.priority } else { &app.budget };
    let (bytes, _reservation, images) = match tokio::time::timeout(
        Duration::from_secs(60),
        budget.receive(body, leaf.starts_with("responses")),
    )
    .await
    {
        Ok(Ok(b)) => b,
        Ok(Err(status)) => {
            let message = match status {
                StatusCode::PAYLOAD_TOO_LARGE if leaf.starts_with("responses") => {
                    "History exceeds 1 GiB or retained input exceeds 256 MiB. Compact the chat or reduce attachments."
                }
                StatusCode::PAYLOAD_TOO_LARGE => "Request exceeds 256 MiB.",
                StatusCode::SERVICE_UNAVAILABLE => "Router memory budget busy. Retry shortly.",
                _ => "Invalid request body",
            };
            return err(status.as_u16(), message);
        }
        Err(_) => return err(408, "Request timeout"),
    };
    if let Some(path) = gemini_path {
        let Some((model, method)) = path.rsplit_once(':') else {
            return gemini::error(StatusCode::NOT_FOUND, "Unknown method");
        };
        if method == "embedContent" {
            return gemini::error(StatusCode::NOT_IMPLEMENTED, "Embeddings are unavailable");
        }
        if !cat.listed.iter().any(|m| m["id"] == model) {
            return gemini::error(StatusCode::NOT_FOUND, "Unknown model");
        }
        let Ok(body) = serde_json::from_slice::<V>(&bytes) else {
            return gemini::error(StatusCode::BAD_REQUEST, "Invalid JSON");
        };
        drop(bytes);
        let stream = match method {
            "countTokens" => return gemini::count(&body),
            "generateContent" => false,
            "streamGenerateContent"
                if parts
                    .uri
                    .query()
                    .is_some_and(|q| q.split('&').any(|p| p == "alt=sse")) =>
            {
                true
            }
            "streamGenerateContent" => {
                return gemini::error(StatusCode::BAD_REQUEST, "Use alt=sse");
            }
            _ => return gemini::error(StatusCode::NOT_FOUND, "Unknown method"),
        };
        let Ok(converted) = gemini::payload(model, &body, stream) else {
            return gemini::error(StatusCode::BAD_REQUEST, "Unsupported Gemini request");
        };
        drop(body);
        let bytes = Bytes::from(serde_json::to_vec(&converted).unwrap());
        drop(converted);
        let res = responses(
            app.clone(),
            cat,
            "responses",
            HeaderMap::new(),
            None,
            (bytes, None),
            permit,
        )
        .await;
        return gemini::relay(model.to_string(), res).await;
    }
    responses(
        app.clone(),
        cat,
        leaf,
        parts.headers,
        parts.uri.query(),
        (bytes, Some(images)),
        permit,
    )
    .await
}
fn resolve_model(cat: &Catalog, model: &str) -> String {
    let aliases = catalog::read(&cat.dir.join("native-aliases.json")).unwrap_or_default();
    if aliases["version"] == 1 && aliases["aliases"][model].is_string() {
        bridge::text(&aliases["aliases"][model]).to_owned()
    } else if model == "gpt-5.4-mini" {
        catalog::read(&cat.dir.join("title-model-fallback.json"))
            .ok()
            .filter(|v| v["enabled"] == true && v["mode"] == "always")
            .and_then(|v| v["model"].as_str().map(str::to_string))
            .unwrap_or_else(|| model.to_owned())
    } else {
        model.to_owned()
    }
}
async fn responses(
    app: Arc<App>,
    cat: &Catalog,
    leaf: &str,
    h: HeaderMap,
    query: Option<&str>,
    input: (Bytes, Option<crate::image_replay::Stats>),
    permit: tokio::sync::OwnedSemaphorePermit,
) -> Response {
    let (bytes, processed) = input;
    let (bytes, images) = if let Some(stats) = processed {
        (bytes, stats)
    } else if leaf.starts_with("responses") && bytes.len() > crate::image_replay::THRESHOLD {
        match tokio::task::spawn_blocking(move || crate::image_replay::reduce(bytes)).await {
            Ok(Ok(result)) => result,
            _ => return err(400, "Invalid image history"),
        }
    } else {
        (bytes, Default::default())
    };
    let Ok(envelope) = serde_json::from_slice::<crate::replay::Envelope>(&bytes) else {
        return err(400, "Invalid JSON object");
    };
    let model = match leaf {
        "alpha/search" => "web-search",
        "images/generations" | "images/edits" => "gpt-image-2",
        _ => &envelope.model,
    }
    .to_owned();
    let target = resolve_model(cat, &model);
    let Ok(route) = cat.route(&target, true) else {
        return err(400, "Model unavailable or missing credentials");
    };

    let context = Dispatch {
        images,
        cat,
        app: &app,
        leaf,
        h: &h,
        query,
        permit: Arc::new(permit),
    };
    if route.wire == Wire::Native || leaf != "responses" || cat.local(&route.provider) {
        return attempt(&context, target, route, bytes, None).await;
    }
    let family = cat.family(&route.provider).to_string();
    let mut first = None;
    if !app.cooldowns.active(&family) {
        let res = attempt(&context, target.clone(), route, bytes.clone(), None).await;
        let Some(exhausted) = res.extensions().get::<crate::failover::Exhausted>() else {
            return res;
        };
        app.cooldowns.observe(&family, Some(exhausted.0));
        first = Some(res);
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    for id in crate::failover::candidates(cat, &family, &bytes, &app.cooldowns) {
        let Ok(next) = cat.route(&id, true) else {
            continue;
        };
        let next_family = cat.family(&next.provider).to_string();
        eprintln!("Codex Switch: quota exhausted, switching {target} to {id}");
        let Ok(result) = tokio::time::timeout_at(
            deadline,
            attempt(&context, id, next, bytes.clone(), Some(target.clone())),
        )
        .await
        else {
            break;
        };
        if result.status().is_success() {
            return result;
        }
        if let Some(exhausted) = result.extensions().get::<crate::failover::Exhausted>() {
            app.cooldowns.observe(&next_family, Some(exhausted.0));
        } else {
            break;
        }
    }
    first.unwrap_or_else(|| err(429, "Provider cooldown active"))
}
pub(crate) struct Dispatch<'a> {
    images: crate::image_replay::Stats,
    cat: &'a Catalog,
    pub(crate) app: &'a App,
    leaf: &'a str,
    pub(crate) h: &'a HeaderMap,
    query: Option<&'a str>,
    permit: Arc<tokio::sync::OwnedSemaphorePermit>,
}
fn native_scope(headers: &HeaderMap, id: Option<&str>) -> crate::quota::Scope {
    if let Some(selected) = id {
        crate::quota::scope("profile", selected.as_bytes())
    } else {
        let key = headers
            .get("chatgpt-account-id")
            .or_else(|| headers.get("authorization"))
            .unwrap();
        crate::quota::scope("native", key.as_bytes())
    }
}
async fn attempt(
    ctx: &Dispatch<'_>,
    target: String,
    route: catalog::Route,
    bytes: Bytes,
    from: Option<String>,
) -> Response {
    let app = ctx.app;
    let cat = ctx.cat;
    let h = ctx.h;
    let leaf = ctx.leaf;
    let query = ctx.query;
    let mut turn = Turn::new(
        app.activity.clone(),
        &target,
        &route.provider,
        cat.dir.join("usage-events.jsonl"),
        ctx.permit.clone(),
    );
    turn.identify(h, bytes.len());
    turn.failover_from = from;
    turn.images = ctx.images;
    if route.wire != Wire::Native {
        turn.bind_quota(
            crate::quota::scope(
                &route.provider,
                route.key.as_deref().unwrap_or_default().as_bytes(),
            ),
            Default::default(),
        );
    }
    let enabled = if route.wire == Wire::Native {
        crate::settings::OptionId::Native
    } else {
        crate::settings::OptionId::External
    }
    .enabled(&cat.dir);
    let mut native_bytes = None;
    let mut native_headers = None;
    let mut account = None;
    let mut payload = if route.wire == Wire::Native {
        let Ok(envelope) = serde_json::from_slice::<crate::replay::Envelope>(&bytes) else {
            return err(400, "Invalid native request");
        };
        let (headers, substitute, id) = match auth::native(cat, h, &app.pool) {
            Ok(session) => session,
            Err(status) => {
                let message = if status == StatusCode::UNAUTHORIZED {
                    "Native session required"
                } else {
                    "No available ChatGPT profile. Check the selected account and its session."
                };
                turn.set_status(status.as_u16());
                return err(status.as_u16(), message);
            }
        };
        let scope = native_scope(&headers, id.as_deref());
        turn.bind_quota(
            scope,
            id.as_deref()
                .map(|name| crate::quota::cached(&cat.dir, name))
                .unwrap_or_default(),
        );
        native_headers = Some(headers);
        account = id;
        let compact = leaf == "responses/compact";
        let Ok(plan) = crate::replay::Edits::plan(&bytes, envelope.input, enabled && !compact)
        else {
            turn.set_status(400);
            return err(400, "Invalid conversation history");
        };
        turn.saved = plan.saved;
        turn.omitted = plan.omitted;
        let pieces = if leaf.starts_with("responses") {
            plan.native(
                bytes,
                &target,
                if compact {
                    crate::replay::Mode::Compact
                } else {
                    crate::replay::Mode::Http
                },
                substitute,
            )
        } else {
            Ok(plan.pieces(bytes))
        };
        let Ok(pieces) = pieces else {
            turn.set_status(400);
            return err(400, "Invalid native fields");
        };
        native_bytes = Some(pieces);
        V::Null
    } else {
        let Ok(value) = serde_json::from_slice::<V>(&bytes) else {
            turn.set_status(400);
            return err(400, "Invalid request");
        };
        drop(bytes);
        value
    };
    if route.wire != Wire::Native {
        let v2 = payload["input"]
            .as_array()
            .and_then(|a| a.last())
            .is_some_and(|v| v["type"] == "compaction_trigger");
        if leaf == "responses/compact" || v2 {
            return match crate::checkpoint::compact(&payload, v2, [&cat.caller, &cat.internal]) {
                Ok(response) => {
                    turn.set_status(200);
                    response
                }
                Err(_) => {
                    turn.set_status(422);
                    err(422, "Unsupported transcript")
                }
            };
        }
        if crate::checkpoint::expand(&mut payload).is_err() {
            turn.set_status(422);
            return err(422, "Unrecognized checkpoint");
        }
        (turn.saved, turn.omitted) = bridge::trim_history(&mut payload, enabled);
        if crate::local::describe(&app.client, cat, &target, &mut payload, Some(ctx))
            .await
            .is_err()
        {
            turn.set_status(422);
            return err(
                422,
                "Image input requires a compatible model or configured local reader",
            );
        }
    }
    let session = if crate::oauth::endpoint(&route.provider).is_some() {
        #[cfg(not(test))]
        let token_endpoint: Option<String> = None;
        #[cfg(test)]
        let token_endpoint = app.mock.as_ref().map(|base| format!("{base}/token"));
        match crate::oauth::resolve(
            &cat.dir,
            &route.provider,
            &app.client,
            token_endpoint.as_deref(),
        )
        .await
        {
            Ok(session) => Some(session),
            Err(_) => {
                turn.set_status(401);
                return err(401, "Renew the provider session");
            }
        }
    } else {
        None
    };
    let devin = route.provider == crate::devin::ID;
    let google = route.provider == crate::oauth::GOOGLE;
    let plan = crate::commandcode::selected(&cat.dir, &route);
    let converted = matches!(route.wire, Wire::Chat | Wire::Messages);
    let stream = payload["stream"] == true;
    let endpoint = match route.wire {
        Wire::Messages => "messages",
        Wire::Chat => "chat/completions",
        _ => leaf,
    };
    let base = route.base;
    #[cfg(test)]
    let base = app.mock.clone().unwrap_or(base);
    let mut url = format!("{base}/{endpoint}");
    if devin {
        url = format!("{base}/{}/GetChatMessage", crate::devin::SERVICE)
    }
    if google {
        url = format!("{base}/v1internal:streamGenerateContent?alt=sse");
    }
    if plan {
        let Ok(mut parsed) = reqwest::Url::parse(&base) else {
            return err(500, "Invalid plan URL");
        };
        parsed.set_path("/alpha/generate");
        url = parsed.to_string();
    }
    if leaf == "alpha/search" && query.is_some_and(|q| q.split('&').any(|p| p == "source=codex")) {
        url.push_str("?source=codex")
    }
    let mut request = app.client.post(url).header("accept-encoding", "identity");
    if !devin {
        request = request.header("content-type", "application/json");
    }
    if let Some(headers) = native_headers {
        request = request.headers(headers);
    } else {
        if matches!(
            route.provider.as_str(),
            "opencode-go" | "opencode-go-responses" | "opencode-go-messages"
        ) {
            use sha2::{Digest, Sha256};
            let session = ["thread-id", "session_id", "session-id"]
                .iter()
                .find_map(|k| h.get(*k).and_then(|v| v.to_str().ok()))
                .or_else(|| payload["prompt_cache_key"].as_str())
                .map(str::to_owned)
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            let hash = Sha256::new()
                .chain_update(&cat.internal)
                .chain_update(session)
                .finalize();
            request = request.header("x-opencode-session", format!("{hash:x}"));
        }
        payload["model"] = json!(route.upstream);
        for field in [
            "previous_response_id",
            "client_metadata",
            "prompt_cache_key",
            "safety_identifier",
        ] {
            payload.as_object_mut().unwrap().remove(field);
        }
        if devin {
            request = crate::devin::headers(request, &session.as_ref().unwrap().token, true)
        } else if let Some(session) = &session {
            request = session.apply(
                request,
                &route.provider,
                &route.upstream,
                h.get("thread-id").and_then(|v| v.to_str().ok()),
            );
        }
        if let Some(key) = route.key {
            request = if route.wire == Wire::Messages && route.provider == "anthropic-api" {
                request.header("x-api-key", key)
            } else {
                request.bearer_auth(key)
            }
        }
        if plan {
            request = request
                .header(
                    "x-command-code-version",
                    std::env::var("COMMANDCODE_CLI_VERSION").unwrap_or_else(|_| "1.14.1".into()),
                )
                .header("x-cli-environment", "production")
                .header("x-session-id", uuid::Uuid::new_v4().to_string());
            if std::env::var("CMD_ZDR").as_deref() == Ok("1") {
                request = request.header("x-cmd-zdr", "1")
            }
        } else if route.wire == Wire::Messages {
            request = request.header("anthropic-version", "2023-06-01")
        }
    }
    let mut bridge = None;
    if converted {
        let Ok((v, tools)) = bridge::convert(&payload, if plan { Wire::Chat } else { route.wire })
        else {
            turn.set_status(422);
            return err(422, "Unsupported input or tool schema");
        };
        payload = if google {
            let Ok(envelope) = crate::antigravity::envelope(v, &session.as_ref().unwrap().project)
            else {
                turn.set_status(422);
                return err(422, "Unsupported Google input");
            };
            envelope
        } else if plan {
            let Ok(envelope) = crate::commandcode::envelope(v) else {
                turn.set_status(422);
                return err(422, "Unsupported plan request");
            };
            envelope
        } else {
            v
        };
        if route.provider == crate::oauth::KIMI {
            payload["thinking"] = json!({"type":"enabled"});
            if route.upstream == "k3" && payload["reasoning_effort"].is_string() {
                payload["reasoning_effort"] =
                    json!(match bridge::text(&payload["reasoning_effort"]) {
                        "minimal" | "low" => "low",
                        "max" | "xhigh" | "ultra" => "max",
                        _ => "high",
                    });
            } else {
                payload.as_object_mut().unwrap().remove("reasoning_effort");
            }
        }
        if !google && !plan && route.wire == Wire::Chat {
            cat.apply_profile(&target, &mut payload)
        }
        bridge = Some(Bridge::new(tools, target));
    }
    if devin {
        let Ok(body) = crate::devin::encode(&payload, &session.as_ref().unwrap().token) else {
            turn.set_status(422);
            return err(422, "Unsupported Cascade request");
        };
        native_bytes = Some(vec![Bytes::from(body)]);
    }
    let pieces =
        native_bytes.unwrap_or_else(|| vec![Bytes::from(serde_json::to_vec(&payload).unwrap())]);
    drop(payload);
    let pieces = if route.wire == Wire::Native {
        let (body, compressed) = crate::transport::native_body(pieces).await;
        if compressed {
            request = request.header("content-encoding", "zstd");
        }
        body
    } else {
        pieces
    };
    turn.phase("upload");
    let Ok(res) = crate::transport::send(
        request,
        pieces,
        // Native POSTs can already be running when a gateway returns a timeout.
        route.wire != Wire::Native && leaf == "responses" && !plan,
        &mut turn.retries,
    )
    .await
    else {
        turn.set_status(502);
        return err(502, "Upstream connection failed");
    };
    turn.headers();
    let code = res.status();
    turn.quota(crate::quota::headers(res.headers()));
    if let Some(id) = account
        && leaf != "alpha/search"
    {
        app.pool.observe(&id, code.as_u16(), res.headers());
    }
    let mut sse = res
        .headers()
        .get("content-type")
        .is_some_and(|s| s.as_bytes().starts_with(b"text/event-stream"));
    let mut builder = Response::builder().status(code);
    for name in [
        "content-type",
        "retry-after",
        "x-request-id",
        "x-codex-turn-state",
        "x-codex-primary-used-percent",
        "x-codex-secondary-used-percent",
        "x-ratelimit-remaining-requests",
    ] {
        if let Some(value) = res.headers().get(name) {
            builder = builder.header(name, value)
        }
    }
    if !code.is_success() {
        turn.set_status(code.as_u16());
        if matches!(code.as_u16(), 402 | 429) && route.wire != Wire::Native {
            let headers = res.headers().clone();
            let Ok(data) = to_bytes(Body::from_stream(res.bytes_stream()), 1024 * 1024).await
            else {
                return err(code.as_u16(), "Provider error");
            };
            let exhausted = crate::failover::classify(code, &headers, &data);
            let mut response = builder.body(Body::from(data)).unwrap();
            if let Some(info) = exhausted {
                response.extensions_mut().insert(info);
            }
            return response;
        }
        return builder.body(Body::from_stream(res.bytes_stream())).unwrap();
    }
    app.cooldowns.observe(cat.family(&route.provider), None);
    if (plan || google || devin)
        && let Some(b) = bridge.take()
    {
        use crate::commandcode::Events;
        let decoder = if devin {
            Events::Devin(Default::default())
        } else if google {
            Events::Google(Default::default())
        } else {
            Events::Plan(Default::default())
        };
        return crate::commandcode::relay(decoder, res, b, turn, stream).await;
    }
    let mut upstream = res.bytes_stream();
    let mut prefix = vec![];
    if !sse && leaf.starts_with("responses") {
        let mut sample = Vec::with_capacity(512);
        while sample.len() < 512 {
            match upstream.next().await {
                Some(Ok(chunk)) => {
                    if chunk.is_empty() {
                        continue;
                    }
                    sample.extend_from_slice(&chunk[..chunk.len().min(512 - sample.len())]);
                    prefix.push(Ok(chunk));
                    if let Some(is_sse) = crate::stream::sse_prefix(&sample) {
                        sse = is_sse;
                        break;
                    }
                }
                Some(Err(_)) => {
                    turn.set_status(502);
                    return err(502, "Response interrupted before first event");
                }
                None => break,
            }
        }
    }
    let mut src = futures_util::stream::iter(prefix).chain(upstream);
    if sse {
        builder.headers_mut().unwrap().insert(
            "content-type",
            axum::http::HeaderValue::from_static("text/event-stream"),
        );
        let flow = async_stream::stream! {
            let mut lines = if bridge.is_none(){Lines::observer()}else{Lines::default()};
            let mut complete = false;
            if let Some(b) = bridge.as_mut() {
                yield Ok::<Bytes, std::io::Error>(b.start().into());
            }
            loop {
                // A heartbeat keeps a quiet SSE connection open during long prefill.
                // Only send it between events, never inside a split JSON frame.
                let next=if lines.at_boundary(){
                    tokio::select!{
                       next=src.next()=>next,
                       _=tokio::time::sleep(Duration::from_secs(15))=>{
                           yield Ok(Bytes::from_static(b": keepalive\n\n"));continue;
                       }
                    }
                }else{src.next().await};
                let Some(Ok(chunk))=next else{break};
                turn.progress();

                // Forward native bytes unchanged, independently of telemetry size.
                let events = lines.feed(&chunk);
                let Ok(events) = events else { break };
                for data in events {
                    if let Some(b) = bridge.as_mut() {
                        let Ok(delta) = b.accept(&data) else {
                            turn.set_status(502);
                            yield Err(std::io::Error::other("invalid upstream event"));
                            return;
                        };
                        if !delta.is_empty() {
                            turn.first();
                            yield Ok(delta.into());
                        }
                        if b.ended {
                            complete = true;
                            break;
                        }
                    } else if let Ok(v) = serde_json::from_slice::<V>(&data) {
                        turn.quota(crate::quota::event(&v));
                        match bridge::text(&v["type"]) {
                            "response.output_text.delta" | "response.function_call_arguments.delta" => turn.first(),
                            "response.completed" | "response.incomplete" => {
                                turn.usage.update(&v);
                                complete = true;
                            }
                            "response.failed" | "error" => {
                                turn.stream_failure(&v,Some(code.as_u16()));
                                yield Ok(chunk);
                                return;
                            }
                            _ => {}
                        }
                    }
                }
                if bridge.is_none(){
                    if complete{turn.set_status(code.as_u16())}
                    yield Ok(chunk);
                }
                if complete { break }
            }
            if !complete {
                turn.set_status(502);
                yield Err(std::io::Error::other("stream ended before completion"));
                return;
            }
            if let Some(b) = bridge.as_mut() {
                turn.set_usage(&b.usage);
                let Ok((_,out)) = b.finish() else {
                    turn.set_status(502);
                    yield Err(std::io::Error::other("incomplete response"));
                    return;
                };
                turn.set_status(code.as_u16());
                yield Ok(out.into());
            } else {
                turn.set_status(code.as_u16());
            }
        };
        return builder.body(Body::from_stream(flow)).unwrap();
    }
    let Ok(data) = to_bytes(Body::from_stream(src), BODY).await else {
        turn.set_status(502);
        return err(502, "Upstream response too large");
    };
    if let Some(mut b) = bridge {
        let mut frames = b.start();
        let Ok(delta) = b.accept(&data) else {
            turn.set_status(502);
            return err(502, "Bad provider response");
        };
        frames.extend(delta);
        turn.set_usage(&b.usage);
        let Ok((v, end)) = b.finish() else {
            turn.set_status(502);
            return err(502, "Incomplete provider response");
        };
        turn.set_status(code.as_u16());
        if stream {
            frames.extend(end);
            return ([("content-type", "text/event-stream")], frames).into_response();
        }
        return Json(v).into_response();
    }
    if let Ok(v) = serde_json::from_slice::<V>(&data) {
        turn.usage.update(&v)
    }
    turn.set_status(code.as_u16());
    builder.body(Body::from(data)).unwrap()
}

pub(crate) async fn describe_image(
    ctx: &Dispatch<'_>,
    model: &str,
    instruction: &str,
    image: &str,
) -> anyhow::Result<String> {
    let route = ctx.cat.route(model, true)?;
    let body = json!({"model":model,"store":false,"tools":[],"instructions":instruction,"stream":true,"input":[{"role":"user","type":"message","content":[{"type":"input_image","image_url":image}]}]});
    let bytes = Bytes::from(serde_json::to_vec(&body)?);
    drop(body);
    // A pinned reader receives the image only. Never invoke failover for a screenshot.
    let res = Box::pin(attempt(ctx, model.into(), route, bytes, None)).await;
    anyhow::ensure!(res.status().is_success(), "image reader failed");
    let raw = to_bytes(res.into_body(), 2 * 1024 * 1024)
        .await
        .map_err(|_| anyhow::anyhow!("image answer too large or incomplete"))?;
    let mut caption = String::new();
    if let Ok(v) = serde_json::from_slice::<V>(&raw) {
        for item in v["output"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|v| v["type"] == "message")
        {
            for part in item["content"].as_array().into_iter().flatten() {
                caption.push_str(bridge::text(&part["text"]))
            }
        }
    } else {
        let mut done = false;
        for event in Lines::default().feed(&raw)? {
            if event == b"[DONE]" {
                continue;
            }
            let v: V = serde_json::from_slice(&event)?;
            if v["type"] == "response.output_text.delta" {
                caption.push_str(bridge::text(&v["delta"]))
            }
            if v["type"] == "response.completed" {
                done = true;
            }
        }
        anyhow::ensure!(done, "incomplete vision turn");
    }
    Ok(caption)
}
