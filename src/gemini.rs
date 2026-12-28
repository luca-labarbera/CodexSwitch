//! Gemini CLI adapter. No loopback HTTP hop and no forwarding of client keys.
use crate::{bridge::text, catalog::Catalog, stream::Lines};
use anyhow::{Context, Result, ensure};
use axum::{
    Json,
    body::{Body, to_bytes},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use futures_util::StreamExt;
use serde_json::{Value as V, json};
use std::collections::{HashMap, VecDeque};
pub const PREFIX: &str = "gemini/v1beta/models";
pub fn list(c: &Catalog) -> Response {
    Json(json!({"models":c.listed.iter().map(|m|{
 let id=text(&m["id"]);let limit=c.window(id);
 json!({"name":format!("models/{id}"),"displayName":c.name(id),"inputTokenLimit":limit,"outputTokenLimit":limit,"supportedGenerationMethods":["generateContent","streamGenerateContent","countTokens"]})
 }).collect::<Vec<_>>()})).into_response()
}
pub fn error(status: StatusCode, message: &str) -> Response {
    (status,Json(json!({"error":{"code":status.as_u16(),"message":message,"status":match status.as_u16(){400=>"INVALID_ARGUMENT",401=>"UNAUTHENTICATED",403=>"PERMISSION_DENIED",404=>"NOT_FOUND",429=>"RESOURCE_EXHAUSTED",501=>"UNIMPLEMENTED",_=>"UNAVAILABLE"}}}))).into_response()
}
pub fn count(body: &V) -> Response {
    let n = body["contents"]
        .as_array()
        .filter(|a| !a.is_empty())
        .map_or(0, |v| serde_json::to_vec(v).unwrap().len().div_ceil(4));
    Json(json!({"totalTokens":n})).into_response()
}
fn take_parts(items: &mut Vec<V>, parts: &mut Vec<V>, role: &str) {
    if !parts.is_empty() {
        items.push(json!({"role":role,"type":"message","content":std::mem::take(parts)}));
    }
}
pub fn payload(model: &str, body: &V, stream: bool) -> Result<V> {
    let mut ids = HashMap::<String, VecDeque<String>>::new();
    let mut input = vec![];
    let contents = match &body["contents"] {
        V::Array(a) => a.as_slice(),
        v if v.is_object() => std::slice::from_ref(v),
        _ => anyhow::bail!("missing contents"),
    };
    for entry in contents {
        let assistant = entry["role"] == "model";
        let role = if assistant { "assistant" } else { "user" };
        let mut parts = vec![];
        for p in entry["parts"].as_array().context("missing parts")? {
            if p["thought"] == true {
                continue;
            }
            if let Some(t) = p["text"].as_str() {
                parts.push(json!({"type":if assistant{"output_text"}else{"input_text"},"text":t}));
                continue;
            }
            if let Some(data) = p.get("inlineData") {
                let mime = text(&data["mimeType"]);
                ensure!(
                    mime.starts_with("image/") && !assistant,
                    "unsupported image"
                );
                parts.push(json!({"type":"input_image","image_url":format!("data:{mime};base64,{}",data["data"].as_str().context("missing data")?)}));
                continue;
            }
            take_parts(&mut input, &mut parts, role);
            if let Some(f) = p.get("functionCall").filter(|_| assistant) {
                let name = f["name"].as_str().context("missing name")?;
                let id = f["id"]
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("call_{}", input.len()));
                ids.entry(name.to_string())
                    .or_default()
                    .push_back(id.clone());
                let args = f.get("args").cloned().unwrap_or(json!({}));
                ensure!(args.is_object(), "invalid arguments");
                input.push(json!({"type":"function_call","name":name,"call_id":id,"arguments":args.to_string()}));
            } else if let Some(f) = p.get("functionResponse").filter(|_| !assistant) {
                let pending = ids.entry(text(&f["name"]).to_string()).or_default();
                let id = if let Some(id) = f["id"].as_str() {
                    if let Some(i) = pending.iter().position(|k| k == id) {
                        pending.remove(i);
                    }
                    id.to_string()
                } else {
                    pending.pop_front().context("orphan result")?
                };
                input.push(json!({"type":"function_call_output","call_id":id,"output":f["response"].to_string()}))
            } else {
                anyhow::bail!("unsupported part")
            }
        }
        take_parts(&mut input, &mut parts, role);
    }
    ensure!(!input.is_empty(), "empty input");
    let mut out = json!({"input":input,"model":model,"stream":stream});
    let system = &body["systemInstruction"];
    let instructions = system.as_str().map(str::to_string).unwrap_or_else(|| {
        system["parts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| p["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n")
    });
    if !instructions.is_empty() {
        out["instructions"] = json!(instructions)
    }
    let mut tools = vec![];
    for tool in body["tools"].as_array().into_iter().flatten() {
        for f in tool["functionDeclarations"]
            .as_array()
            .into_iter()
            .flatten()
        {
            let schema = f
                .get("parametersJsonSchema")
                .or_else(|| f.get("parameters"))
                .cloned()
                .unwrap_or(json!({"type":"object","properties":{}}));
            tools.push(json!({"type":"function","name":f["name"].as_str().context("invalid declaration")?,"description":text(&f["description"]),"parameters":schema}));
        }
    }
    if !tools.is_empty() {
        out["tools"] = V::Array(tools)
    }
    match text(&body["toolConfig"]["functionCallingConfig"]["mode"]) {
        "ANY" => out["tool_choice"] = json!("required"),
        "AUTO" => out["tool_choice"] = json!("auto"),
        "NONE" => out["tool_choice"] = json!("none"),
        _ => {}
    }
    let config = &body["generationConfig"];
    for (from, to) in [
        ("temperature", "temperature"),
        ("maxOutputTokens", "max_output_tokens"),
        ("topP", "top_p"),
    ] {
        if config[from].is_number() {
            out[to] = config[from].clone()
        }
    }
    if let Some(n) = config["thinkingConfig"]["thinkingBudget"].as_i64() {
        out["reasoning"] =
            json!({"effort":match n{0=>"minimal",1..=1024=>"low",8193.. =>"high",_=>"medium"}})
    }
    Ok(out)
}
fn call(i: &V) -> Result<V> {
    let args = serde_json::from_str::<V>(text(&i["arguments"]))?;
    ensure!(args.is_object(), "bad args");
    Ok(json!({"functionCall":{"id":i["call_id"],"name":i["name"],"args":args}}))
}
fn chunk(model: &str, parts: Vec<V>, finished: Option<&V>) -> V {
    let mut value = json!({"modelVersion":model,"candidates":[{"index":0,"content":{"role":"model","parts":parts}}]});
    if let Some(r) = finished {
        value["candidates"][0]["finishReason"] = json!(match text(&r["status"]) {
            "failed" => "OTHER",
            "incomplete" => "MAX_TOKENS",
            _ => "STOP",
        });
        if let Some(id) = r.get("id") {
            value["responseId"] = id.clone()
        }
        if let Some(u) = r.get("usage").filter(|x| x.is_object()) {
            let input = u["input_tokens"].as_u64().unwrap_or(0);
            let output = u["output_tokens"].as_u64().unwrap_or(0);
            value["usageMetadata"] = json!({"promptTokenCount":input,"candidatesTokenCount":output,"totalTokenCount":input.saturating_add(output),"cachedContentTokenCount":u["input_tokens_details"]["cached_tokens"].as_u64().unwrap_or(0)});
        }
    }
    value
}
fn complete(model: &str, r: &V) -> Result<V> {
    let mut parts = vec![];
    for i in r["output"].as_array().context("missing output")? {
        if i["type"] == "function_call" {
            parts.push(call(i)?)
        } else if i["type"] == "message" {
            for p in i["content"].as_array().into_iter().flatten() {
                if let Some(t) = p["text"].as_str() {
                    parts.push(json!({"text":t}))
                }
            }
        }
    }
    Ok(chunk(model, parts, Some(r)))
}
fn translate(model: &str, e: &V) -> Result<Option<(V, bool)>> {
    Ok(match text(&e["type"]) {
        "response.output_text.delta" => {
            Some((chunk(model, vec![json!({"text":e["delta"]})], None), false))
        }
        "response.reasoning_summary_text.delta" => Some((
            chunk(model, vec![json!({"text":e["delta"],"thought":true})], None),
            false,
        )),
        "response.output_item.done" if e["item"]["type"] == "function_call" => {
            Some((chunk(model, vec![call(&e["item"])?], None), false))
        }
        "response.completed" | "response.incomplete" | "response.failed" => {
            Some((chunk(model, vec![], Some(&e["response"])), true))
        }
        _ => None,
    })
}
pub async fn relay(model: String, res: Response) -> Response {
    if !res.status().is_success() {
        return error(res.status(), "Router request failed");
    }
    if !res
        .headers()
        .get("content-type")
        .is_some_and(|s| s.as_bytes().starts_with(b"text/event-stream"))
    {
        let result = to_bytes(res.into_body(), 64 * 1024 * 1024)
            .await
            .ok()
            .and_then(|b| serde_json::from_slice::<V>(&b).ok())
            .and_then(|v| complete(&model, &v).ok());
        return result.map_or_else(
            || error(StatusCode::BAD_GATEWAY, "Invalid upstream response"),
            |v| Json(v).into_response(),
        );
    }
    let stream = async_stream::try_stream! {
       let mut body=res.into_body().into_data_stream();
       let mut lines=Lines::default();
       while let Some(bytes)=body.next().await{
           let bytes=bytes.map_err(std::io::Error::other)?;
           let events=lines.feed(&bytes).map_err(std::io::Error::other)?;
           for data in events{
               if data==b"[DONE]"{continue}
               let e:V=serde_json::from_slice(&data).map_err(std::io::Error::other)?;
               if let Some((v,done))=translate(&model,&e).map_err(std::io::Error::other)?{
                   yield format!("data: {v}\n\n");
                   if done{return}
               }
           }
       }
       Err(std::io::Error::other("Incomplete Gemini response"))?;
    };
    fn typed(
        s: impl futures_util::Stream<Item = std::io::Result<String>> + Send + 'static,
    ) -> Body {
        Body::from_stream(s)
    }
    Response::builder()
        .header("content-type", "text/event-stream")
        .body(typed(stream))
        .unwrap()
}
