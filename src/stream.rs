use crate::bridge::{Tools, text};
use anyhow::{Result, ensure};
use serde_json::{Value as V, json};
use std::collections::BTreeMap;

#[derive(Default)]
pub struct Lines {
    observe: bool,
    oversized: bool,
    arrays: usize,
    quoted: Option<usize>,
    escaped: bool,
    in_event: bool,
    began: bool,
    buf: Vec<u8>,
    data: Vec<u8>,
}
impl Lines {
    pub fn observer() -> Self {
        Self {
            observe: true,
            ..Default::default()
        }
    }
    // Only the telemetry copy drops arrays and long strings. Keep the closing quote
    // and subsequent fields (including type and usage) even across chunks.
    fn observe_slice(&mut self, slice: &[u8]) {
        for &b in slice {
            if self.oversized {
                break;
            }
            if self.buf.len() + self.data.len() >= 1024 * 1024 {
                self.oversized = true;
                self.buf.clear();
                self.data.clear();
                break;
            }
            let inside_array = self.arrays > 0;
            if let Some(start) = self.quoted {
                if self.escaped {
                    self.escaped = false
                } else if b == b'\\' {
                    self.escaped = true
                } else if b == b'"' {
                    self.quoted = None
                }
                if !inside_array && self.buf.len() - start >= 4096 {
                    if self.quoted.is_some() {
                        continue;
                    }
                    self.buf.truncate(start);
                }
            } else {
                match b {
                    b'"' => self.quoted = Some(self.buf.len() + 1),
                    b'[' if self.buf.starts_with(b"data:") => self.arrays += 1,
                    b']' if inside_array => self.arrays -= 1,
                    _ => {}
                }
            }
            if inside_array && self.arrays > 0 && b != b'\n' {
                continue;
            }
            self.buf.push(b);
        }
    }
    pub fn at_boundary(&self) -> bool {
        !self.oversized && !self.in_event && self.buf.is_empty() && self.data.is_empty()
    }
    pub fn feed(&mut self, chunk: &[u8]) -> Result<Vec<Vec<u8>>> {
        let mut frames = vec![];
        for slice in chunk.split_inclusive(|c| *c == b'\n') {
            if self.observe {
                self.observe_slice(slice);
                if self.oversized {
                    if slice.ends_with(b"\n") {
                        self.in_event = true;
                        self.oversized = false;
                        self.arrays = 0;
                        self.quoted = None;
                        self.escaped = false;
                    }
                    continue;
                }
            } else {
                ensure!(
                    self.buf.len() + self.data.len() + slice.len() <= 16 * 1024 * 1024,
                    "oversize event"
                );
                self.buf.extend_from_slice(slice);
            }
            if self.buf.last() != Some(&b'\n') {
                continue;
            }
            self.arrays = 0;
            self.quoted = None;
            self.escaped = false;
            self.buf.pop();
            if self.buf.last() == Some(&b'\r') {
                self.buf.pop();
            }
            if !self.began {
                if self.buf.starts_with(b"\xef\xbb\xbf") {
                    self.buf.drain(..3);
                }
                self.began = true;
            }
            self.in_event = !self.buf.is_empty();
            if self.buf.is_empty() && !self.data.is_empty() {
                frames.push(std::mem::take(&mut self.data))
            } else if let Some(data) = self.buf.strip_prefix(b"data:") {
                if !self.data.is_empty() {
                    self.data.push(b'\n')
                }
                self.data
                    .extend_from_slice(data.strip_prefix(b" ").unwrap_or(data));
            }
            self.buf.clear();
        }
        Ok(frames)
    }
}
#[derive(Default, Clone)]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    pub cached: u64,
}
impl Usage {
    pub fn update(&mut self, v: &V) {
        let u = v
            .get("usage")
            .or_else(|| v["response"].get("usage"))
            .or_else(|| v["message"].get("usage"));
        if let Some(u) = u {
            self.input = u["input_tokens"]
                .as_u64()
                .or(u["prompt_tokens"].as_u64())
                .unwrap_or(self.input);
            self.output = u["output_tokens"]
                .as_u64()
                .or(u["completion_tokens"].as_u64())
                .unwrap_or(self.output);
            self.cached = u["input_tokens_details"]["cached_tokens"]
                .as_u64()
                .or(u["prompt_tokens_details"]["cached_tokens"].as_u64())
                .or(u["cache_read_input_tokens"].as_u64())
                .unwrap_or(self.cached);
        }
    }
    fn value(&self) -> V {
        json!({"input_tokens":self.input,"input_tokens_details":{"cached_tokens":self.cached},"output_tokens":self.output,"total_tokens":self.input+self.output})
    }
}
#[derive(Default)]
struct Call {
    id: String,
    name: String,
    args: String,
}
pub struct Bridge {
    tools: Tools,
    id: String,
    model: String,
    created: i64,
    seq: u64,
    answer: String,
    calls: BTreeMap<u64, Call>,
    pub usage: Usage,
    pub ended: bool,
    limited: bool,
    bytes: usize,
}
impl Bridge {
    pub fn new(tools: Tools, model: String) -> Self {
        Self {
            tools,
            id: format!("resp_{}", uuid::Uuid::new_v4().simple()),
            model,
            created: chrono::Utc::now().timestamp(),
            seq: 0,
            answer: String::new(),
            calls: BTreeMap::new(),
            usage: Usage::default(),
            ended: false,
            limited: false,
            bytes: 0,
        }
    }
    fn event(&mut self, ty: &str, mut obj: V, out: &mut Vec<u8>) {
        obj["type"] = json!(ty);
        obj["sequence_number"] = json!(self.seq);
        self.seq += 1;
        out.extend_from_slice(format!("event: {ty}\ndata: ").as_bytes());
        serde_json::to_writer(&mut *out, &obj).unwrap();
        out.extend_from_slice(b"\n\n");
    }
    fn base(&self, status: &str) -> V {
        json!({"id":self.id,"object":"response","created_at":self.created,"status":status,"model":self.model,"output":[],"error":null,"incomplete_details":null})
    }
    fn msg(&self) -> V {
        json!({"id":format!("msg_{}",self.id),"type":"message","role":"assistant","status":"in_progress","content":[]})
    }
    pub fn start(&mut self) -> Vec<u8> {
        let mut out = vec![];
        for t in ["response.created", "response.in_progress"] {
            self.event(t, json!({"response":self.base("in_progress")}), &mut out)
        }
        out
    }
    fn append(&mut self, s: &str, out: &mut Vec<u8>) {
        if s.is_empty() {
            return;
        }
        let msg = self.msg();
        if self.answer.is_empty() {
            self.event(
                "response.output_item.added",
                json!({"output_index":0,"item":msg}),
                out,
            );
            self.event("response.content_part.added",json!({"output_index":0,"content_index":0,"item_id":msg["id"],"part":{"type":"output_text","text":"","annotations":[]}}),out);
        }
        self.answer.push_str(s);
        self.event(
            "response.output_text.delta",
            json!({"item_id":msg["id"],"output_index":0,"content_index":0,"delta":s}),
            out,
        );
    }
    pub fn accept(&mut self, data: &[u8]) -> Result<Vec<u8>> {
        self.bytes += data.len();
        ensure!(self.bytes <= 64 * 1024 * 1024, "output limit");
        if data == b"[DONE]" {
            self.ended = true;
            return Ok(vec![]);
        }
        let v: V = serde_json::from_slice(data)?;
        ensure!(
            v["error"].is_null() && v["type"] != "error",
            "upstream error"
        );
        self.usage.update(&v);
        let mut out = vec![];
        if let Some(choice) = v["choices"].get(0) {
            self.limited |= choice["finish_reason"] == "length";
            let d = choice.get("delta").unwrap_or(&choice["message"]);
            self.append(text(&d["content"]), &mut out);
            for (n, t) in d["tool_calls"].as_array().into_iter().flatten().enumerate() {
                let c = self
                    .calls
                    .entry(t["index"].as_u64().unwrap_or(n as u64))
                    .or_default();
                c.id.push_str(text(&t["id"]));
                c.name.push_str(text(&t["function"]["name"]));
                c.args.push_str(text(&t["function"]["arguments"]));
            }
        }
        let idx = v["index"].as_u64().unwrap_or_default();
        match text(&v["type"]) {
            "content_block_start" => {
                let b = &v["content_block"];
                if b["type"] == "tool_use" {
                    self.calls.insert(
                        idx,
                        Call {
                            id: text(&b["id"]).into(),
                            name: text(&b["name"]).into(),
                            args: String::new(),
                        },
                    );
                } else {
                    self.append(text(&b["text"]), &mut out)
                }
            }
            "content_block_delta" => {
                let d = &v["delta"];
                self.append(text(&d["text"]), &mut out);
                if let Some(c) = self.calls.get_mut(&idx) {
                    c.args.push_str(text(&d["partial_json"]))
                }
            }
            "message_delta" => self.limited |= v["delta"]["stop_reason"] == "max_tokens",
            "message_stop" => self.ended = true,
            "message" => {
                self.limited = v["stop_reason"] == "max_tokens";
                for (i, p) in v["content"].as_array().into_iter().flatten().enumerate() {
                    if p["type"] == "tool_use" {
                        self.calls.insert(
                            i as u64,
                            Call {
                                id: text(&p["id"]).into(),
                                name: text(&p["name"]).into(),
                                args: p["input"].to_string(),
                            },
                        );
                    } else {
                        self.append(text(&p["text"]), &mut out)
                    }
                }
            }
            _ => {}
        }
        Ok(out)
    }
    pub fn finish(&mut self) -> Result<(V, Vec<u8>)> {
        let mut out = vec![];
        let mut output = vec![];
        if !self.answer.is_empty() {
            let mut m = self.msg();
            let part = json!({"type":"output_text","text":self.answer,"annotations":[]});
            self.event(
                "response.output_text.done",
                json!({"item_id":m["id"],"output_index":0,"content_index":0,"text":self.answer}),
                &mut out,
            );
            self.event(
                "response.content_part.done",
                json!({"item_id":m["id"],"output_index":0,"content_index":0,"part":part}),
                &mut out,
            );
            m["content"] = json!([part]);
            m["status"] = json!("completed");
            self.event(
                "response.output_item.done",
                json!({"output_index":0,"item":m}),
                &mut out,
            );
            output.push(m);
        }
        for (_, c) in std::mem::take(&mut self.calls) {
            ensure!(!c.name.is_empty() && !c.id.is_empty(), "incomplete tool");
            let args = if c.args.is_empty() { "{}" } else { &c.args };
            ensure!(
                serde_json::from_str::<V>(args)?.is_object(),
                "invalid tool arguments"
            );
            let item = self.tools.restore(&c.name, &c.id, args, "completed");
            let index = output.len();
            let custom = item["type"] == "custom_tool_call";
            let key = if custom { "input" } else { "arguments" };
            let prefix = if custom {
                "response.custom_tool_call_input"
            } else {
                "response.function_call_arguments"
            };
            let mut initial = item.clone();
            initial[key] = json!("");
            initial["status"] = json!("in_progress");
            self.event(
                "response.output_item.added",
                json!({"output_index":index,"item":initial}),
                &mut out,
            );
            self.event(
                &format!("{prefix}.delta"),
                json!({"output_index":index,"item_id":item["id"],"delta":item[key]}),
                &mut out,
            );
            self.event(
                &format!("{prefix}.done"),
                json!({"output_index":index,"item_id":item["id"],(key):item[key]}),
                &mut out,
            );
            self.event(
                "response.output_item.done",
                json!({"output_index":index,"item":item}),
                &mut out,
            );
            output.push(item);
        }
        ensure!(!output.is_empty() || self.limited, "empty completion");
        let status = if self.limited {
            "incomplete"
        } else {
            "completed"
        };
        let mut response = self.base(status);
        response["output"] = V::Array(output);
        response["usage"] = self.usage.value();
        if self.limited {
            response["incomplete_details"] = json!({"reason":"max_output_tokens"})
        }
        self.event(
            &format!("response.{status}"),
            json!({"response":response}),
            &mut out,
        );
        Ok((response, out))
    }
}

/// Some native endpoints omit Content-Type. Wait only for enough bytes to
/// distinguish an SSE field from JSON, including across TCP segment boundaries.
pub fn sse_prefix(raw: &[u8]) -> Option<bool> {
    let bom = b"\xef\xbb\xbf";
    if raw.len() < 3 && bom.starts_with(raw) {
        return None;
    }
    let mut data = raw.strip_prefix(bom).unwrap_or(raw);
    while let Some((b'\n' | b'\r', rest)) = data.split_first() {
        data = rest
    }
    let markers: [&[u8]; 5] = [b":", b"data:", b"event:", b"id:", b"retry:"];
    if markers.iter().any(|m| data.starts_with(m)) {
        Some(true)
    } else if markers.iter().any(|m| m.starts_with(data)) {
        None
    } else {
        Some(false)
    }
}
