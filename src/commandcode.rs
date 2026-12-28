use crate::{
    bridge::text,
    catalog::{Route, read},
    meter::Turn,
    stream::Bridge,
};
use anyhow::{Context, Result, ensure};
use axum::{
    Json,
    body::Body,
    response::{IntoResponse, Response},
};
use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::{Value as V, json};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, io, path::Path};

// Only use the plan selected for this credential. Never infer an entitlement
// from a generic 403, a transport error or an unrelated provider.
pub fn selected(dir: &Path, route: &Route) -> bool {
    if !matches!(
        route.provider.as_str(),
        "commandcode" | "commandcode-messages"
    ) {
        return false;
    }
    let Some(key) = &route.key else { return false };
    let Ok(doc) = read(&dir.join("commandcode-plan.json")) else {
        return false;
    };
    let p = &doc["commandcode"];
    let digest = format!("{:x}", Sha256::digest(key.as_bytes()));
    p["providerApi"] == false
        && p["credential"] == digest[..16]
        && chrono::DateTime::parse_from_rfc3339(text(&p["observedAt"]))
            .is_ok_and(|at| (0..21600).contains(&(chrono::Utc::now().timestamp() - at.timestamp())))
}
pub fn envelope(chat: V) -> Result<V> {
    let mut messages = vec![];
    let mut names = HashMap::new();
    let mut system = vec![];
    for m in chat["messages"].as_array().context("missing messages")? {
        let role = text(&m["role"]);
        let mut parts = vec![];
        match role {
            "system" => {
                system.push(text(&m["content"]));
                continue;
            }
            "tool" => {
                let id = text(&m["tool_call_id"]);
                let name = names.get(id).copied().unwrap_or("tool");
                let out = m["content"]
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| m["content"].to_string());
                parts.push(json!({"type":"tool-result","toolCallId":id,"toolName":name,"output":{"type":"text","value":out}}))
            }
            _ => {
                if let Some(t) = m["content"].as_str() {
                    parts.push(json!({"type":"text","text":t}))
                }
                for p in m["content"].as_array().into_iter().flatten() {
                    if p["type"] == "image_url" {
                        let url = text(&p["image_url"]["url"]);
                        let mut part = json!({"type":"image","image":url});
                        if let Some((mime, _)) =
                            url.strip_prefix("data:").and_then(|u| u.split_once(';'))
                        {
                            part["mediaType"] = json!(mime)
                        }
                        parts.push(part);
                    } else {
                        parts.push(p.clone())
                    }
                }
                for call in m["tool_calls"].as_array().into_iter().flatten() {
                    let f = &call["function"];
                    let id = text(&call["id"]);
                    let name = text(&f["name"]);
                    names.insert(id, name);
                    let args: V = serde_json::from_str(text(&f["arguments"]))?;
                    parts.push(
                        json!({"type":"tool-call","toolCallId":id,"toolName":name,"input":args}),
                    );
                }
            }
        }
        if !parts.is_empty() {
            messages.push(json!({"role":role,"content":parts}))
        }
    }
    let tools = chat["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|t| {
            let f = &t["function"];
            json!({"name":f["name"],"description":f["description"],"input_schema":f["parameters"]})
        })
        .collect::<Vec<_>>();
    let mut params = json!({"model":chat["model"],"messages":messages,"tools":tools,"system":if system.is_empty(){"You are a helpful assistant.".into()}else{system.join("\n\n")},"max_tokens":chat["max_tokens"].as_u64().unwrap_or(64000),"stream":true});
    if let Some(temp) = chat.get("temperature") {
        params["temperature"] = temp.clone()
    }
    Ok(
        json!({"params":params,"memory":"","taste":null,"skills":null,"permissionMode":"standard","config":{"date":chrono::Utc::now().format("%Y-%m-%d").to_string(),"workingDir":"","structure":[],"environment":"production","isGitRepo":false,"currentBranch":"","mainBranch":"","gitStatus":"","recentCommits":[]}}),
    )
}
#[derive(Default)]
pub struct Decoder {
    buffer: Vec<u8>,
    tools: HashMap<String, usize>,
    finished: bool,
}
impl Decoder {
    pub fn feed(&mut self, chunk: &[u8], bridge: &mut Bridge) -> Result<Vec<u8>> {
        let mut out = vec![];
        for part in chunk.split_inclusive(|c| *c == b'\n') {
            ensure!(
                self.buffer.len() + part.len() <= 16 * 1024 * 1024,
                "oversize event"
            );
            self.buffer.extend_from_slice(part);
            if !self.buffer.ends_with(b"\n") {
                continue;
            }
            if self.buffer.iter().all(u8::is_ascii_whitespace) {
                self.buffer.clear();
                continue;
            }
            let e: V = serde_json::from_slice(&self.buffer)?;
            self.buffer.clear();
            let ty = text(&e["type"]);
            let id = if ty == "tool-call" {
                text(&e["toolCallId"])
            } else {
                text(&e["id"])
            };
            let value = match ty {
                "text-delta" => json!({"choices":[{"delta":{"content":e["text"]}}]}),
                "tool-input-start" | "tool-call" => {
                    if self.tools.contains_key(id) {
                        continue;
                    }
                    let index = self.tools.len();
                    self.tools.insert(id.to_string(), index);
                    let args = if ty == "tool-call" {
                        e["input"]
                            .as_str()
                            .map(str::to_owned)
                            .unwrap_or_else(|| e["input"].to_string())
                    } else {
                        String::new()
                    };
                    json!({"choices":[{"delta":{"tool_calls":[{"index":index,"id":id,"function":{"name":e["toolName"],"arguments":args}}]}}]})
                }
                "tool-input-delta" => {
                    let index = self.tools.get(id).context("unknown tool")?;
                    json!({"choices":[{"delta":{"tool_calls":[{"index":index,"function":{"arguments":e["delta"]}}]}}]})
                }
                "start-step" => {
                    self.finished = false;
                    continue;
                }
                "finish" | "finish-step" => {
                    ensure!(e["finishReason"] != "error", "upstream failed");
                    self.finished = true;
                    let u = e.get("totalUsage").unwrap_or(&e["usage"]);
                    json!({"choices":[{"finish_reason":e["finishReason"]}],"usage":{"input_tokens":u["inputTokens"],"output_tokens":u["outputTokens"],"input_tokens_details":{"cached_tokens":u["cachedInputTokens"]}}})
                }
                "error" => anyhow::bail!("upstream failure"),
                _ => continue,
            };
            out.extend(bridge.accept(&serde_json::to_vec(&value)?)?);
        }
        Ok(out)
    }
}
pub enum Events {
    Plan(Decoder),
    Devin(crate::devin::Decoder),
    Google(crate::antigravity::Decoder),
}
impl Events {
    fn feed(&mut self, chunk: &[u8], bridge: &mut Bridge) -> Result<Vec<u8>> {
        match self {
            Self::Devin(d) => d.feed(chunk, bridge),
            Self::Plan(d) => d.feed(chunk, bridge),
            Self::Google(d) => d.feed(chunk, bridge),
        }
    }
    fn finished(&self) -> bool {
        match self {
            Self::Devin(d) => d.finished,
            Self::Plan(d) => d.finished,
            Self::Google(d) => d.finished,
        }
    }
}
pub async fn relay(
    mut decoder: Events,
    res: reqwest::Response,
    mut bridge: Bridge,
    mut turn: Turn,
    stream: bool,
) -> Response {
    let mut src = res.bytes_stream();

    let flow = async_stream::stream! {
       if stream{yield Ok::<Bytes,io::Error>(bridge.start().into())}
       while let Some(chunk)=src.next().await{
           let Ok(chunk)=chunk else{turn.set_status(502);yield Err(io::Error::other("interrupted plan stream"));return};
           let Ok(bytes)=decoder.feed(&chunk,&mut bridge)else{turn.set_status(502);yield Err(io::Error::other("invalid plan event"));return};
           if !bytes.is_empty(){
               turn.first();
               if stream{yield Ok(bytes.into())}
           }
       }
       let Ok(last)=decoder.feed(if matches!(decoder,Events::Devin(_)){b""}else{b"\n"},&mut bridge)else{turn.set_status(502);yield Err(io::Error::other("invalid final event"));return};
       if !decoder.finished(){turn.set_status(502);yield Err(io::Error::other("incomplete plan stream"));return}
       if stream&&!last.is_empty(){yield Ok(last.into())}
       let Ok((result,end))=bridge.finish()else{turn.set_status(502);yield Err(io::Error::other("invalid plan completion"));return};
       turn.set_usage(&bridge.usage);
       turn.set_status(200);
       if stream{yield Ok(end.into())}else{yield Ok(Bytes::from(result.to_string()))}
    };
    let body = Body::from_stream(flow);
    if stream {
        return Response::builder()
            .header("content-type", "text/event-stream")
            .body(body)
            .unwrap();
    }
    match axum::body::to_bytes(body, 64 * 1024 * 1024).await {
        Ok(data) => ([("content-type", "application/json")], data).into_response(),
        Err(_) => (
            axum::http::StatusCode::BAD_GATEWAY,
            Json(json!({"error":{"message":"Plan response interrupted"}})),
        )
            .into_response(),
    }
}
