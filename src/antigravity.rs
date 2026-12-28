use crate::{
    bridge::text,
    stream::{Bridge, Lines},
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value as V, json};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

fn schema(v: &mut V) {
    match v {
        V::Object(obj) => {
            for key in [
                "$schema",
                "$id",
                "additionalProperties",
                "strict",
                "examples",
                "default",
                "patternProperties",
                "unevaluatedProperties",
            ] {
                obj.remove(key);
            }
            if let Some(V::String(kind)) = obj.get_mut("type") {
                *kind = kind.to_uppercase()
            }
            if let Some(V::Array(values)) = obj.get_mut("enum") {
                values.retain(V::is_string)
            }
            for (key, value) in obj {
                if key == "properties" {
                    if let Some(map) = value.as_object_mut() {
                        for v in map.values_mut() {
                            schema(v)
                        }
                    }
                } else {
                    schema(value)
                }
            }
        }
        V::Array(values) => {
            for v in values {
                schema(v)
            }
        }
        _ => {}
    }
}
pub fn envelope(chat: V, project: &str) -> Result<V> {
    let mut names = HashMap::new();
    let mut contents = vec![];
    let mut system = vec![];
    for m in chat["messages"]
        .as_array()
        .context("missing conversation")?
    {
        let role = text(&m["role"]);
        if role == "system" {
            system.push(text(&m["content"]));
            continue;
        }
        let mut parts = vec![];
        if role == "tool" {
            let id = text(&m["tool_call_id"]);
            let name = names.get(id).context("unpaired tool result")?;
            parts.push(json!({"functionResponse":{"name":name,"id":id,"response":{"output":m["content"]}}}));
        } else {
            if let Some(s) = m["content"].as_str().filter(|s| !s.is_empty()) {
                parts.push(json!({"text":s}))
            }
            for p in m["content"].as_array().into_iter().flatten() {
                if let Some(t) = p["text"].as_str() {
                    parts.push(json!({"text":t}))
                } else if let Some((mime, data)) = text(&p["image_url"]["url"])
                    .strip_prefix("data:")
                    .and_then(|s| s.split_once(";base64,"))
                {
                    parts.push(json!({"inlineData":{"mimeType":mime,"data":data}}))
                } else {
                    anyhow::bail!("unsupported input")
                }
            }
            for t in m["tool_calls"].as_array().into_iter().flatten() {
                let f = &t["function"];
                let id = text(&t["id"]);
                let name = text(&f["name"]);
                names.insert(id, name);
                let args: V = serde_json::from_str(text(&f["arguments"]))?;
                parts.push(json!({"functionCall":{"id":id,"name":name,"args":args}}))
            }
        }
        if !parts.is_empty() {
            contents.push(json!({"role":if role=="assistant"{"model"}else{"user"},"parts":parts}))
        }
    }
    ensure!(!contents.is_empty(), "empty conversation");
    let mut request = json!({"contents":contents,"generationConfig":{"maxOutputTokens":chat["max_tokens"].as_u64().unwrap_or(8192)}});
    if !system.is_empty() {
        request["systemInstruction"] = json!({"role":"user","parts":[{"text":system.join("\n\n")}]})
    }
    let mut declarations = vec![];
    for t in chat["tools"].as_array().into_iter().flatten() {
        let f = &t["function"];
        let mut params = f["parameters"].clone();
        schema(&mut params);
        declarations
            .push(json!({"name":f["name"],"description":f["description"],"parameters":params}));
    }
    if !declarations.is_empty() {
        request["tools"] = json!([{"functionDeclarations":declarations}]);
        request["toolConfig"] = json!({"functionCallingConfig":{"mode":match text(&chat["tool_choice"]){"required"=>"ANY","none"=>"NONE",_=>"VALIDATED"}}});
    }
    Ok(
        json!({"project":project,"request":request,"requestType":"agent","userAgent":"antigravity","model":chat["model"],"requestId":format!("agent-{}",Uuid::new_v4())}),
    )
}
#[derive(Default)]
pub struct Decoder {
    lines: Lines,
    calls: HashSet<String>,
    pub finished: bool,
}
impl Decoder {
    pub fn feed(&mut self, chunk: &[u8], bridge: &mut Bridge) -> Result<Vec<u8>> {
        let mut out = vec![];
        for frame in self.lines.feed(chunk)? {
            if frame == b"[DONE]" {
                continue;
            }
            let root: V = serde_json::from_slice(&frame)?;
            let v = root.get("response").unwrap_or(&root);
            ensure!(v["error"].is_null(), "provider error");
            let candidate = &v["candidates"][0];
            for p in candidate["content"]["parts"]
                .as_array()
                .into_iter()
                .flatten()
            {
                if p["thought"] == true {
                    continue;
                }
                let delta = if let Some(t) = p["text"].as_str() {
                    json!({"content":t})
                } else if let Some(call) = p.get("functionCall") {
                    let id = call["id"]
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("call_{}", Uuid::new_v4().simple()));
                    if !self.calls.insert(id.clone()) {
                        continue;
                    }
                    let args = call.get("args").cloned().unwrap_or(json!({})).to_string();
                    json!({"tool_calls":[{"id":id,"index":self.calls.len()-1,"function":{"name":call["name"],"arguments":args}}]})
                } else {
                    continue;
                };
                out.extend(
                    bridge.accept(&serde_json::to_vec(&json!({"choices":[{"delta":delta}]}))?)?,
                );
            }
            if let Some(reason) = candidate["finishReason"].as_str() {
                ensure!(
                    matches!(reason, "STOP" | "MAX_TOKENS"),
                    "provider ended early"
                );
                self.finished = true;
                if reason == "MAX_TOKENS" {
                    bridge.accept(br#"{"choices":[{"finish_reason":"length"}]}"#)?;
                }
            }
            if let Some(u) = v.get("usageMetadata") {
                bridge.usage.update(&json!({"usage":{"input_tokens":u["promptTokenCount"],"output_tokens":u["candidatesTokenCount"].as_u64().unwrap_or(0).saturating_add(u["thoughtsTokenCount"].as_u64().unwrap_or(0)),"input_tokens_details":{"cached_tokens":u["cachedContentTokenCount"]}}}));
            }
        }
        Ok(out)
    }
}
