use crate::catalog::Wire;
use anyhow::{Result, ensure};
use serde_json::{Value as V, json};
use std::collections::BTreeMap;

pub fn text(x: &V) -> &str {
    x.as_str().unwrap_or_default()
}
pub fn shorten(value: &str) -> Option<(String, usize)> {
    if value.len() <= 32768 {
        return None;
    }
    let end = value.floor_char_boundary(1024);
    let start = value.ceil_char_boundary(value.len() - 1024);
    // Keep diagnostic lines from the middle of long logs without duplicates.
    let mut notes = String::new();
    for line in value[end..start].split_inclusive('\n').skip(1).take(100000) {
        let line = line.trim();
        if line.is_empty() || line.len() > 500 {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if [
            "error",
            "exception",
            "failed",
            "panic",
            "fatal",
            "exit code",
            "warning:",
        ]
        .iter()
        .any(|k| lower.contains(k))
            && !notes.lines().any(|seen| seen == line)
        {
            notes.push_str(line);
            notes.push('\n');
            if notes.len() >= 2048 {
                break;
            }
        }
    }
    if !notes.is_empty() {
        notes = format!("Selected diagnostic lines:\n{notes}…\n");
    }
    let receipt = format!(
        "[Older tool result compacted after use, {} bytes. Repeat the tool call for the full result.]\n{}\n…\n{notes}{}",
        value.len(),
        &value[..end],
        &value[start..]
    );
    let saved = value.len() - receipt.len();
    Some((receipt, saved))
}
pub fn omitted_audio() -> V {
    json!({"type":"input_text","text":"[Earlier audio omitted from replay. Reopen the source if another listen is needed.]"})
}
pub fn trim_history(body: &mut V, aging: bool) -> (usize, usize) {
    let (mut action, mut acted, mut outputs, mut saved, mut omitted) = (false, false, 0, 0, 0);
    if let Some(items) = body["input"].as_array_mut() {
        for item in items.iter_mut().rev() {
            let ty = text(&item["type"]);
            let output = matches!(ty, "function_call_output" | "custom_tool_call_output");
            let model =
                item["role"] == "assistant" || matches!(ty, "function_call" | "custom_tool_call");
            action |= model
                || matches!(
                    ty,
                    "web_search_call" | "image_generation_call" | "computer_call"
                );
            acted |= model || ty == "reasoning";
            if output {
                outputs += 1;
            }
            if action
                && (output || item["role"] == "user")
                && let Some(parts) = item[if output { "output" } else { "content" }].as_array_mut()
            {
                for part in parts {
                    if part["type"] == "input_audio" {
                        *part = omitted_audio();
                        omitted += 1;
                    }
                }
            }
            if aging && acted && output && outputs > 4 {
                let value = text(&item["output"]);
                if let Some((receipt, bytes)) = shorten(value) {
                    saved += bytes;
                    item["output"] = V::String(receipt);
                }
            }
        }
    }
    (saved, omitted)
}

#[derive(Default)]
pub struct Tools(BTreeMap<String, (String, String, bool)>);
impl Tools {
    fn add(&mut self, tool: &V, ns: &str, anth: bool, out: &mut Vec<V>) -> Result<()> {
        let name = text(&tool["name"]);
        let kind = text(&tool["type"]);
        if kind == "namespace" {
            for child in tool["tools"].as_array().into_iter().flatten() {
                self.add(child, name, anth, out)?;
            }
            return Ok(());
        }
        if !matches!(kind, "function" | "custom") {
            return Ok(());
        }
        let mut flat = if ns.is_empty() {
            name.to_owned()
        } else {
            format!("{ns}__{name}")
        };
        flat = flat.replace(
            |c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-',
            "_",
        );
        if flat.len() > 64 || self.0.contains_key(&flat) {
            flat = format!("tool_{}_{}", self.0.len(), &flat[..flat.len().min(45)]);
        }
        ensure!(
            !flat.is_empty() && !self.0.contains_key(&flat),
            "invalid tool name"
        );
        let custom = kind == "custom";
        self.0
            .insert(flat.clone(), (ns.into(), name.into(), custom));
        let schema = if custom {
            json!({"type":"object","properties":{"input":{"type":"string"}},"required":["input"],"additionalProperties":false})
        } else if tool["parameters"].is_object() {
            tool["parameters"].clone()
        } else {
            json!({"type":"object","properties":{}})
        };
        let desc = text(&tool["description"]);
        out.push(if anth{json!({"name":flat,"description":desc,"input_schema":schema})}else{json!({"type":"function","function":{"name":flat,"description":desc,"parameters":schema}})});
        Ok(())
    }
    pub fn restore(&self, name: &str, id: &str, args: &str, status: &str) -> V {
        let mut v = json!({"type":"function_call","id":format!("fc_{id}"),"call_id":id,"name":name,"arguments":args,"status":status});
        if let Some((ns, orig, custom)) = self.0.get(name) {
            v["name"] = json!(orig);
            if !ns.is_empty() {
                v["namespace"] = json!(ns)
            }
            if *custom {
                v["type"] = json!("custom_tool_call");
                v.as_object_mut().unwrap().remove("arguments");
                v["input"] = serde_json::from_str::<V>(args)
                    .ok()
                    .and_then(|v| v.get("input").cloned())
                    .unwrap_or(json!(args));
            }
        }
        v
    }
    fn flat(&self, item: &V) -> String {
        self.0
            .iter()
            .find(|(_, (ns, n, _))| ns == text(&item["namespace"]) && n == text(&item["name"]))
            .map(|(k, _)| k.clone())
            .unwrap_or_else(|| text(&item["name"]).to_string())
    }
}
fn content(x: &V, anth: bool) -> Result<V> {
    if x.is_string() {
        return Ok(x.clone());
    }
    let mut parts = vec![];
    for p in x.as_array().into_iter().flatten() {
        match text(&p["type"]) {
            "input_text" | "output_text" | "text" => {
                parts.push(json!({"type":"text","text":p["text"]}))
            }
            "input_image" => {
                let url = text(&p["image_url"]);
                if !anth {
                    parts.push(json!({"type":"image_url","image_url":{"url":url}}))
                } else if let Some((mime, data)) = url
                    .strip_prefix("data:")
                    .and_then(|v| v.split_once(";base64,"))
                {
                    parts.push(json!({"type":"image","source":{"type":"base64","media_type":mime,"data":data}}))
                } else {
                    parts.push(json!({"type":"image","source":{"type":"url","url":url}}))
                }
            }
            _ => anyhow::bail!("unsupported input part"),
        }
    }
    Ok(V::Array(parts))
}
pub fn convert(body: &V, wire: Wire) -> Result<(V, Tools)> {
    let anth = wire == Wire::Messages;
    let mut tools = Tools::default();
    let mut defs = vec![];
    for t in body["tools"].as_array().into_iter().flatten() {
        tools.add(t, "", anth, &mut defs)?
    }
    let mut system = text(&body["instructions"]).to_owned();
    let mut msgs = Vec::<V>::new();
    if let Some(t) = body["input"].as_str() {
        msgs.push(json!({"role":"user","content":t}))
    }
    for i in body["input"].as_array().into_iter().flatten() {
        let id = &i["call_id"];
        match text(&i["type"]) {
            "reasoning" => continue,
            "function_call" | "custom_tool_call" => {
                let name = tools.flat(i);
                let args = if i["type"] == "custom_tool_call" {
                    json!({"input":i["input"]}).to_string()
                } else {
                    text(&i["arguments"]).to_owned()
                };
                if anth {
                    let data: V = serde_json::from_str(&args)?;
                    msgs.push(json!({"role":"assistant","content":[{"type":"tool_use","id":id,"name":name,"input":data}]}))
                } else {
                    let call = json!({"id":id,"type":"function","function":{"name":name,"arguments":args}});
                    if let Some(calls) = msgs
                        .last_mut()
                        .and_then(|m| m.get_mut("tool_calls"))
                        .and_then(V::as_array_mut)
                    {
                        calls.push(call)
                    } else {
                        msgs.push(json!({"role":"assistant","content":null,"tool_calls":[call]}))
                    }
                }
            }
            "function_call_output" | "custom_tool_call_output" => {
                let out = content(&i["output"], anth)?;
                msgs.push(if anth{json!({"role":"user","content":[{"type":"tool_result","tool_use_id":id,"content":out}]})}else{json!({"role":"tool","tool_call_id":id,"content":out})})
            }
            "message" | "" => {
                let role = text(&i["role"]);
                let c = content(&i["content"], anth)?;
                if matches!(role, "system" | "developer") {
                    system.push('\n');
                    if let Some(s) = c.as_str() {
                        system.push_str(s)
                    } else {
                        for p in c.as_array().into_iter().flatten() {
                            system.push_str(text(&p["text"]))
                        }
                    }
                } else {
                    ensure!(matches!(role, "user" | "assistant"), "bad role");
                    msgs.push(json!({"role":role,"content":c}))
                }
            }
            _ => anyhow::bail!("unsupported input item"),
        }
    }
    if !anth && !system.is_empty() {
        msgs.insert(0, json!({"role":"system","content":system}))
    }
    let stream = body["stream"] == true;
    let mut v = json!({"model":body["model"],"messages":msgs,"stream":stream});
    if !defs.is_empty() {
        v["tools"] = V::Array(defs);
    }
    if anth {
        v["max_tokens"] = json!(body["max_output_tokens"].as_u64().unwrap_or(8192));
        if !system.is_empty() {
            v["system"] = json!(system)
        }
    } else {
        if stream {
            v["stream_options"] = json!({"include_usage":true})
        }
        if let Some(n) = body["max_output_tokens"].as_u64() {
            v["max_tokens"] = json!(n)
        }
        if let Some(e) = body["reasoning"]["effort"].as_str() {
            v["reasoning_effort"] = json!(e)
        }
        if let Some(choice) = body["tool_choice"].as_str() {
            v["tool_choice"] = json!(choice)
        }
    }
    for key in ["temperature", "top_p"] {
        if let Some(x) = body.get(key) {
            v[key] = x.clone()
        }
    }
    Ok((v, tools))
}
