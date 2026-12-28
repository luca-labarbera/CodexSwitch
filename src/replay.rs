//! Keep native JSON in its original allocation. Only parse a full item when it
//! can actually need rewriting, then stream borrowed slices around the edits.
use crate::bridge::text;
use anyhow::{Result, ensure};
use bytes::Bytes;
use serde::Deserialize;
use serde_json::{Value, value::RawValue};
#[derive(Deserialize)]
pub struct Envelope<'a> {
    #[serde(default)]
    pub model: String,
    #[serde(borrow)]
    pub input: Option<&'a RawValue>,
}
#[derive(Deserialize)]
struct Item {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    role: String,
}
#[derive(PartialEq)]
pub enum Mode {
    Http,
    Compact,
    WebSocket,
}
pub struct Edits {
    pub saved: usize,
    pub omitted: usize,
    spans: Vec<(usize, usize, Bytes)>,
}
impl Edits {
    pub fn plan(bytes: &Bytes, raw: Option<&RawValue>, aging: bool) -> Result<Self> {
        let mut edits = Self {
            saved: 0,
            omitted: 0,
            spans: vec![],
        };
        let Some(raw) = raw.filter(|r| r.get().starts_with('[')) else {
            return Ok(edits);
        };
        let items: Vec<&RawValue> = serde_json::from_str(raw.get())?;
        let (mut audio_action, mut tool_action, mut results) = (false, false, 0);
        for raw in items.into_iter().rev() {
            let src = raw.get();
            let item: Item = serde_json::from_str(src)?;
            let output = matches!(
                item.kind.as_str(),
                "function_call_output" | "custom_tool_call_output"
            );
            let action = item.role == "assistant"
                || matches!(item.kind.as_str(), "function_call" | "custom_tool_call");
            audio_action |= action
                || matches!(
                    item.kind.as_str(),
                    "web_search_call" | "image_generation_call" | "computer_call"
                );
            tool_action |= action || item.kind == "reasoning";
            if output {
                results += 1;
            }
            let may_age = aging && tool_action && output && results > 4 && src.len() > 32768;
            let may_strip =
                audio_action && (output || item.role == "user") && src.contains("input_audio");
            let checkpoint =
                item.kind == "compaction" && (src.contains("kcr2:") || src.contains("kcr1:"));
            let sanitize = matches!(item.kind.as_str(), "function_call" | "agent_message")
                || (item.kind == "function_call_output" && src.contains("__thought__"))
                || (item.kind == "reasoning" && src.contains("encrypted_content"));
            if !may_age && !may_strip && !checkpoint && !sanitize {
                continue;
            }
            let mut value: Value = serde_json::from_str(src)?;
            let mut changed = false;
            if sanitize {
                match item.kind.as_str() {
                    "function_call" | "function_call_output" => {
                        if let Some((id, _)) = text(&value["call_id"]).split_once("__thought__") {
                            value["call_id"] = Value::String(id.to_owned());
                            changed = true;
                        }
                        if item.kind == "function_call"
                            && let Some(old) = value["id"].as_str()
                        {
                            let id = old.split("__thought__").next().unwrap_or_default();
                            if !id.starts_with("fc_")
                                || !(4..=64).contains(&id.len())
                                || !id
                                    .bytes()
                                    .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
                            {
                                value.as_object_mut().unwrap().remove("id");
                                changed = true;
                            } else if id != old {
                                value["id"] = Value::String(id.into());
                                changed = true;
                            }
                        }
                    }
                    "reasoning" if value.get("encrypted_content").is_some() => {
                        let content = text(&value["encrypted_content"]);
                        if content.is_empty() || content.chars().any(char::is_whitespace) {
                            value.as_object_mut().unwrap().remove("encrypted_content");
                            changed = true;
                        }
                    }
                    "agent_message" => {
                        for part in value["content"].as_array_mut().into_iter().flatten() {
                            if part["type"] == "encrypted_content"
                                && let Some(plain) = part["encrypted_content"]
                                    .as_str()
                                    .filter(|s| !s.is_empty() && !s.starts_with("gAAAAA"))
                            {
                                *part = serde_json::json!({"type":"input_text","text":plain});
                                changed = true;
                            }
                        }
                    }
                    _ => {}
                }
            }
            if checkpoint {
                let mut body = serde_json::json!({"input":[value]});
                crate::checkpoint::expand(&mut body)?;
                value = body["input"][0].take();
                changed = true;
            }
            if may_age
                && let Some((receipt, saved)) = crate::bridge::shorten(text(&value["output"]))
            {
                edits.saved += saved;
                value["output"] = Value::String(receipt);
                changed = true;
            }
            if may_strip
                && let Some(parts) = value[if output { "output" } else { "content" }].as_array_mut()
            {
                for p in parts {
                    if p["type"] == "input_audio" {
                        *p = crate::bridge::omitted_audio();
                        edits.omitted += 1;
                        changed = true;
                    }
                }
            }
            if changed {
                let start = (src.as_ptr() as usize)
                    .checked_sub(bytes.as_ptr() as usize)
                    .ok_or_else(|| anyhow::anyhow!("invalid input offset"))?;
                ensure!(start + src.len() <= bytes.len(), "invalid range");
                edits.spans.push((
                    start,
                    start + src.len(),
                    Bytes::from(serde_json::to_vec(&value)?),
                ));
            }
        }
        Ok(edits)
    }
    pub fn pieces(self, bytes: Bytes) -> Vec<Bytes> {
        if self.spans.is_empty() {
            return vec![bytes];
        }
        let mut cursor = 0;
        let mut parts = Vec::with_capacity(2 * self.spans.len() + 1);
        for (start, end, new) in self.spans.into_iter().rev() {
            parts.push(bytes.slice(cursor..start));
            parts.push(new);
            cursor = end;
        }
        parts.push(bytes.slice(cursor..));
        parts
    }
}

impl Edits {
    /// Rebuild the envelope only if the endpoint requires compatibility edits.
    /// Large input, tool definitions and other raw fields retain shared storage.
    pub fn native(
        self,
        bytes: Bytes,
        model: &str,
        mode: Mode,
        substitute: bool,
    ) -> Result<Vec<Bytes>> {
        let mut fields: std::collections::BTreeMap<String, &RawValue> =
            serde_json::from_slice(&bytes)?;
        let mut extra = serde_json::Map::new();
        let mut changed = false;
        if mode == Mode::Http {
            changed |= fields.remove("previous_response_id").is_some();
        }
        if model == "gpt-5.6-sol-1m" {
            fields.remove("model");
            extra.insert("model".into(), Value::String("gpt-5.6-sol".into()));
        }
        if model == "gpt-5.6" || model.starts_with("gpt-5.6-") {
            changed |= fields.remove("prompt_cache_retention").is_some()
        }
        if substitute {
            for k in [
                "store",
                "temperature",
                "top_p",
                "presence_penalty",
                "frequency_penalty",
                "max_tokens",
                "max_output_tokens",
                "metadata",
                "seed",
                "user",
                "truncation",
            ] {
                fields.remove(k);
            }
            let inc = fields.remove("include");
            if mode != Mode::Compact {
                extra.insert("store".into(), Value::Bool(false));
                let mut include: Vec<String> = inc
                    .map(|v| serde_json::from_str(v.get()))
                    .transpose()?
                    .unwrap_or_default();
                if !include.iter().any(|k| k == "reasoning.encrypted_content") {
                    include.push("reasoning.encrypted_content".into())
                }
                extra.insert("include".into(), serde_json::to_value(include)?);
            }
            changed = true;
        }
        if !changed && extra.is_empty() {
            return Ok(self.pieces(bytes));
        }
        let mut head = serde_json::to_vec(&extra)?;
        head.pop();
        let mut sep = !extra.is_empty();
        let mut chunks = vec![];
        for (k, v) in fields {
            if sep {
                head.push(b',')
            }
            sep = true;
            serde_json::to_writer(&mut head, &k)?;
            head.push(b':');
            let start = (v.get().as_ptr() as usize)
                .checked_sub(bytes.as_ptr() as usize)
                .ok_or_else(|| anyhow::anyhow!("invalid field"))?;
            let end = start + v.get().len();
            ensure!(end <= bytes.len(), "invalid value");
            if v.get().len() < 4096 && (k != "input" || self.spans.is_empty()) {
                head.extend_from_slice(v.get().as_bytes());
                continue;
            }
            chunks.push(Bytes::from(std::mem::take(&mut head)));
            let mut cursor = start;
            if k == "input" {
                for (a, b, part) in self.spans.iter().rev() {
                    ensure!(*a >= cursor && *b <= end, "invalid input");
                    chunks.push(bytes.slice(cursor..*a));
                    chunks.push(part.clone());
                    cursor = *b;
                }
            }
            chunks.push(bytes.slice(cursor..end));
        }
        head.push(b'}');
        chunks.push(Bytes::from(head));
        Ok(chunks)
    }
}
