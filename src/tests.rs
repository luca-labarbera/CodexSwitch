use super::*;
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::Request,
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use std::fs;
use tokio::net::TcpListener;
const CALLER: &str = "012345678901234567890123456789ab";
fn fixture() -> (tempfile::TempDir, catalog::Catalog) {
    let d = tempfile::tempdir().unwrap();
    for (file, value) in [
        ("caller-secret", CALLER),
        ("internal-secret", "internal"),
        ("deepseek-api-key.secret", "vendor"),
        ("commandcode-api-key.secret", "vendor"),
        ("bedrock-api-key.secret", "vendor"),
        (
            "enabled-providers.json",
            r#"{"version":1,"providers":["deepseek","commandcode","bedrock"]}"#,
        ),
        (
            "merged-models.json",
            r#"{"models":[{"slug":"gpt-6.3-astra"},{"slug":"deepseek/deepseek-v4-flash"},{"slug":"bedrock/ergo-1.0"},{"slug":"commandcode-messages/claude-opus-5"}]}"#,
        ),
    ] {
        fs::write(d.path().join(file), value).unwrap()
    }
    let cat = catalog::Catalog::load(d.path().into()).unwrap();
    (d, cat)
}
async fn serve(r: Router) -> String {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, r).await.unwrap() });
    format!("http://{a}")
}
async fn mock(req: Request) -> Response {
    let (p, b) = req.into_parts();
    let v: Value = serde_json::from_slice(&to_bytes(b, 1024 * 1024).await.unwrap()).unwrap();
    assert!(p.uri.query().is_none());
    assert!(!p.headers.contains_key("cookie"));
    assert!(!p.headers.contains_key("x-goog-api-key"));
    if p.uri.path() == "/responses" && v["model"] == "gpt-6.3-astra" {
        assert_eq!(p.headers["authorization"], "Bearer native");
        if v["stream"] == true {
            return ([("content-type","text/event-stream")],"data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":42,\"output_tokens\":2}}}\n\n").into_response();
        }
        return Json(json!({"native":true})).into_response();
    }
    assert_eq!(p.headers["authorization"], "Bearer vendor");
    assert!(!p.headers.contains_key("chatgpt-account-id"));
    let out = match p.uri.path() {
        "/chat/completions" => {
            assert_eq!(v["model"], "deepseek-v4-flash");
            assert_eq!(v["messages"][0]["role"], "user");
            if v["messages"][0]["content"] == "quota" {
                return (
                    axum::http::StatusCode::TOO_MANY_REQUESTS,
                    [("retry-after", "121")],
                    "quota exhausted",
                )
                    .into_response();
            }
            if v["messages"][0]["content"] == "permission" {
                return (axum::http::StatusCode::FORBIDDEN, "no entitlement").into_response();
            }
            if v["stream"] == false {
                return Json(json!({"choices":[{"message":{"content":"ciao"}}],"usage":{"prompt_tokens":12,"completion_tokens":3}})).into_response();
            }
            if v["messages"][0]["content"] == "truncated" {
                return ([("content-type", "text/event-stream")], "data: {}\n\n").into_response();
            }
            assert_eq!(v["tools"][0]["function"]["name"], "mcp__test__hello");
            vec![
                json!({"choices":[{"delta":{"content":"Caffè"}}]}),
                json!({"choices":[{"delta":{"tool_calls":[{"id":"c1","index":0,"function":{"name":"mcp__test__hello","arguments":"{"}}]}}]}),
                json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"}"}}]}}]}),
                json!({"choices":[],"usage":{"prompt_tokens":100,"completion_tokens":9,"prompt_tokens_details":{"cached_tokens":30}}}),
            ]
        }
        "/messages" => {
            assert_eq!(p.headers["anthropic-version"], "2023-06-01");
            vec![
                json!({"type":"message_start","message":{"usage":{"input_tokens":27}}}),
                json!({"type":"content_block_delta","delta":{"type":"text_delta","text":"ok"}}),
                json!({"type":"message_delta","usage":{"output_tokens":5}}),
                json!({"type":"message_stop"}),
            ]
        }
        "/responses" => {
            return Json(json!({"result":v["model"],"usage":{"input_tokens":5,"output_tokens":2}}))
                .into_response();
        }
        _ => panic!(),
    };
    let mut raw = out
        .iter()
        .map(|v| format!("data: {v}\r\n\r\n"))
        .collect::<String>();
    if p.uri.path() == "/chat/completions" {
        raw.push_str("data: [DONE]\n\n")
    }
    let chunks = raw
        .as_bytes()
        .chunks(3)
        .map(|s| Ok::<_, std::io::Error>(bytes::Bytes::copy_from_slice(s)))
        .collect::<Vec<_>>();
    Response::builder()
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(futures_util::stream::iter(chunks)))
        .unwrap()
}
async fn setup() -> (tempfile::TempDir, String, reqwest::Client) {
    let (d, c) = fixture();
    let mut app = server::App::new(c).unwrap();
    app.mock = Some(serve(Router::new().fallback(mock)).await);
    let url = serve(Arc::new(app).router()).await;
    (
        d,
        format!("{url}/_codex-router/{CALLER}/v1"),
        reqwest::Client::builder().no_proxy().build().unwrap(),
    )
}
#[tokio::test]
async fn websocket_probe_falls_back_to_http_without_retrying() {
    let (dir, url, client) = setup().await;
    let probe = |path: String| {
        client
            .get(path)
            .header("connection", "Upgrade")
            .header("upgrade", "WebSocket")
    };
    for base in [&url[..], url.trim_end_matches("/v1")] {
        let response = probe(format!("{base}/responses")).send().await.unwrap();
        assert_eq!(response.status(), 426);
        assert_eq!(response.headers()["connection"], "close");
        assert!(response.bytes().await.unwrap().is_empty());
    }
    let endpoint = format!("{url}/responses");
    assert_eq!(
        probe(endpoint.replace(CALLER, "bad"))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        probe(format!("{url}/unknown"))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    assert_eq!(client.get(&endpoint).send().await.unwrap().status(), 404);
    assert!(meter::recent(&dir.path().join("usage-events.jsonl")).is_empty());
    let stream = client
        .post(endpoint)
        .bearer_auth("native")
        .json(&json!({"model":"gpt-6.3-astra","input":"test","stream":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(stream.status(), 200);
    assert!(stream.text().await.unwrap().contains("response.completed"));
}

#[tokio::test]
async fn boundaries() {
    let (_d, url, c) = setup().await;
    assert_eq!(
        c.get(url.replace(CALLER, "bad") + "/models")
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    let u = format!("{url}/responses");
    for (body, code) in [
        (json!({}), 400),
        (json!({"model":"gpt-6.3-astra"}), 401),
        (json!({"model":"made/up"}), 400),
    ] {
        assert_eq!(
            c.post(&u)
                .bearer_auth(CALLER)
                .json(&body)
                .send()
                .await
                .unwrap()
                .status(),
            code
        );
    }
    assert_eq!(
        c.post(&u)
            .header("origin", "https://example.com")
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(c.post(&u).send().await.unwrap().status(), 415);
}
#[tokio::test]
async fn native_and_responses() {
    let (_d, url, c) = setup().await;
    for (slug, key) in [("gpt-6.3-astra", "native"), ("bedrock/ergo-1.0", "result")] {
        let res = c
            .post(format!("{url}/responses?secret=ignored"))
            .header("cookie", "never")
            .header("chatgpt-account-id", "user")
            .bearer_auth("native")
            .json(&json!({"model":slug,"input":"abc"}))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert!(!res[key].is_null(), "{res}");
    }
}
#[tokio::test]
async fn chat_nonstream() {
    let (_d, url, c) = setup().await;
    let res = c
        .post(format!("{url}/responses"))
        .json(&json!({"model":"deepseek/deepseek-v4-flash","input":"abc"}))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(res["output"][0]["content"][0]["text"], "ciao");
    assert_eq!(res["usage"]["total_tokens"], 15);
}
#[tokio::test]
async fn streams_and_meter() {
    let (d, url, c) = setup().await;
    for (slug, total) in [
        ("deepseek/deepseek-v4-flash", 109),
        ("commandcode-messages/claude-opus-5", 32),
    ] {
        let body = json!({"model":slug,"input":"hello","stream":true,"tools":[{"type":"namespace","name":"mcp__test","tools":[{"type":"function","name":"hello"}]}]});
        let raw = c
            .post(format!("{url}/responses"))
            .json(&body)
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        let mut parser = stream::Lines::default();
        let mut events = vec![];
        for byte in raw.chunks(1) {
            events.extend(parser.feed(byte).unwrap())
        }
        for (i, e) in events.iter().enumerate() {
            assert_eq!(
                serde_json::from_slice::<Value>(e).unwrap()["sequence_number"],
                i
            );
        }
        let last: Value = serde_json::from_slice(events.last().unwrap()).unwrap();
        assert_eq!(last["type"], "response.completed");
        let r = &last["response"];
        assert_eq!(r["usage"]["total_tokens"], total);
        if total == 109 {
            assert_eq!(r["output"][1]["namespace"], "mcp__test");
            assert_eq!(r["output"][1]["arguments"], "{}");
            assert_eq!(r["output"][0]["content"][0]["text"], "Caffè")
        }
        let rows = meter::recent(&d.path().join("usage-events.jsonl"));
        assert_eq!(rows[0]["totalTokens"], total);
        assert_eq!(rows[0]["status"], 200);
    }
}
#[test]
fn replay() {
    let audio = json!({"role":"user","content":[{"type":"input_audio","audio_url":"data:audio/x;base64,abc"}]});
    let output = json!({"type":"function_call_output","output":"è".repeat(22000)});
    let mut v =
        json!({"input":[audio,output,{"role":"assistant"},output,output,output,output,audio]});
    let (saved, omitted) = bridge::trim_history(&mut v, true);
    assert_eq!(omitted, 1);
    assert!(saved > 40000);
    assert_eq!(v["input"][7], audio);
    assert_eq!(v["input"][3], output);
}
#[tokio::test]
async fn truncated_is_not_success() {
    let (d, url, c) = setup().await;
    let result = c
        .post(format!("{url}/responses"))
        .json(&json!({"model":"deepseek/deepseek-v4-flash","input":"truncated","stream":true}))
        .send()
        .await;
    if let Ok(r) = result {
        assert!(r.bytes().await.is_err())
    }
    assert_eq!(
        meter::recent(&d.path().join("usage-events.jsonl"))[0]["status"],
        502
    );
}

#[tokio::test]
async fn compaction_is_local_and_replayable() {
    let (_d, url, c) = setup().await;
    let request = json!({"model":"deepseek/deepseek-v4-flash","input":[{"role":"user","content":format!("keep me {CALLER}")},{"type":"function_call","name":"read","call_id":"c","arguments":"{}"},{"type":"function_call_output","call_id":"c","output":"ok"},{"type":"compaction_trigger"}],"stream":false});
    let mut result = c
        .post(format!("{url}/responses"))
        .json(&request)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert!(
        result["output"][0]["encrypted_content"]
            .as_str()
            .unwrap()
            .starts_with("kcr2:")
    );
    let mut next = json!({"input":result["output"].take()});
    checkpoint::expand(&mut next).unwrap();
    let s = next.to_string();
    assert!(s.contains("keep me") && s.contains("tool_result") && !s.contains(CALLER));
}
#[test]
fn retired_model_is_not_a_route() {
    let (d, _) = fixture();
    fs::write(
        d.path().join("merged-models.json"),
        r#"{"models":[{"slug":"opencode-go/ox-alpha"},{"slug":"x-preview-f-free"}]}"#,
    )
    .unwrap();
    let cat = catalog::Catalog::load(d.path().into()).unwrap();
    assert!(cat.listed.is_empty());
    assert!(cat.route("opencode-go/ox-alpha", false).is_err());
}
#[test]
fn native_slices_preserve_unmodified_data() {
    let input = json!({"model":"gpt-6.3-astra","input":[{"role":"user","content":[{"type":"input_audio","audio_url":"data:audio/x;base64,abc"}]},{"type":"function_call_output","output":"😀".repeat(9000)},{"role":"assistant"},{"type":"function_call_output","output":"a"},{"type":"function_call_output","output":"b"},{"type":"function_call_output","output":"c"},{"type":"function_call_output","output":"d"}]});
    let bytes = bytes::Bytes::from(input.to_string());
    let env: replay::Envelope = serde_json::from_slice(&bytes).unwrap();
    let edits = replay::Edits::plan(&bytes, env.input, true).unwrap();
    let pieces = edits.pieces(bytes.clone());
    assert_eq!(pieces.len(), 5);
    assert_eq!(pieces[0].as_ptr(), bytes.as_ptr());
    let mut expected = input;
    bridge::trim_history(&mut expected, true);
    assert_eq!(
        serde_json::from_slice::<Value>(&pieces.concat()).unwrap(),
        expected
    );
}
#[test]
fn stateless_and_extended_context_history() {
    let original = json!({"model":"gpt-5.6-sol-1m","store":true,"include":["other"],"prompt_cache_retention":"24h","previous_response_id":"old","temperature":0.4,"tools":[{"name":"a".repeat(4097)}],"input":[{"role":"user","content":"ciao"}]});
    let b = bytes::Bytes::from(original.to_string());
    let env: replay::Envelope = serde_json::from_slice(&b).unwrap();
    let edits = replay::Edits::plan(&b, env.input, true).unwrap();
    let parts = edits
        .native(b.clone(), &env.model, replay::Mode::Http, true)
        .unwrap();
    let v: Value = serde_json::from_slice(&parts.concat()).unwrap();
    assert_eq!(v["model"], "gpt-5.6-sol");
    assert_eq!(v["store"], false);
    assert_eq!(v["tools"], original["tools"]);
    assert_eq!(v["input"], original["input"]);
    assert_eq!(
        v["include"],
        json!(["other", "reasoning.encrypted_content"])
    );
    for k in [
        "prompt_cache_retention",
        "previous_response_id",
        "temperature",
    ] {
        assert!(v.get(k).is_none())
    }
}

#[tokio::test]
async fn native_usage_and_local_health() {
    let (d, url, c) = setup().await;
    let r = c
        .post(format!("{url}/responses"))
        .bearer_auth("native")
        .json(&json!({"model":"gpt-6.3-astra","stream":true,"input":"hello"}))
        .send()
        .await
        .unwrap();
    let raw = r.text().await.unwrap();
    assert!(raw.contains("response.completed"));
    let health = c
        .get(format!("{url}/health"))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(health["activity"]["activeCount"], 0);
    let events = meter::recent(&d.path().join("usage-events.jsonl"));
    assert_eq!(events[0]["totalTokens"], 44);
    assert!(!events[0].to_string().contains("hello"));
}
#[tokio::test]
async fn parallel_no_leaked_permits() {
    let (d, url, c) = setup().await;
    for _ in 0..4 {
        let requests = (0..12).map(|_| {
            c.post(format!("{url}/responses"))
                .json(&json!({"model":"deepseek/deepseek-v4-flash","input":"hello"}))
                .send()
        });
        for r in futures_util::future::join_all(requests).await {
            assert_eq!(r.unwrap().status(), 200);
        }
    }
    let events = meter::recent(&d.path().join("usage-events.jsonl"));
    assert_eq!(events.len(), 48);
}

#[test]
fn pool_respects_quota_sticky_expiration_and_cooldowns() {
    let pool = pool::Pool::default();
    let mut h = axum::http::HeaderMap::new();
    h.insert("thread-id", "abc".parse().unwrap());
    let mut s = json!({"policy":{"enabled":true,"mode":"pool","stickyLimit":2},"accounts":{
    "acct_aaaaaaaa":{"state":"active","quota":{"windows":[{"remaining":10,"limit":100}]}},
    "acct_bbbbbbbb":{"state":"active","quota":{"windows":[{"remaining":70,"limit":100}]}},
    "acct_cccccccc":{"state":"active","paused":true,"quota":{"windows":[{"remaining":100,"limit":100}]}},
    "acct_dddddddd":{"state":"active","health":{"state":"reauth-required"}}
    }});
    let pick = |s: &Value| pool.select(s, None, &h, |_| Some(())).unwrap().0;
    assert_eq!(pick(&s), "acct_bbbbbbbb");
    s["accounts"]["acct_aaaaaaaa"]["quota"]["windows"][0]["remaining"] = json!(95);
    assert_eq!(pick(&s), "acct_bbbbbbbb");
    assert_eq!(pick(&s), "acct_aaaaaaaa");
    pool.observe("acct_aaaaaaaa", 429, &h);
    assert_eq!(pick(&s), "acct_bbbbbbbb");
    assert!(
        pool.select(&s, Some("acct_cccccccc"), &h, |_| Some(()))
            .is_none()
    );
    s["policy"]["enabled"] = json!(false);
    assert!(pool.select(&s, None, &h, |_| Some(())).is_none());
}
#[test]
fn round_robin_and_pinned_session() {
    let pool = pool::Pool::default();
    let h = Default::default();
    let mut s = json!({"policy":{"enabled":true,"mode":"pool","strategy":"round-robin"},"accounts":{
    "acct_aaaaaaaa":{"state":"active"},"acct_bbbbbbbb":{"state":"active"},"../../unsafe":{"state":"active"}
    }});
    let pick = |s: &Value| pool.select(s, None, &h, |_| Some(())).unwrap().0;
    assert_ne!(pick(&s), pick(&s));
    s["policy"]["selectedAccountId"] = json!("acct_aaaaaaaa");
    assert_eq!(pick(&s), "acct_bbbbbbbb");
    s["policy"]["mode"] = json!("switch");
    assert_eq!(pick(&s), "acct_aaaaaaaa");
    assert!(pool.select(&s, None, &h, |_| None::<()>).is_none());
    s["policy"]["selectedAccountId"] = Value::Null;
    assert!(pool.select(&s, None, &h, |_| Some(())).is_none());
}

#[tokio::test]
async fn gemini_models_count_and_conversion() {
    let (_d, url, c) = setup().await;
    let url = format!("{}/gemini/v1beta/models", url.trim_end_matches("/v1"));
    let list = c
        .get(&url)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(list["models"].as_array().unwrap().len(), 4);
    let base = format!("{url}/deepseek/deepseek-v4-flash");
    let body = json!({"contents":[{"parts":[{"text":"ciao"}]}]});
    let r = c
        .post(format!("{base}:countTokens"))
        .json(&body)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(
        r["totalTokens"],
        body["contents"].to_string().len().div_ceil(4)
    );
    let r = c
        .post(format!("{base}:generateContent"))
        .header("x-goog-api-key", "client-only")
        .json(&body)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(r["candidates"][0]["content"]["parts"][0]["text"], "ciao");
    assert_eq!(r["usageMetadata"]["totalTokenCount"], 15);
    for (path, status) in [
        ("missing:generateContent", 404),
        ("deepseek/deepseek-v4-flash:embedContent", 501),
        ("deepseek/deepseek-v4-flash:streamGenerateContent", 400),
    ] {
        assert_eq!(
            c.post(format!("{url}/{path}"))
                .json(&body)
                .send()
                .await
                .unwrap()
                .status(),
            status
        );
    }
}
#[tokio::test]
async fn gemini_sse_function_once() {
    let (_d, url, c) = setup().await;
    let body = json!({"contents":[{"parts":[{"text":"ciao"}]}],"tools":[{"functionDeclarations":[{"name":"mcp__test__hello"}]}]});
    let url = format!(
        "{}/gemini/v1beta/models/deepseek/deepseek-v4-flash:streamGenerateContent?alt=sse",
        url.trim_end_matches("/v1")
    );
    let res = c
        .post(url)
        .json(&body)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(res.matches("functionCall").count(), 1, "{res}");
    assert_eq!(res.matches("finishReason").count(), 1);
    assert!(res.contains("Caffè") && res.contains("mcp__test__hello"));
}
#[test]
fn gemini_pairs_parallel_calls() {
    let b = json!({"systemInstruction":{"parts":[{"text":"help"}]},"contents":[{"role":"model","parts":[{"functionCall":{"name":"find","args":{"x":1}}},{"functionCall":{"name":"find","args":{"x":2}}}]},{"role":"user","parts":[{"functionResponse":{"name":"find","response":{"y":3}}},{"functionResponse":{"name":"find","response":{"y":4}}}]}],"generationConfig":{"thinkingConfig":{"thinkingBudget":512}}});
    let v = gemini::payload("model", &b, false).unwrap();
    assert_eq!(v["instructions"], "help");
    assert_eq!(v["reasoning"]["effort"], "low");
    for n in 0..2 {
        assert_eq!(v["input"][n]["call_id"], v["input"][n + 2]["call_id"])
    }
    assert_ne!(v["input"][0]["call_id"], v["input"][1]["call_id"]);
}

#[tokio::test]
async fn quota_hops_are_metered_and_cooldowns_skip_empty_routes() {
    let (d, url, c) = setup().await;
    fs::write(
        d.path().join("failover.json"),
        r#"{"version":1,"enabled":true,"chain":["deepseek/deepseek-v4-flash","bedrock/ergo-1.0"]}"#,
    )
    .unwrap();
    for input in ["quota", "normal"] {
        let v = c
            .post(format!("{url}/responses"))
            .json(&json!({"model":"deepseek/deepseek-v4-flash","input":input}))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert!(v["result"].is_string(), "{v}");
    }
    let rows = meter::recent(&d.path().join("usage-events.jsonl"));
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[2]["status"], 429);
    for row in &rows[..2] {
        assert_eq!(row["provider"], "bedrock");
        assert_eq!(row["failoverFrom"], "deepseek/deepseek-v4-flash");
    }
}
#[tokio::test]
async fn no_swap_for_permissions_or_bad_policy() {
    let (d, url, c) = setup().await;
    for (input, status) in [("permission", 403), ("quota", 429)] {
        if input == "quota" {
            fs::write(d.path().join("failover.json"), "{broken").unwrap();
        }
        let r = c
            .post(format!("{url}/responses"))
            .json(&json!({"model":"deepseek/deepseek-v4-flash","input":input}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), status);
    }
    assert_eq!(meter::recent(&d.path().join("usage-events.jsonl")).len(), 2);
}
#[test]
fn quota_limits_and_entitlements() {
    use axum::http::{HeaderMap, StatusCode};
    for (status, seconds, body, ok) in [
        (402, 0, "empty", true),
        (402, 65, "upgrade your plan", false),
        (429, 60, "slow down", false),
        (429, 61, "slow down", true),
        (401, 120, "insufficient_quota", false),
        (403, 120, "out of credits", false),
        (500, 120, "quota exhausted", false),
    ] {
        let mut h = HeaderMap::new();
        h.insert("retry-after", seconds.to_string().parse().unwrap());
        assert_eq!(
            failover::classify(StatusCode::from_u16(status).unwrap(), &h, body.as_bytes())
                .is_some(),
            ok
        );
    }
}
#[tokio::test]
async fn memory_admission_is_shared_and_released() {
    use axum::http::StatusCode;
    let budget = transport::Budget::new(2 * 65536);
    let (data, guard) = budget.read(Body::from(vec![2u8; 65537])).await.unwrap();
    assert_eq!(data.len(), 65537);
    assert_eq!(
        budget.read(Body::from("a")).await.unwrap_err(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    drop(guard);
    let chunks: Vec<Result<bytes::Bytes, std::io::Error>> = vec![
        Ok("abc".into()),
        Ok("".into()),
        Ok("def".into()),
        Ok("g".into()),
    ];
    let (body, guard) = budget
        .read(Body::from_stream(futures_util::stream::iter(chunks)))
        .await
        .unwrap();
    assert_eq!(body, "abcdefg");
    drop(guard);
    let bad: Vec<Result<bytes::Bytes, std::io::Error>> =
        vec![Ok("abc".into()), Err(std::io::Error::other("aborted"))];
    assert_eq!(
        budget
            .read(Body::from_stream(futures_util::stream::iter(bad)))
            .await
            .unwrap_err(),
        StatusCode::BAD_REQUEST
    );
    assert!(budget.read(Body::from(vec![0u8; 131072])).await.is_ok());
}
#[tokio::test]
async fn explicitly_replayable_requests_keep_identical_body() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let count = Arc::new(AtomicUsize::new(0));
    let counter = count.clone();
    let mock = serve(Router::new().fallback(move |r: Request| {
        let ctr = counter.clone();
        async move {
            let data = to_bytes(r.into_body(), 1024).await.unwrap();
            assert_eq!(data, "sample body");
            if ctr.fetch_add(1, Ordering::Relaxed) == 0 {
                axum::http::StatusCode::SERVICE_UNAVAILABLE
            } else {
                axum::http::StatusCode::OK
            }
        }
    }))
    .await;
    let mut retries = 0;
    let r = transport::send(
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .post(mock),
        vec!["sample ".into(), "body".into()],
        true,
        &mut retries,
    )
    .await
    .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(retries, 1);
    assert_eq!(count.load(Ordering::Relaxed), 2);
}

#[test]
fn settings_preserve_unknown_fields_and_separate_native_policy() {
    use settings::OptionId::*;
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("tool-result-aging.json");
    fs::write(
        &p,
        r#"{"version":1,"enabled":false,"retentionTtlDays":0,"other":"keep"}"#,
    )
    .unwrap();
    Native.set(d.path(), true).unwrap();
    let v = catalog::read(&p).unwrap();
    assert_eq!(v["enabled"], false);
    assert_eq!(v["nativeEnabled"], true);
    assert_eq!(v["other"], "keep");
    assert_eq!(v["retentionTtlDays"], 0);
    Failover.set(d.path(), false).unwrap();
    assert!(!Failover.enabled(d.path()));
    fs::write(&p, "{broken").unwrap();
    assert!(External.set(d.path(), true).is_err());
    assert_eq!(fs::read_to_string(p).unwrap(), "{broken");
}

#[test]
fn command_plan_split_lines_never_duplicate_completed_tools() {
    let mut d = commandcode::Decoder::default();
    let mut b = stream::Bridge::new(Default::default(), "model".into());
    for event in [
        json!({"type":"start-step"}),
        json!({"type":"text-delta","text":"caffè"}),
        json!({"type":"tool-input-start","id":"c","toolName":"test"}),
        json!({"type":"tool-input-delta","id":"c","delta":"{}"}),
        json!({"type":"tool-call","toolCallId":"c","toolName":"test","input":{}}),
        json!({"type":"finish","finishReason":"tool-calls","totalUsage":{"inputTokens":88,"cachedInputTokens":30,"outputTokens":12}}),
    ] {
        for byte in format!("{event}\n").as_bytes().chunks(1) {
            d.feed(byte, &mut b).unwrap();
        }
    }
    let (v, _) = b.finish().unwrap();
    assert_eq!(v["output"].as_array().unwrap().len(), 2);
    assert_eq!(v["output"][1]["arguments"], "{}");
    assert_eq!(v["usage"]["input_tokens_details"]["cached_tokens"], 30);
    assert_eq!(v["output"][0]["content"][0]["text"], "caffè");
}
#[tokio::test]
async fn plan_matches_only_its_credential_and_preserves_usage() {
    use sha2::{Digest, Sha256};
    let (d, cat) = fixture();
    let plan = d.path().join("commandcode-plan.json");
    let mut meta = json!({"commandcode":{"providerApi":false,"credential":"wrong","observedAt":chrono::Utc::now().to_rfc3339()}});
    let route = cat
        .route("commandcode-messages/claude-opus-5", true)
        .unwrap();
    fs::write(&plan, meta.to_string()).unwrap();
    assert!(!commandcode::selected(d.path(), &route));
    meta["commandcode"]["credential"] = json!(&format!("{:x}", Sha256::digest("vendor"))[..16]);
    fs::write(&plan, meta.to_string()).unwrap();
    assert!(commandcode::selected(d.path(), &route));
    let mut app = server::App::new(cat).unwrap();
    app.mock = Some(
        serve(Router::new().fallback(|r: Request| async move {
            assert_eq!(r.uri().path(), "/alpha/generate");
            let v: Value =
                serde_json::from_slice(&to_bytes(r.into_body(), 65536).await.unwrap()).unwrap();
            assert_eq!(v["params"]["stream"], true);
            assert_eq!(v["params"]["messages"][0]["content"][0]["text"], "hello");
            [
                json!({"type":"text-delta","text":"ok"}),
                json!({"type":"finish","usage":{"inputTokens":42,"outputTokens":7}}),
            ]
            .map(|v| v.to_string())
            .join("\n")
        }))
        .await,
    );
    let base = serve(Arc::new(app).router()).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    for stream in [false, true] {
        let result=client.post(format!("{base}/_codex-router/{CALLER}/v1/responses")).json(&json!({"model":"commandcode-messages/claude-opus-5","input":"hello","stream":stream})).send().await.unwrap().text().await.unwrap();
        assert!(result.contains("\"total_tokens\":49"), "{result}");
        assert_eq!(result.contains("response.completed"), stream);
    }
}
#[test]
fn vendor_profile_preserves_explicit_no_tools() {
    let (_d, cat) = fixture();
    let mut v = json!({"reasoning_effort":"xhigh","tool_choice":"none","temperature":0.2});
    cat.apply_profile("deepseek/deepseek-v4-pro", &mut v);
    assert_eq!(v["tool_choice"], "none");
    assert_eq!(v["reasoning_effort"], "max");
    assert!(v.get("temperature").is_none());
}

#[test]
fn init_is_idempotent_and_picker_restores_models() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    catalog::Catalog::init(p).unwrap();
    let cat = catalog::Catalog::load(p.into()).unwrap();
    let key = cat.caller.clone();
    catalog::Catalog::init(p).unwrap();
    assert_eq!(key, catalog::Catalog::load(p.into()).unwrap().caller);
    assert!(!catalog::keys::discovery(p));
    let store = catalog::Store::new(cat);
    let before = store.current().unwrap();
    assert!(before.set_model("deepseek/deepseek-v4-pro", true).is_err());
    before.set_provider("deepseek", true).unwrap();
    before.set_model("deepseek/deepseek-v4-pro", true).unwrap();
    let active = store.current().unwrap();
    assert_eq!(active.listed.len(), 1);
    assert!(before.listed.is_empty());
    assert!(active.route("deepseek/deepseek-v4-pro", true).is_err());
    active.set_provider("deepseek", false).unwrap();
    assert!(store.current().unwrap().listed.is_empty());
    active.set_provider("deepseek", true).unwrap();
    assert_eq!(store.current().unwrap().listed.len(), 1);
    assert!(active.set_model("opencode-go/ox-alpha", true).is_err());
}
#[tokio::test]
async fn live_catalog_reload_uses_one_snapshot_per_turn() {
    let (d, url, c) = setup().await;
    let path = d.path().join("merged-models.json");
    let get = || c.get(format!("{url}/models")).send();
    assert_eq!(
        get().await.unwrap().json::<Value>().await.unwrap()["data"]
            .as_array()
            .unwrap()
            .len(),
        4
    );
    fs::write(&path, "{").unwrap();
    assert_eq!(get().await.unwrap().status(), 503);
    settings::atomic(
        d.path(),
        "merged-models.json",
        &json!({"models":[{"slug":"gpt-6.3-astra"}]}),
    )
    .unwrap();
    assert_eq!(
        get().await.unwrap().json::<Value>().await.unwrap()["data"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}
#[tokio::test]
async fn local_vision_deduplicates_and_refuses_remote_endpoints() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let (d, cat) = fixture();
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let base = serve(Router::new().fallback(move |r: Request| {
        let calls = count.clone();
        async move {
            assert_eq!(r.uri().path(), "/v1/chat/completions");
            assert!(!r.headers().contains_key("authorization"));
            let request = to_bytes(r.into_body(), 65536).await.unwrap();
            assert!(!String::from_utf8_lossy(&request).contains("private sentence"));
            calls.fetch_add(1, Ordering::Relaxed);
            Json(json!({"choices":[{"message":{"content":"a green ticket"}}]}))
        }
    }))
    .await;
    let client = local::client().unwrap();
    let m = "deepseek/deepseek-v4-pro";
    let image = json!({"type":"input_image","image_url":"data:image/png;base64,AAAA"});
    let mut body = json!({"input":[{"role":"user","content":[{"type":"input_text","text":"private sentence"},image,image]}]});
    for host in [
        "https://example.invalid",
        "http://127.0.0.1@example.invalid",
        &base,
    ] {
        settings::atomic(d.path(),"vision-bridge.json",&json!({"version":1,"enabled":true,"engine":"local","local":{"baseUrl":format!("{host}/v1"),"model":"vision:3b"}})).unwrap();
        assert_eq!(
            local::describe(&client, &cat, m, &mut body, None)
                .await
                .is_ok(),
            host == base
        );
    }
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert!(!body.to_string().contains("base64"));
    assert!(body.to_string().contains("green ticket"));
}
#[tokio::test]
async fn local_lifecycle_is_loopback_only() {
    let url = serve(Router::new().fallback(|r: Request| async move {
        let data = match r.uri().path() {
            "/api/tags" => json!({"models":[{"name":"test:1","size":50}]}),
            "/v1/models" => json!({"data":[{"id":"test:1"}]}),
            "/api/pull" | "/api/generate" => json!({"status":"success"}),
            "/api/delete" => {
                assert_eq!(r.method(), "DELETE");
                json!({})
            }
            "/v1/chat/completions" => json!({"usage":{"completion_tokens":12}}),
            _ => panic!(),
        };
        Json(data)
    }))
    .await;
    let c = local::client().unwrap();
    for studio in [true, false] {
        assert_eq!(
            local::action(&c, &url, studio, "list", "").await.unwrap()["models"][0]["id"],
            "test:1"
        );
    }
    for op in ["pull", "load", "unload", "benchmark", "remove"] {
        local::action(&c, &url, false, op, "test:1").await.unwrap();
    }
    assert!(
        local::action(&c, &url, false, "pull", "../bad")
            .await
            .is_err()
    );
    assert!(
        local::action(&c, "https://external.invalid", false, "list", "")
            .await
            .is_err()
    );
    let (d, cat) = fixture();
    cat.set_provider("local", true).unwrap();
    let new = catalog::Catalog::load(d.path().into()).unwrap();
    new.register("local", "test:1", 8192, true).unwrap();
    let new = catalog::Catalog::load(d.path().into()).unwrap();
    assert!(new.supports_images("local/test:1"));
    assert!(new.route("local/test:1", true).unwrap().key.is_none());
}

#[tokio::test]
async fn network_recovers_when_listener_returning_after_outage() {
    let sock = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = sock.local_addr().unwrap();
    drop(sock);
    let restoring = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let server = TcpListener::bind(addr).await.unwrap();
        axum::serve(server, Router::new().fallback(|| async { "restored" }))
            .await
            .unwrap()
    });
    let mut retries = 0;
    let request = local::client().unwrap().post(format!("http://{addr}/test"));
    let res = transport::send(request, vec!["hello".into()], false, &mut retries)
        .await
        .unwrap();
    assert_eq!(res.text().await.unwrap(), "restored");
    assert_eq!(retries, 1);
    restoring.abort();
}
#[tokio::test]
async fn no_duplicate_on_half_stream_and_no_replay_after_failure() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let count = Arc::new(AtomicUsize::new(0));
    let n = count.clone();
    let (_d, cat) = fixture();
    let mut app = server::App::new(cat).unwrap();
    app.mock=Some(serve(Router::new().fallback(move ||{
 n.fetch_add(1,Ordering::Relaxed);async{
 let stream=async_stream::stream!{
 yield Ok::<_,std::io::Error>("data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\",\"call_id\":\"one\"}}\n\n");
 tokio::time::sleep(std::time::Duration::from_millis(40)).await;
 yield Err(std::io::Error::other("simulated network drop"));
 };
 Response::builder().header("content-type","text/event-stream").body(Body::from_stream(stream)).unwrap()
 }})).await);
    let url = serve(Arc::new(app).router()).await;
    let mut r = local::client()
        .unwrap()
        .post(format!("{url}/_codex-router/{CALLER}/v1/responses"))
        .bearer_auth("test-only")
        .json(&json!({"model":"gpt-6.3-astra","stream":true,"input":"hello"}))
        .send()
        .await
        .unwrap();
    let mut data = vec![];
    loop {
        match r.chunk().await {
            Ok(Some(part)) => data.extend(part),
            Err(_) => break,
            Ok(None) => panic!("missing stream error"),
        }
    }
    assert_eq!(
        String::from_utf8(data)
            .unwrap()
            .matches("function_call")
            .count(),
        1
    );
    assert_eq!(count.load(Ordering::Relaxed), 1);
}
#[tokio::test]
async fn cancellation_stops_backoff_and_429_never_retries() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let count = Arc::new(AtomicUsize::new(0));
    let n = count.clone();
    let url = serve(Router::new().fallback(move |req: Request| {
        n.fetch_add(1, Ordering::Relaxed);
        async move {
            if req.uri().path() == "/quota" {
                axum::http::StatusCode::TOO_MANY_REQUESTS
            } else {
                axum::http::StatusCode::BAD_GATEWAY
            }
        }
    }))
    .await;
    let client = local::client().unwrap();
    let mut retries = 0;
    let res = transport::send(
        client.post(format!("{url}/quota")),
        vec!["x".into()],
        true,
        &mut retries,
    )
    .await
    .unwrap();
    assert_eq!(res.status(), 429);
    assert_eq!(retries, 0);
    let operation = transport::send(client.post(&url), vec!["x".into()], true, &mut retries);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), operation)
            .await
            .is_err()
    );
    tokio::time::sleep(std::time::Duration::from_millis(310)).await;
    assert_eq!(count.load(Ordering::Relaxed), 2);
    assert_eq!(retries, 0);
}
#[tokio::test]
async fn oauth_refresh_coalesces_and_retains_new_session() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let (d, _) = fixture();
    let home = d.path().join("isolated-home/.kimi-code");
    fs::create_dir_all(home.join("credentials")).unwrap();
    fs::write(home.join("device_id"), "test-device").unwrap();
    let file = home.join("credentials/kimi-code.json");
    fs::write(
        &file,
        json!({"access_token":"expired","refresh_token":"mock-refresh","expires_at":1}).to_string(),
    )
    .unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    let n = count.clone();
    let url = serve(Router::new().fallback(move |r: Request| {
        n.fetch_add(1, Ordering::Relaxed);
        async move {
            assert_eq!(r.headers()["x-msh-device-id"], "test-device");
            let bytes = to_bytes(r.into_body(), 1024).await.unwrap();
            assert!(String::from_utf8_lossy(&bytes).contains("refresh_token=mock-refresh"));
            Json(json!({"access_token":"new","refresh_token":"rotated","expires_in":3600}))
        }
    }))
    .await;
    let c = local::client().unwrap();
    let sessions = futures_util::future::join_all(
        (0..6).map(|_| oauth::resolve(d.path(), oauth::KIMI, &c, Some(&url))),
    )
    .await;
    for r in sessions {
        assert_eq!(r.unwrap().token, "new");
    }
    assert_eq!(count.load(Ordering::Relaxed), 1);
    assert_eq!(catalog::read(&file).unwrap()["refresh_token"], "rotated");
    settings::atomic(
        d.path(),
        "discovery-mode.json",
        &json!({"version":1,"discovery":"disabled"}),
    )
    .unwrap();
    assert!(
        oauth::resolve(d.path(), oauth::KIMI, &c, Some(&url))
            .await
            .is_err()
    );
}
#[tokio::test]
async fn google_and_grok_oauth_use_distinct_protocols() {
    let (d, _) = fixture();
    let p = d.path();
    let future = chrono::Utc::now().timestamp() + 3600;
    fs::create_dir_all(p.join("isolated-home/.grok")).unwrap();
    fs::write(
        p.join("isolated-home/.grok/auth.json"),
        json!({"https://auth.x.ai::local":{"key":"mock-grok","expires_at":future}}).to_string(),
    )
    .unwrap();
    settings::atomic(
        p,
        "antigravity-oauth.json",
        &json!({"access_token":"mock-google","expires_at":future,"project_id":"test-project"}),
    )
    .unwrap();
    let google = "antigravity-oauth/gemini-3.5-flash";
    let grok = "grok-oauth/grok-4.5";
    settings::atomic(
        p,
        "enabled-providers.json",
        &json!({"version":1,"providers":[oauth::GOOGLE,oauth::GROK]}),
    )
    .unwrap();
    settings::atomic(
        p,
        "merged-models.json",
        &json!({"models":[{"slug":google},{"slug":grok}]}),
    )
    .unwrap();
    let mut app = server::App::new(catalog::Catalog::load(p.to_owned()).unwrap()).unwrap();
    app.mock=Some(serve(Router::new().fallback(|r:Request|async move{
 if r.uri().path()=="/responses"{
 assert_eq!(r.headers()["authorization"],"Bearer mock-grok");
 return Json(json!({"result":"ok"})).into_response()
 }
 assert_eq!(r.uri().path(),"/v1internal:streamGenerateContent");assert_eq!(r.headers()["authorization"],"Bearer mock-google");
 let data:Value=serde_json::from_slice(&to_bytes(r.into_body(),65536).await.unwrap()).unwrap();
 assert_eq!(data["project"],"test-project");assert_eq!(data["request"]["contents"][0]["parts"][0]["text"],"hello");
 let result=json!({"response":{"candidates":[{"content":{"parts":[{"text":"ok"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":2}}});
 ([("content-type","text/event-stream")],format!("data: {result}\n\n")).into_response()
 })).await);
    let url = serve(Arc::new(app).router()).await;
    for model in [google, grok] {
        let result = local::client()
            .unwrap()
            .post(format!("{url}/_codex-router/{CALLER}/v1/responses"))
            .json(&json!({"model":model,"input":"hello","stream":false}))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        if model == google {
            assert_eq!(result["usage"]["total_tokens"], 5, "{result}")
        } else {
            assert_eq!(result["result"], "ok")
        }
    }
}

#[test]
fn accounts_reject_unknown_ids_and_preserve_unrelated_profiles() {
    let (d, _) = fixture();
    let p = d.path();
    let a = accounts::change(p, "add", "First").unwrap();
    let id = a["accounts"][0]["id"].as_str().unwrap();
    assert!(accounts::change(p, "select", id).is_err());
    accounts::change(p, "add", "Second").unwrap();
    accounts::change(p, "pause", id).unwrap();
    let status = accounts::change(p, "strategy", "round-robin").unwrap();
    assert_eq!(status["strategy"], "round-robin");
    assert!(
        status["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["id"] == id && v["paused"] == true)
    );
    assert!(accounts::change(p, "resume", "../../home").is_err());
    let result = accounts::change(p, "remove", id).unwrap();
    assert_eq!(result["accounts"][0]["label"], "Second");
    assert!(p.join("chatgpt-accounts").join(id).is_dir());
}
#[test]
fn sse_heartbeat_only_between_full_events() {
    let mut lines = stream::Lines::default();
    assert!(lines.at_boundary());
    lines.feed(b"event: response.completed\r\n").unwrap();
    assert!(!lines.at_boundary());
    lines.feed(b"data: {").unwrap();
    assert!(!lines.at_boundary());
    lines.feed(b"}\n\n").unwrap();
    assert!(lines.at_boundary());
}

#[test]
fn catalog_aliases_survive_provider_changes_and_update_only_managed_clients() {
    let (d, cat) = fixture();
    let p = d.path();
    let slot = "gpt-6.3-astra";
    let routed = "deepseek/deepseek-v4-pro";
    settings::atomic(p,"native-models.json",&json!({"models":[{"slug":"other","visibility":"list","priority":0},{"slug":slot,"visibility":"list","priority":1}]})).unwrap();
    settings::atomic(
        p,
        "native-aliases.json",
        &json!({"version":1,"aliases":{(slot):routed}}),
    )
    .unwrap();
    settings::atomic(
        p,
        "model-picker.json",
        &json!({"version":1,"hidden":[],"visible":[routed]}),
    )
    .unwrap();
    settings::atomic(
        p,
        "gemini-models.json",
        &json!({"models":["old"],"defaultModel":"old","extra":"keep"}),
    )
    .unwrap();
    cat.publish().unwrap();
    let a = catalog::read(&p.join("native-aliases.json")).unwrap();
    assert_eq!(a["aliases"][slot], routed);
    let g = catalog::read(&p.join("gemini-models.json")).unwrap();
    assert_eq!(g["defaultModel"], routed);
    assert_eq!(g["extra"], "keep");
    assert!(!p.join("dsh-models.json").exists());
    assert!(cat.set_model(routed, false).is_err());
    assert_eq!(catalog::read(&p.join("native-aliases.json")).unwrap(), a);
}
#[tokio::test]
async fn discovery_never_returns_keys_or_retired_models() {
    let (_d, cat) = fixture();
    let url=serve(Router::new().fallback(|r:Request|async move{
 assert_eq!(r.headers()["authorization"],"Bearer vendor");
 Json(json!({"data":[{"id":"ox-alpha"},{"id":"x-preview-f-free"},{"id":"deepseek-v4-pro","context_length":65536},{"id":"new-model","vision":true,"private":"never-output"}]}))
 })).await;
    let result = cat.discover("deepseek", Some(&url)).await.unwrap();
    assert_eq!(result["models"].as_array().unwrap().len(), 2);
    assert_eq!(result["models"][0]["registered"], true);
    assert!(!result.to_string().contains("never-output"));
    assert!(!result.to_string().contains("vendor"));
}
#[test]
fn service_plan_is_separate_and_has_no_shell() {
    let xml = service::definition(std::path::Path::new("/test/Better & Codex"), 14202).unwrap();
    assert!(
        xml.contains("io.github.codexswitch.app")
            && xml.contains("Better &amp; Codex")
            && xml.contains("background")
    );
    assert!(!xml.contains("/bin/sh"));
    assert!(service::definition(std::path::Path::new("relative"), 14202).is_err());
}

#[tokio::test]
async fn explicit_vision_route_only_receives_image() {
    let (d, _) = fixture();
    let p = d.path();
    settings::atomic(p,"merged-models.json",&json!({"models":[{"slug":"gpt-6.3-astra","input_modalities":["text","image"]},{"slug":"deepseek/deepseek-v4-pro"}]})).unwrap();
    let cat = catalog::Catalog::load(p.to_owned()).unwrap();
    local::vision_setting(&cat, "model=gpt-6.3-astra").unwrap();
    let mut app = server::App::new(cat).unwrap();
    app.mock=Some(serve(Router::new().fallback(|r:Request|async move{
 let (h,b)=r.into_parts();let bytes=to_bytes(b,1024*1024).await.unwrap();
 let data=String::from_utf8(bytes.to_vec()).unwrap();
 if h.uri.path()=="/responses"{
 assert!(data.contains("base64,AAAA")&&!data.contains("other private data"));
 assert_eq!(h.headers["authorization"],"Bearer mock-native");
 return ([("content-type","text/event-stream")],"data: {\"type\":\"response.output_text.delta\",\"delta\":\"green ticket\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":1}}}\n\n").into_response();
 }
 assert_eq!(h.headers["authorization"],"Bearer vendor");
 assert!(!data.contains("base64,AAAA")&&data.contains("green ticket")&&data.contains("other private data"));
 Json(json!({"choices":[{"message":{"content":"ok"}}]})).into_response()
 })).await);
    let url = serve(Arc::new(app).router()).await;
    let result=local::client().unwrap().post(format!("{url}/_codex-router/{CALLER}/v1/responses")).bearer_auth("mock-native").json(&json!({"model":"deepseek/deepseek-v4-pro","input":[{"role":"user","content":[{"type":"input_text","text":"other private data"},{"type":"input_image","image_url":"data:image/png;base64,AAAA"}]}]})).send().await.unwrap();
    assert_eq!(result.status(), 200);
    assert_eq!(meter::recent(&p.join("usage-events.jsonl")).len(), 2);
}
#[test]
fn summary_counts_recovered_calls_without_retaining_messages() {
    let d = tempfile::tempdir().unwrap();
    let now = chrono::Utc::now().to_rfc3339();
    let row = json!({"at":now,"model":"sample","provider":"mock","inputTokens":30,"cachedInputTokens":9,"outputTokens":12,"retries":2,"status":200,"unexpected":"private text"});
    let mut other = row.clone();
    other["status"] = json!(502);
    other["retries"] = json!(0);
    fs::write(
        d.path().join("usage-events.jsonl"),
        format!("bad data\n{row}\n{other}\n"),
    )
    .unwrap();
    let s = meter::summary(d.path(), 7).unwrap();
    assert_eq!(s["totals"]["totalTokens"], 84);
    assert_eq!(s["providers"]["mock"]["recovered"], 1);
    assert_eq!(s["models"]["sample"]["errors"], 1);
    assert!(!s.to_string().contains("private text"));
    assert!(meter::summary(d.path(), 0).is_err());
}

#[tokio::test]
async fn native_large_body_replays_identical_zstd_with_small_window() {
    use std::io::Read;
    let input = vec![
        bytes::Bytes::from("a".repeat(1150000)),
        bytes::Bytes::from("b".repeat(1130000)),
    ];
    let (parts, encoded) = transport::native_body(input.clone()).await;
    assert!(encoded);
    assert_eq!(parts.len(), 1);
    let mut decoder = zstd::stream::read::Decoder::new(parts[0].as_ref()).unwrap();
    decoder.window_log_max(20).unwrap();
    let mut decoded = vec![];
    decoder.read_to_end(&mut decoded).unwrap();
    assert_eq!(decoded, input.concat());
    assert!(!transport::native_body(vec!["small".into()]).await.1);
}
#[test]
fn old_provider_ids_are_normalized_before_native_replay() {
    let b=bytes::Bytes::from(json!({"model":"gpt-6.3-astra","input":[{"type":"function_call","id":"other","call_id":"c__thought__suffix"},{"type":"function_call_output","call_id":"c__thought__suffix","output":"ok"},{"type":"reasoning","encrypted_content":"gAAAAA_test"}]}).to_string());
    let env: replay::Envelope = serde_json::from_slice(&b).unwrap();
    let edits = replay::Edits::plan(&b, env.input, false).unwrap();
    let body: Value = serde_json::from_slice(&edits.pieces(b).concat()).unwrap();
    assert!(body["input"][0].get("id").is_none());
    for i in [0, 1] {
        assert_eq!(body["input"][i]["call_id"], "c")
    }
    assert_eq!(body["input"][2]["encrypted_content"], "gAAAAA_test");
}

#[tokio::test]
async fn native_without_content_type_is_streamed_before_completion_and_metered() {
    let (d, cat) = fixture();
    let mut app = server::App::new(cat).unwrap();
    let signal = Arc::new(tokio::sync::Notify::new());
    let sent = signal.clone();
    app.mock=Some(serve(Router::new().fallback(move ||{
 let wait=sent.clone();
 async move{
 let s=async_stream::stream!{
 yield Ok::<_,std::io::Error>("da");
 yield Ok("ta: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n");
 wait.notified().await;
 yield Ok("data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":31,\"output_tokens\":4}}}\n\n");
 };
 Response::new(Body::from_stream(s))
 }})).await);
    let url = serve(Arc::new(app).router()).await;
    let result = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        let mut r = local::client()
            .unwrap()
            .post(format!("{url}/_codex-router/{CALLER}/v1/responses"))
            .bearer_auth("test-only")
            .json(&json!({"model":"gpt-6.3-astra","input":"a","stream":true}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.headers()["content-type"], "text/event-stream");
        let mut bytes = Vec::new();
        while !bytes.ends_with(b"\n\n") {
            bytes.extend(r.chunk().await.unwrap().unwrap())
        }
        assert!(bytes.starts_with(b"data: "));
        signal.notify_one();
        assert!(r.text().await.unwrap().contains("response.completed"));
    })
    .await;
    assert!(result.is_ok());
    let events = meter::recent(&d.path().join("usage-events.jsonl"));
    assert_eq!(events[0]["totalTokens"], 35);
    assert!(events[0]["firstTokenMs"].is_number());
}

#[test]
fn quota_follows_account_across_parallel_chats_and_survives_turn_end() {
    let dir = tempfile::tempdir().unwrap();
    let active = meter::Shared::default();
    let slots = Arc::new(tokio::sync::Semaphore::new(4));
    let start = |account: &str| {
        let t = meter::Turn::new(
            active.clone(),
            "gpt",
            "openai",
            dir.path().join("events"),
            Arc::new(slots.clone().try_acquire_owned().unwrap()),
        );
        let outdated = quota::stored(
            &json!({"windows":[{"windowDurationMins":10080,"remaining":98,"limit":100}]}),
        );
        t.bind_quota(quota::scope("profile", account.as_bytes()), outdated);
        t
    };
    let read = || {
        active
            .lock()
            .unwrap()
            .active
            .values()
            .map(|v| v["remaining"].as_u64().unwrap())
            .collect::<Vec<_>>()
    };
    let one = start("a");
    one.quota(quota::event(
        &json!({"rate_limits":{"primary":{"used_percent":26,"window_minutes":10080}}}),
    ));
    let two = start("a");
    assert_eq!(read(), [74, 74]);
    let other = start("b");
    assert_eq!(read(), [74, 74, 98]);
    one.quota(quota::event(
        &json!({"rate_limits":{"primary":{"used_percent":18,"window_minutes":300}}}),
    ));
    assert_eq!(read(), [82, 82, 98]);
    two.quota(quota::event(
        &json!({"rate_limits":{"secondary":{"used_percent":30,"window_minutes":10080}}}),
    ));
    assert_eq!(read(), [82, 82, 98]);
    drop(one);
    drop(two);
    drop(other);
    let _next = start("a");
    assert_eq!(read(), [82]);
    let data = fs::read_to_string(dir.path().join("events")).unwrap();
    assert!(!data.contains("quotaWindow") && !data.contains("quotaUntil"));
}

#[tokio::test]
async fn large_image_replay_is_pruned_before_native_upload_and_compaction() {
    let (d, cat) = fixture();
    let mut app = server::App::new(cat).unwrap();
    app.mock = Some(
        serve(Router::new().fallback(|r: Request| async move {
            let (h, b) = r.into_parts();
            let bytes = to_bytes(b, 128 * 1024).await.unwrap();
            let data = if h.headers.get("content-encoding").is_some() {
                zstd::decode_all(&bytes[..]).unwrap()
            } else {
                bytes.to_vec()
            };
            let v: Value = serde_json::from_slice(&data).unwrap();
            assert_eq!(v["input"][0]["output"][0]["type"], "input_text");
            assert_eq!(
                v["input"][2]["output"][0]["image_url"],
                "data:image/png;base64,AAAA"
            );
            assert_eq!(
                v["input"][3]["content"][0]["image_url"],
                "data:image/png;base64,BBBB"
            );
            Json(json!({"ok":true}))
        }))
        .await,
    );
    let base = serve(Arc::new(app).router()).await;
    let payload = json!({"model":"gpt-6.3-astra","input":[{"type":"function_call_output","call_id":"c","output":[{"type":"input_image","image_url":format!("data:image/png;base64,{}","a".repeat(2200000))}]},{"type":"custom_tool_call","call_id":"d"},{"type":"custom_tool_call_output","call_id":"d","output":[{"type":"input_image","image_url":"data:image/png;base64,AAAA"}]},{"role":"user","content":[{"type":"input_image","image_url":"data:image/png;base64,BBBB"}]}]});
    for path in ["responses", "responses/compact"] {
        let r = local::client()
            .unwrap()
            .post(format!("{base}/_codex-router/{CALLER}/v1/{path}"))
            .bearer_auth("test-only")
            .json(&payload)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        let events = meter::recent(&d.path().join("usage-events.jsonl"));
        assert_eq!(events[0]["omittedImages"], 1);
        assert!(events[0]["imageBytesSaved"].as_u64().unwrap() > 2100000);
    }
}

#[tokio::test]
async fn streaming_reducer_keeps_one_batch_in_a_small_budget() {
    let mut rows = vec![];
    for i in 0..15 {
        rows.push(json!({"type":"custom_tool_call","name":"read","call_id":format!("id{i}")}));
        rows.push(json!({"type":"custom_tool_call_output","call_id":format!("id{i}"),"output":[{"type":"input_text","text":"escaped \"]\\,["},{"type":"input_image","image_url":format!("data:image/png;base64,{}","a".repeat(490000))}]}));
    }
    let bytes = bytes::Bytes::from(
        json!({"input":rows,"model":"gpt-6.3-astra","meta":{"input":[1,2]}}).to_string(),
    );
    let reference = image_replay::reduce(bytes.clone()).unwrap();
    let chunks = bytes
        .chunks(8191)
        .map(|p| Ok::<_, std::io::Error>(bytes::Bytes::copy_from_slice(p)))
        .collect::<Vec<_>>();
    let budget = transport::Budget::new(3 * 1024 * 1024);
    let (actual, _permit, stats) = budget
        .receive(Body::from_stream(futures_util::stream::iter(chunks)), true)
        .await
        .unwrap();
    assert_eq!(stats.count, 14);
    assert_eq!(stats.saved, reference.1.saved);
    assert_eq!(actual, reference.0);
}
#[tokio::test]
async fn light_traffic_has_reserved_slots() {
    let (_d, c) = fixture();
    let app = Arc::new(server::App::new(c).unwrap());
    let _busy = app.reserve_bulk_for_test();
    let base = serve(app.router()).await;
    let result = local::client()
        .unwrap()
        .post(format!("{base}/_codex-router/{CALLER}/v1/responses"))
        .json(&json!({"model":"unknown"}))
        .send()
        .await
        .unwrap();
    assert_eq!(result.status(), 400);
}
#[test]
fn log_compaction_retains_middle_diagnostics() {
    let input = format!(
        "{}\nerror: cannot open file\nerror: cannot open file\n{}",
        "x".repeat(22000),
        "z".repeat(22000)
    );
    let (s, _) = bridge::shorten(&input).unwrap();
    assert_eq!(s.matches("error: cannot open file").count(), 1);
}

#[tokio::test]
async fn selected_account_survives_search_limit_and_client_rotation() {
    use axum::http::StatusCode;
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    let (d, c) = fixture();
    let jwt = |session: &str, issued: i64, exp: i64| {
        let claims = json!({"sub":"user","session_id":session,"iat":issued,"exp":exp,
            "https://api.openai.com/auth":{"chatgpt_account_id":"workspace"}});
        format!("test.{}.sig", URL_SAFE_NO_PAD.encode(claims.to_string()))
    };
    let future = chrono::Utc::now().timestamp() + 3600;
    let saved = jwt("selected", 1, future);
    let renewed = jwt("selected", 2, future);
    let other = jwt("other", 3, future);
    let dir = d.path();
    let home = dir.join("chatgpt-accounts/acct_aaaaaaaa");
    fs::create_dir_all(&home).unwrap();
    settings::atomic(
        dir,
        "discovery-mode.json",
        &json!({"version":1,"discovery":"enabled"}),
    )
    .unwrap();
    settings::atomic(
        &home,
        "auth.json",
        &json!({"tokens":{"access_token":saved,"account_id":"workspace"}}),
    )
    .unwrap();
    let mut state = json!({"version":1,"policy":{"enabled":true,"mode":"switch","selectedAccountId":"acct_aaaaaaaa"},
        "accounts":{"acct_aaaaaaaa":{"state":"active"}}});
    settings::atomic(dir, "chatgpt-account-pool.json", &state).unwrap();
    let mut app = server::App::new(c).unwrap();
    app.mock = Some(
        serve(Router::new().fallback(|r: Request| async move {
            assert_eq!(r.headers()["chatgpt-account-id"], "workspace");
            match r.uri().path() {
                "/alpha/search" => (StatusCode::TOO_MANY_REQUESTS, "limited").into_response(),
                "/responses/compact" => (StatusCode::SERVICE_UNAVAILABLE, "busy").into_response(),
                "/responses" => r.headers()["authorization"]
                    .to_str()
                    .unwrap()
                    .to_owned()
                    .into_response(),
                _ => panic!(),
            }
        }))
        .await,
    );
    let url = serve(Arc::new(app).router()).await;
    let client = local::client().unwrap();
    let post = |path: &str, token: &str| {
        client
            .post(format!("{url}/_codex-router/{CALLER}/v1/{path}"))
            .bearer_auth(token)
            .json(&json!({"model":"gpt-6.3-astra","input":"test"}))
            .send()
    };
    assert_eq!(post("alpha/search", &other).await.unwrap().status(), 429);
    let reply = post("responses", &other).await.unwrap();
    assert_eq!(reply.status(), 200);
    assert_eq!(reply.text().await.unwrap(), format!("Bearer {saved}"));
    state["policy"]["mode"] = json!("pool");
    settings::atomic(dir, "chatgpt-account-pool.json", &state).unwrap();
    assert_eq!(post("alpha/search", &other).await.unwrap().status(), 429);
    assert_eq!(post("responses", &other).await.unwrap().status(), 200);
    state["policy"]["mode"] = json!("switch");
    settings::atomic(dir, "chatgpt-account-pool.json", &state).unwrap();
    assert_eq!(
        post("responses/compact", &other).await.unwrap().status(),
        503
    );
    assert_eq!(
        post("responses", &renewed)
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
        format!("Bearer {renewed}")
    );
    assert_eq!(
        catalog::read(&home.join("auth.json")).unwrap()["tokens"]["access_token"],
        saved
    );
    let expired = jwt("selected", 1, 2);
    settings::atomic(
        &home,
        "auth.json",
        &json!({"tokens":{"access_token":expired,"account_id":"workspace"}}),
    )
    .unwrap();
    assert_eq!(post("responses", &other).await.unwrap().status(), 503);
    let replies = futures_util::future::join_all((0..6).map(|_| post("responses", &renewed))).await;
    for reply in replies {
        assert_eq!(
            reply.unwrap().text().await.unwrap(),
            format!("Bearer {renewed}")
        );
    }
    state["accounts"]["acct_aaaaaaaa"]["paused"] = json!(true);
    settings::atomic(dir, "chatgpt-account-pool.json", &state).unwrap();
    assert_eq!(post("responses", &renewed).await.unwrap().status(), 503);
}

mod websocket {
    use super::*;
    use axum::{
        extract::ws::{Message, WebSocketUpgrade},
        http::HeaderMap,
    };
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::{
        connect_async,
        tungstenite::{self, client::IntoClientRequest},
    };
    const MODEL: &str = "gpt-6.3-astra";
    async fn upstream(ws: WebSocketUpgrade, h: HeaderMap) -> Response {
        assert_eq!(h["authorization"], "Bearer native");
        assert!(!h.contains_key("cookie"));
        let mut reply=ws.on_upgrade(|mut socket|async move{
            while let Some(Ok(Message::Text(raw)))=socket.recv().await{
                let v:Value=serde_json::from_str(&raw).unwrap();
                assert_eq!(v["type"],"response.create");
                if v["input"]=="drop"{return}
                if v["input"]=="context"{
                    socket.send(Message::Text(json!({"type":"error","error":{"code":"context_length_exceeded","message":"private"}}).to_string().into())).await.unwrap();
                    return
                }
                if v["input"]=="wait"{
                    socket.send(Message::Text(json!({"type":"response.created","response":{"id":"resp_wait"}}).to_string().into())).await.unwrap();
                    let cancel=socket.recv().await.unwrap().unwrap().into_data();
                    assert_eq!(serde_json::from_slice::<Value>(&cancel).unwrap()["type"],"response.cancel");
                    socket.send(Message::Text(json!({"type":"response.cancelled"}).to_string().into())).await.unwrap();
                    continue
                }
                let mut events=vec![json!({"type":"response.created","response":{"id":"resp_demo","status":"in_progress"}})];
                if v["generate"]!=false{
                    events.push(json!({"type":"codex.rate_limits","rate_limits":{"primary":{"used_percent":27,"window_minutes":300}}}));
                    events.push(json!({"type":"response.output_item.done","item":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}}));
                }
                events.push(json!({"type":"response.completed","response":{"id":"resp_demo","status":"completed","previous_response_id":v["previous_response_id"],"usage":{"input_tokens":11,"output_tokens":3,"total_tokens":14},"output":[]}}));
                for e in events{if socket.send(Message::Text(e.to_string().into())).await.is_err(){return}}
            }
        });
        reply
            .headers_mut()
            .insert("x-codex-turn-state", "mock-state".parse().unwrap());
        reply
    }
    async fn server() -> (tempfile::TempDir, Arc<server::App>, String) {
        let (dir, cat) = fixture();
        let mut app = server::App::new(cat).unwrap();
        app.mock =
            Some(serve(Router::new().route("/responses", axum::routing::get(upstream))).await);
        let app = Arc::new(app);
        let root = serve(app.clone().router()).await;
        (dir, app, format!("{root}/_codex-router/{CALLER}/v1"))
    }
    fn request(base: &str, model: &str) -> tungstenite::handshake::client::Request {
        let mut r = format!("{}/responses", base.replace("http://", "ws://"))
            .into_client_request()
            .unwrap();
        r.headers_mut()
            .insert("authorization", "Bearer native".parse().unwrap());
        r.headers_mut().insert("cookie", "private".parse().unwrap());
        r.headers_mut().insert(
            "x-codex-turn-metadata",
            json!({"model":model}).to_string().parse().unwrap(),
        );
        r
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn large_history_is_pruned_before_websocket_upload() {
        let (dir, _, url) = server().await;
        let (mut client, _) = connect_async(request(&url, MODEL)).await.unwrap();
        let audio = json!({"role":"user","content":[{"type":"input_audio","audio_url":format!("data:audio/x;base64,{}", "a".repeat(600*1024))}]}).to_string();
        let mut frame = String::with_capacity(76 * 1024 * 1024);
        frame.push_str(r#"{"type":"response.create","model":"gpt-6.3-astra","input":["#);
        for _ in 0..128 {
            frame.push_str(&audio);
            frame.push(',');
        }
        frame.push_str(r#"{"role":"assistant"},{"role":"user","content":"next"}]}"#);
        client
            .send(tungstenite::Message::text(frame))
            .await
            .expect("upload history");
        loop {
            let reply = tokio::time::timeout(std::time::Duration::from_secs(8), client.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let event: Value = serde_json::from_slice(&reply.into_data()).unwrap();
            if event["type"] == "response.completed" {
                break;
            }
        }
        let rows = meter::recent(&dir.path().join("usage-events.jsonl"));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["omittedAudio"], 128);
        assert_eq!(rows[0]["status"], 200);
    }
    #[tokio::test]
    async fn oversized_ws_fallback_is_scoped_to_one_chat() {
        use tokio::io::AsyncWriteExt;
        let (dir, _, url) = server().await;
        let req = |id: &str| {
            let mut r = request(&url, MODEL);
            r.headers_mut().insert("thread-id", id.parse().unwrap());
            r
        };
        let (mut client, _) = connect_async(req("large")).await.unwrap();
        // Just the masked frame header is enough to trigger the length check.
        let mut header = vec![0x81, 0xff];
        header.extend_from_slice(&(128u64 * 1024 * 1024).to_be_bytes());
        header.extend_from_slice(&[0; 4]);
        client.get_mut().write_all(&header).await.unwrap();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), client.next())
            .await
            .unwrap();
        let Err(tungstenite::Error::Http(r)) = connect_async(req("large")).await else {
            panic!("expected immediate HTTP fallback")
        };
        assert_eq!(r.status(), 426);
        assert!(connect_async(req("small")).await.is_ok());
        assert!(meter::recent(&dir.path().join("usage-events.jsonl")).is_empty());
    }
    #[tokio::test]
    async fn twelve_parallel_websockets_and_http_overflow() {
        let (_dir, app, url) = server().await;
        let mut clients = vec![];
        for _ in 0..12 {
            let (mut client, _) = connect_async(request(&url, MODEL)).await.unwrap();
            client
                .send(tungstenite::Message::text(
                    json!({"type":"response.create","model":MODEL,"input":"wait"}).to_string(),
                ))
                .await
                .unwrap();
            client.next().await.unwrap().unwrap();
            clients.push(client);
        }
        assert_eq!(app.health()["activity"]["activeCount"], 12);
        let Err(tungstenite::Error::Http(r)) = connect_async(request(&url, MODEL)).await else {
            panic!("expected HTTP fallback")
        };
        assert_eq!(r.status(), 426);
        for c in &mut clients {
            c.send(tungstenite::Message::text(r#"{"type":"response.cancel"}"#))
                .await
                .unwrap();
            c.next().await.unwrap().unwrap();
        }
        assert_eq!(app.health()["activity"]["activeCount"], 0);
    }
    #[tokio::test]
    async fn native_reuse_warmup_and_account_switch() {
        let (dir, app, url) = server().await;
        let (mut client, reply) = connect_async(request(&url, MODEL)).await.unwrap();
        assert_eq!(reply.headers()["x-codex-turn-state"], "mock-state");
        let path = dir.path().join("usage-events.jsonl");
        for i in 0..3 {
            let mut msg = json!({"type":"response.create","input":[],"model":MODEL,"generate":i>0});
            if i > 0 {
                msg["previous_response_id"] = json!("resp_demo")
            }
            client
                .send(tungstenite::Message::text(msg.to_string()))
                .await
                .unwrap();
            loop {
                let frame = tokio::time::timeout(std::time::Duration::from_secs(3), client.next())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
                let event: Value = serde_json::from_slice(&frame.into_data()).unwrap();
                if event["type"] == "response.completed" {
                    if i > 0 {
                        assert_eq!(event["response"]["previous_response_id"], "resp_demo");
                    }
                    break;
                }
            }
            assert_eq!(app.health()["activity"]["activeCount"], 0);
            let rows = meter::recent(&path);
            assert_eq!(rows.len(), i);
            if i > 0 {
                assert_eq!(rows[0]["transport"], "websocket");
                assert_eq!(rows[0]["totalTokens"], 14);
                assert_eq!(app.activity.lock().unwrap().last["remaining"], 73);
            }
        }
        fs::write(dir.path().join("chatgpt-profile-switch.json"), "{}").unwrap();
        client
            .send(tungstenite::Message::text(
                json!({"type":"response.create","model":MODEL,"input":[]}).to_string(),
            ))
            .await
            .unwrap();
        assert!(!matches!(
            client.next().await,
            Some(Ok(tungstenite::Message::Text(_)))
        ));
        assert_eq!(meter::recent(&path).len(), 2);
    }
    #[tokio::test]
    async fn rejects_browser_and_falls_back_for_external_aliases_and_offline() {
        let (dir, _, url) = server().await;
        let rejected = async |req, code| {
            let Err(tungstenite::Error::Http(r)) = connect_async(req).await else {
                panic!("expected handshake rejection")
            };
            assert_eq!(r.status().as_u16(), code);
        };
        let mut browser = request(&url, MODEL);
        browser
            .headers_mut()
            .insert("origin", "https://example.com".parse().unwrap());
        rejected(browser, 403u16).await;
        rejected(request(&url, "deepseek/deepseek-v4-flash"), 426).await;
        fs::write(
            dir.path().join("native-aliases.json"),
            json!({"version":1,"aliases":{(MODEL):"deepseek/deepseek-v4-flash"}}).to_string(),
        )
        .unwrap();
        rejected(request(&url, MODEL), 426).await;
        let (_d, c) = fixture();
        let mut app = server::App::new(c).unwrap();
        app.mock = Some(serve(Router::new()).await);
        let url = serve(Arc::new(app).router()).await;
        rejected(
            request(&format!("{url}/_codex-router/{CALLER}/v1"), MODEL),
            426,
        )
        .await;
    }
    #[tokio::test]
    async fn cancellation_releases_activity_and_never_switches_to_external() {
        let (dir, app, url) = server().await;
        let (mut c, _) = connect_async(request(&url, MODEL)).await.unwrap();
        c.send(tungstenite::Message::text(
            json!({"type":"response.create","model":MODEL,"input":"wait"}).to_string(),
        ))
        .await
        .unwrap();
        c.next().await.unwrap().unwrap();
        assert_eq!(app.health()["activity"]["activeCount"], 1);
        c.send(tungstenite::Message::text(r#"{"type":"response.cancel"}"#))
            .await
            .unwrap();
        c.next().await.unwrap().unwrap();
        assert_eq!(app.health()["activity"]["activeCount"], 0);
        c.send(tungstenite::Message::text(
            json!({"type":"response.create","model":"deepseek/deepseek-v4-flash","input":[]})
                .to_string(),
        ))
        .await
        .unwrap();
        assert!(!matches!(
            c.next().await,
            Some(Ok(tungstenite::Message::Text(_)))
        ));
        let rows = meter::recent(&dir.path().join("usage-events.jsonl"));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["status"], 0);
    }
    #[tokio::test]
    async fn websocket_context_limit_is_not_a_transport_failure() {
        let (dir, app, url) = server().await;
        let (mut c, _) = connect_async(request(&url, MODEL)).await.unwrap();
        c.send(tungstenite::Message::text(
            json!({"type":"response.create","model":MODEL,"input":"context"}).to_string(),
        ))
        .await
        .unwrap();
        assert!(
            c.next()
                .await
                .unwrap()
                .unwrap()
                .to_string()
                .contains("context_length_exceeded")
        );
        let rows = meter::recent(&dir.path().join("usage-events.jsonl"));
        assert_eq!(rows[0]["streamError"], "context_limit");
        assert!(rows[0].get("status").is_none());
        assert!(!rows[0].to_string().contains("private"));
        assert_eq!(app.health()["activity"]["state"], "idle");
        let totals = &meter::summary(dir.path(), 1).unwrap()["totals"];
        assert_eq!(totals["errors"], 1);
        assert_eq!(totals["cancelled"], 0);
    }
    #[tokio::test]
    async fn disconnect_after_send_does_not_replay() {
        let (dir, app, url) = server().await;
        let (mut c, _) = connect_async(request(&url, MODEL)).await.unwrap();
        c.send(tungstenite::Message::text(
            json!({"type":"response.create","model":MODEL,"input":"drop"}).to_string(),
        ))
        .await
        .unwrap();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), c.next())
            .await
            .unwrap();
        let rows = meter::recent(&dir.path().join("usage-events.jsonl"));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["status"], 502);
        assert_eq!(app.health()["activity"]["activeCount"], 0);
    }
    #[tokio::test]
    #[ignore = "requires a Codex CLI with WebSocket support"]
    async fn isolated_codex_cli() {
        let (dir, _, url) = server().await;
        fs::write(
            dir.path().join("config.toml"),
            format!(
                r#"model_provider="fixture"
model="{MODEL}"
[model_providers.fixture]
name="Fixture"
base_url="{url}"
wire_api="responses"
supports_websockets=true
env_key="FIXTURE_KEY"
"#
            ),
        )
        .unwrap();
        let mut cmd = tokio::process::Command::new(std::env::var("CODEX_TEST_BIN").unwrap());
        cmd.args([
            "exec",
            "--ephemeral",
            "--ignore-rules",
            "--skip-git-repo-check",
            "-s",
            "read-only",
            "test",
        ])
        .current_dir(dir.path())
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", dir.path())
        .env("CODEX_HOME", dir.path())
        .env("FIXTURE_KEY", "native")
        .env("HTTPS_PROXY", "http://127.0.0.1:1")
        .env("NO_PROXY", "127.0.0.1,localhost")
        .kill_on_drop(true);
        let result = tokio::time::timeout(std::time::Duration::from_secs(25), cmd.output())
            .await
            .unwrap()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr).replace(CALLER, "fixture")
        );
        let rows = meter::recent(&dir.path().join("usage-events.jsonl"));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["transport"], "websocket");
        assert_eq!(rows[0]["totalTokens"], 14);
        assert_eq!(rows[0]["status"], 200);
    }
}
#[tokio::test]
async fn oversized_history_streams_under_a_small_memory_budget() {
    let audio = "a".repeat(1024 * 1024);
    let row = bytes::Bytes::from(format!(
        r#"{{"role":"user","content":[{{"type":"input_audio","audio_url":"data:audio/x;base64,{audio}"}}]}},{{"role":"assistant","content":"ok"}},"#
    ));
    let head = bytes::Bytes::from_static(br#"{"model":"gpt-6.3-astra","input":["#);
    let tail = bytes::Bytes::from_static(
        br#"{"role":"user","content":[{"type":"input_audio","audio_url":"latest"}]}]}"#,
    );
    let chunks = std::iter::once(head)
        .chain(std::iter::repeat_n(row, 257))
        .chain([tail])
        .map(Ok::<_, std::io::Error>);
    let (result, _, stats) = transport::Budget::new(4 * 1024 * 1024)
        .receive(Body::from_stream(futures_util::stream::iter(chunks)), true)
        .await
        .unwrap();
    let v: Value = serde_json::from_slice(&result).unwrap();
    assert_eq!(v["input"].as_array().unwrap().len(), 515);
    assert_eq!(stats.audio, 257);
    assert_eq!(v["input"][0]["content"][0], bridge::omitted_audio());
    assert_eq!(v["input"][514]["content"][0]["audio_url"], "latest");
    assert_eq!(stats.count, 0);
}

#[tokio::test]
async fn wire_history_over_256_mib_keeps_last_tool_image() {
    let item = bytes::Bytes::from(format!(
        r#"{{"type":"custom_tool_call"}},{{"type":"custom_tool_call_output","output":[{{"type":"input_image","image_url":"data:image/png;base64,{}"}}]}}"#,
        "A".repeat(1024 * 1024)
    ));
    let head = bytes::Bytes::from_static(br#"{"input":["#);
    let tail = bytes::Bytes::from_static(br#"]}"#);
    let chunks = std::iter::once(head)
        .chain(
            std::iter::repeat_n(item.clone(), 256)
                .flat_map(|img| [img, bytes::Bytes::from_static(b",")]),
        )
        .chain([item.clone(), tail])
        .map(Ok::<_, std::io::Error>);
    let (result, _, stats) = transport::Budget::new(4 * 1024 * 1024)
        .receive(Body::from_stream(futures_util::stream::iter(chunks)), true)
        .await
        .unwrap();
    assert_eq!(stats.count, 256);
    assert!(result[..result.len() - 2].ends_with(&item));
}

#[test]
fn interleaved_history_preserves_current_audio_and_user_images() {
    let audio = json!({"type":"input_audio","audio_url":"a".repeat(800)});
    let img = json!({"type":"input_image","image_url":format!("data:image/png;base64,{}","a".repeat(1100000))});
    let body = json!({"input":[{"type":"function_call_output","output":[audio,img,audio]},{"role":"assistant"},{"type":"custom_tool_call_output","output":[audio,img]},{"role":"user","content":[img,audio]}]});
    let mut expected = body.clone();
    expected["input"][0]["output"][1] = json!({"type":"input_text","text":"[Earlier tool image omitted after use. Reopen the source to inspect it again.]"});
    bridge::trim_history(&mut expected, false);
    let mut upload = image_replay::Upload::default();
    let mut buf = bytes::BytesMut::new();
    for chunk in body.to_string().as_bytes().chunks(8191) {
        buf.extend_from_slice(chunk);
        upload.scan(&mut buf).unwrap();
    }
    assert_eq!(upload.stats.audio, 2);
    assert_eq!(upload.stats.count, 1);
    let actual: Value = serde_json::from_slice(&buf).unwrap();
    assert!(actual == expected);
}

#[tokio::test]
async fn luna_uses_selected_login_and_preserves_provider_event() {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    let (dir, _) = fixture();
    let d = dir.path();
    settings::atomic(
        d,
        "merged-models.json",
        &json!({"models":[{"slug":"gpt-6-luna"}]}),
    )
    .unwrap();
    settings::atomic(
        d,
        "discovery-mode.json",
        &json!({"version":1,"discovery":"enabled"}),
    )
    .unwrap();
    let mut state = json!({"version":1,"policy":{"enabled":true,"mode":"switch","selectedAccountId":"acct_aaaaaaaa"},"accounts":{}});
    for id in ["acct_aaaaaaaa", "acct_bbbbbbbb"] {
        state["accounts"][id] = json!({"state":"active"});
        let home = d.join("chatgpt-accounts").join(id);
        fs::create_dir_all(&home).unwrap();
        let jwt = format!(
            "test.{}.sig",
            URL_SAFE_NO_PAD
                .encode(json!({"exp":chrono::Utc::now().timestamp()+3600,"sub":id}).to_string())
        );
        settings::atomic(
            &home,
            "auth.json",
            &json!({"tokens":{"access_token":jwt,"account_id":id}}),
        )
        .unwrap();
    }
    settings::atomic(d, "chatgpt-account-pool.json", &state).unwrap();
    const EVENT: &str = "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"context_length_exceeded\",\"message\":\"private detail\"}}}\n\n";
    let mut app = server::App::new(catalog::Catalog::load(d.into()).unwrap()).unwrap();
    app.mock = Some(
        serve(Router::new().fallback(|req: Request| async move {
            assert_eq!(req.headers()["chatgpt-account-id"], "acct_aaaaaaaa");
            assert_ne!(req.headers()["authorization"], "Bearer incoming");
            let v: Value =
                serde_json::from_slice(&to_bytes(req.into_body(), 1024).await.unwrap()).unwrap();
            assert_eq!(
                v,
                json!({"model":"gpt-6-luna","input":"original","stream":true})
            );
            ([("content-type", "text/event-stream")], EVENT)
        }))
        .await,
    );
    let app = Arc::new(app);
    let base = serve(app.clone().router()).await;
    let client = local::client().unwrap();
    let post = || {
        client
            .post(format!("{base}/_codex-router/{CALLER}/v1/responses"))
            .bearer_auth("incoming")
            .header("chatgpt-account-id", "acct_bbbbbbbb")
            .json(&json!({"model":"gpt-6-luna","input":"original","stream":true}))
            .send()
    };
    let reply = post().await.unwrap();
    assert_eq!(reply.status(), 200);
    assert_eq!(reply.text().await.unwrap(), EVENT);
    let rows = meter::recent(&d.join("usage-events.jsonl"));
    assert_eq!(rows[0]["status"], 200);
    assert_eq!(rows[0]["streamError"], "context_limit");
    assert!(!rows[0].to_string().contains("private detail"));
    assert_eq!(app.health()["activity"]["state"], "idle");
    settings::atomic(
        d,
        "chatgpt-profile-switch.json",
        &json!({"pending":true,"desired":"acct_bbbbbbbb"}),
    )
    .unwrap();
    assert_eq!(post().await.unwrap().status(), 503);
    fs::remove_file(d.join("chatgpt-profile-switch.json")).unwrap();
    state["policy"]["selectedAccountId"] = Value::Null;
    settings::atomic(d, "chatgpt-account-pool.json", &state).unwrap();
    assert_eq!(post().await.unwrap().status(), 503);
    fs::write(d.join("chatgpt-account-pool.json"), "{").unwrap();
    assert_eq!(post().await.unwrap().status(), 503);
}
#[test]
fn expired_zero_does_not_block_a_selected_profile() {
    let p = pool::Pool::default();
    let mut state = json!({"policy":{"enabled":true,"mode":"switch","selectedAccountId":"acct_aaaaaaaa"},"accounts":{"acct_aaaaaaaa":{"state":"active","quota":{"windows":[{"name":"5h","remaining":0,"limit":100,"resetAt":"2020-01-01T00:00:00Z"}]}}}});
    assert!(
        quota::stored(&state["accounts"]["acct_aaaaaaaa"]["quota"])
            .best()
            .is_none()
    );
    let eligible = |state: &Value| {
        p.select(state, None, &Default::default(), |_| Some(()))
            .is_some()
    };
    assert!(eligible(&state));
    let future = chrono::Utc::now().timestamp() + 3600;
    state["accounts"]["acct_aaaaaaaa"]["quota"]["windows"][0]["resetAt"] = json!(future);
    assert!(!eligible(&state));
    state["accounts"]["acct_aaaaaaaa"]["quota"]["nextRefreshAt"] = json!(future - 4000);
    assert!(eligible(&state));
    state["accounts"]["acct_aaaaaaaa"]["quota"] = json!({"windows":[{"remaining":0,"limit":100,"resetAt":future-4000},{"remaining":0,"limit":100,"resetAt":future}]});
    assert!(!eligible(&state));
}
#[test]
fn unreadable_discovery_never_uses_client_instead_of_selected_profile() {
    let (d, c) = fixture();
    settings::atomic(d.path(),"chatgpt-account-pool.json",&json!({"version":1,"policy":{"enabled":true,"mode":"switch","selectedAccountId":"acct_aaaaaaaa"},"accounts":{"acct_aaaaaaaa":{"state":"active"}}})).unwrap();
    let mut h = axum::http::HeaderMap::new();
    h.insert("authorization", "Bearer client".parse().unwrap());
    let p = pool::Pool::default();
    settings::atomic(
        d.path(),
        "discovery-mode.json",
        &json!({"version":1,"discovery":"enabled"}),
    )
    .unwrap();
    assert_eq!(auth::native(&c, &h, &p).unwrap_err(), 503);
    fs::write(d.path().join("discovery-mode.json"), "{broken").unwrap();
    assert_eq!(auth::native(&c, &h, &p).unwrap_err(), 503);
    fs::remove_file(d.path().join("discovery-mode.json")).unwrap();
    assert_eq!(auth::native(&c, &h, &p).unwrap_err(), 503);
    settings::atomic(
        d.path(),
        "discovery-mode.json",
        &json!({"version":1,"discovery":"disabled"}),
    )
    .unwrap();
    let (out, _, selected) = auth::native(&c, &h, &p).unwrap();
    assert!(selected.is_none());
    assert_eq!(out["authorization"], "Bearer client");
}
#[tokio::test]
async fn native_sse_forwards_large_events_intact() {
    let (d, c) = fixture();
    let mut app = server::App::new(c).unwrap();
    let expected = format!(
        "data: {{\"type\":\"response.output_item.done\",\"item\":{{\"type\":\"image_generation_call\",\"result\":\"{}\"}}}}\n\ndata: {{\"type\":\"response.completed\"}}\n\n",
        "a".repeat(16 * 1024 * 1024)
    );
    let payload = bytes::Bytes::copy_from_slice(expected.as_bytes());
    app.mock = Some(
        serve(Router::new().fallback(move || {
            let body = payload.clone();
            async move { ([("content-type", "text/event-stream")], body) }
        }))
        .await,
    );
    let url = serve(Arc::new(app).router()).await;
    let res = local::client()
        .unwrap()
        .post(format!("{url}/_codex-router/{CALLER}/v1/responses"))
        .bearer_auth("test")
        .json(&json!({"model":"gpt-6.3-astra","input":"test","stream":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    let raw = res.bytes().await.unwrap();
    assert!(raw.as_ref() == expected.as_bytes());
    assert_eq!(
        meter::recent(&d.path().join("usage-events.jsonl"))[0]["status"],
        200
    );
}
#[tokio::test]
async fn native_gateway_timeout_does_not_replay_a_delivered_request() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let (_d, c) = fixture();
    let mut app = server::App::new(c).unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    let n = count.clone();
    app.mock = Some(
        serve(Router::new().fallback(move |req: Request| {
            let n = n.clone();
            async move {
                let data = to_bytes(req.into_body(), 1024).await.unwrap();
                assert!(data.len() > 10);
                if n.fetch_add(1, Ordering::SeqCst) == 0 {
                    axum::http::StatusCode::GATEWAY_TIMEOUT
                } else {
                    axum::http::StatusCode::OK
                }
            }
        }))
        .await,
    );
    let url = serve(Arc::new(app).router()).await;
    let res = local::client()
        .unwrap()
        .post(format!("{url}/_codex-router/{CALLER}/v1/responses"))
        .bearer_auth("test")
        .json(&json!({"model":"gpt-6.3-astra","input":"test"}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 504);
    assert_eq!(count.load(Ordering::SeqCst), 1);
}
#[test]
fn native_observer_preserves_terminal_metadata_after_large_output() {
    let mut observer = stream::Lines::observer();
    let raw = format!(
        "data: {}\r\n\r\n",
        json!({"response":{"output":[{"text":"escaped ] \" [","nested":[1,2]}],"result":"x".repeat(17000000),"usage":{"output_tokens":5}},"type":"response.completed"})
    );
    let mut frames = vec![];
    for chunk in raw.as_bytes().chunks(7777) {
        frames.extend(observer.feed(chunk).unwrap());
    }
    assert!(observer.at_boundary());
    assert_eq!(frames.len(), 1);
    assert!(frames[0].len() < 512);
    let value: Value = serde_json::from_slice(&frames[0]).unwrap();
    assert_eq!(value["type"], "response.completed");
    assert_eq!(value["response"]["usage"]["output_tokens"], 5);
}

#[tokio::test]
async fn native_disconnect_after_upload_is_not_replayed() {
    use tokio::io::AsyncReadExt;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let peer = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut bytes = Vec::new();
        while !bytes.ends_with(b"\r\n\r\ntest-body") {
            assert!(socket.read_buf(&mut bytes).await.unwrap() > 0);
        }
        drop(socket);
        tokio::time::timeout(std::time::Duration::from_millis(450), listener.accept())
            .await
            .is_err()
    });
    let mut retries = 0;
    let req = local::client()
        .unwrap()
        .post(format!("http://{addr}/responses"));
    assert!(
        transport::send(req, vec!["test-body".into()], false, &mut retries)
            .await
            .is_err()
    );
    assert_eq!(retries, 0);
    assert!(peer.await.unwrap());
}
