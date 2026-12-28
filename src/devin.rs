//! Cascade Connect RPC. Only the fields used by the local client are decoded.
use crate::{bridge::text, stream::Bridge};
use anyhow::{Context, Result, bail, ensure};
use bytes::{Buf, BytesMut};
use serde_json::{Value as V, json};
use std::collections::HashSet;
use uuid::Uuid;
pub const ID: &str = "devin-cli";
pub const BASE: &str = "https://server.codeium.com";
pub const SERVICE: &str = "exa.api_server_pb.ApiServerService";
pub fn token(path: &std::path::Path) -> Result<String> {
    let raw = std::fs::read_to_string(path)?;
    let doc = raw
        .parse::<toml_edit::DocumentMut>()
        .map_err(|_| anyhow::anyhow!("invalid credential document"))?;
    let configured = doc
        .get("api_server_url")
        .and_then(|v| v.as_str())
        .unwrap_or(BASE);
    ensure!(
        configured.trim_end_matches('/') == BASE,
        "custom Cascade endpoint requires configuration"
    );
    let s = doc
        .get("windsurf_api_key")
        .and_then(|v| v.as_str())
        .context("login required")?;
    ensure!(
        !s.is_empty() && s.bytes().all(|c| c.is_ascii_graphic()),
        "invalid token"
    );
    Ok(s.to_owned())
}
#[derive(Default)]
struct Proto(Vec<u8>);
impl Proto {
    fn var(&mut self, mut n: u64) {
        while n >= 128 {
            self.0.push((n as u8) | 128);
            n >>= 7
        }
        self.0.push(n as u8)
    }
    fn num(&mut self, key: u64, n: u64) {
        self.var(key << 3);
        self.var(n)
    }
    fn float(&mut self, key: u64, n: f64) {
        self.var((key << 3) | 1);
        self.0.extend(n.to_le_bytes())
    }
    fn data(&mut self, key: u64, data: impl AsRef<[u8]>) {
        let b = data.as_ref();
        self.var((key << 3) | 2);
        self.var(b.len() as u64);
        self.0.extend(b)
    }
    fn uid(&mut self, key: u64) {
        self.data(key, Uuid::new_v4().to_string())
    }
    fn frame(self) -> Vec<u8> {
        let mut out = vec![0];
        out.extend((self.0.len() as u32).to_be_bytes());
        out.extend(self.0);
        out
    }
}
fn metadata(token: &str) -> Proto {
    let mut m = Proto::default();
    for (k, v) in [
        (1, "windsurf"),
        (2, "1.0.0"),
        (3, token),
        (4, "en"),
        (5, "mac"),
        (7, "1.0.0"),
        (12, "windsurf"),
    ] {
        m.data(k, v)
    }
    m
}
pub fn headers(req: reqwest::RequestBuilder, token: &str, stream: bool) -> reqwest::RequestBuilder {
    req.header("authorization", format!("Basic {token}-{token}"))
        .header("connect-protocol-version", "1")
        .header("connect-accept-encoding", "identity")
        .header(
            "content-type",
            if stream {
                "application/connect+proto"
            } else {
                "application/proto"
            },
        )
}
pub fn encode(chat: &V, token: &str) -> Result<Vec<u8>> {
    let mut r = Proto::default();
    r.data(1, metadata(token).0);
    r.num(7, 5);
    r.num(20, 1);
    r.data(21, text(&chat["model"]));
    for k in [16, 17, 22] {
        r.uid(k)
    }
    let mut t = Proto::default();
    t.uid(1);
    t.num(3, 4);
    t.num(4, 14);
    r.data(15, t.0);
    let mut config = Proto::default();
    config.num(1, 1);
    config.num(2, chat["max_tokens"].as_u64().unwrap_or(128000));
    config.num(3, 400);
    config.float(5, chat["temperature"].as_f64().unwrap_or(1.));
    config.num(7, 40);
    config.float(8, 0.95);
    r.data(8, config.0);
    let messages = chat["messages"]
        .as_array()
        .context("missing conversation")?;
    let last = messages.iter().rposition(|m| m["role"] == "assistant");
    let mut instructions = vec![];
    for (n, m) in messages.iter().enumerate() {
        let role = text(&m["role"]);
        let mut row = Proto::default();
        row.uid(1);
        if role == "system" {
            instructions.push(text(&m["content"]).to_string());
            continue;
        }
        row.num(
            2,
            match role {
                "assistant" => 2,
                "tool" => 4,
                "user" => 1,
                _ => bail!("unsupported role"),
            },
        );
        let mut parts = vec![];
        if let Some(t) = m["content"].as_str() {
            parts.push(t)
        }
        for p in m["content"].as_array().into_iter().flatten() {
            if let Some(t) = p["text"].as_str() {
                parts.push(t)
            } else if last.is_none_or(|i| n > i) {
                let (mime, data) = text(&p["image_url"]["url"])
                    .strip_prefix("data:")
                    .and_then(|s| s.split_once(";base64,"))
                    .context("inline image required")?;
                let mut image = Proto::default();
                image.data(1, data);
                image.data(2, mime);
                row.data(10, image.0)
            } else {
                parts.push("[Image omitted from history]")
            }
        }
        row.data(3, parts.join("\n"));
        if role == "tool" {
            row.data(7, text(&m["tool_call_id"]))
        }
        for tool in m["tool_calls"].as_array().into_iter().flatten() {
            let mut call = Proto::default();
            call.data(1, text(&tool["id"]));
            call.data(2, text(&tool["function"]["name"]));
            call.data(3, text(&tool["function"]["arguments"]));
            row.data(6, call.0)
        }
        r.data(3, row.0)
    }
    for t in chat["tools"].as_array().into_iter().flatten() {
        let f = &t["function"];
        let mut d = Proto::default();
        d.data(1, text(&f["name"]));
        d.data(2, text(&f["description"]));
        d.data(3, f["parameters"].to_string());
        r.data(10, d.0);
        instructions.push(format!("{}: {}", text(&f["name"]), text(&f["description"])));
    }
    if let Some(s) = chat["tool_choice"].as_str() {
        let mut choice = Proto::default();
        choice.data(1, s);
        r.data(12, choice.0)
    }
    r.data(2, instructions.join("\n\n"));
    Ok(r.frame())
}
fn var(data: &mut &[u8]) -> Result<u64> {
    let mut n = 0;
    for shift in (0..64).step_by(7) {
        let (b, tail) = data.split_first().context("truncated varint")?;
        *data = tail;
        ensure!(shift < 63 || *b < 2, "overflow");
        n |= u64::from(b & 127) << shift;
        if b & 128 == 0 {
            return Ok(n);
        }
    }
    bail!("invalid varint")
}
fn fields(mut input: &[u8]) -> Result<Vec<(u64, u64, &[u8])>> {
    let mut rows = vec![];
    while !input.is_empty() {
        ensure!(rows.len() < 65536, "too many fields");
        let key = var(&mut input)?;
        ensure!(key >= 8, "invalid key");
        let size = match key & 7 {
            0 => {
                let n = var(&mut input)?;
                rows.push((key >> 3, n, &input[..0]));
                continue;
            }
            1 => 8,
            2 => usize::try_from(var(&mut input)?)?,
            5 => 4,
            _ => bail!("invalid wire type"),
        };
        let (bytes, rest) = input.split_at_checked(size).context("truncated field")?;
        input = rest;
        if key & 7 == 2 {
            rows.push((key >> 3, 0, bytes))
        }
    }
    Ok(rows)
}
pub async fn discover(client: &reqwest::Client, base: &str, token: &str) -> Result<V> {
    let mut body = Proto::default();
    body.data(1, metadata(token).0);
    let r = headers(
        client.post(format!("{base}/{SERVICE}/GetCascadeModelConfigs")),
        token,
        false,
    )
    .body(body.0)
    .send()
    .await?;
    ensure!(r.status().is_success(), "model discovery failed");
    let bytes = axum::body::to_bytes(
        axum::body::Body::from_stream(r.bytes_stream()),
        8 * 1024 * 1024,
    )
    .await
    .map_err(|_| anyhow::anyhow!("invalid catalog"))?;
    let mut list = vec![];
    for (_, _, raw) in fields(&bytes)?.into_iter().filter(|x| x.0 == 1) {
        let mut m = json!({});
        let mut disabled = false;
        for (key, n, v) in fields(raw)? {
            match key {
                4 => disabled = n != 0,
                5 => m["images"] = json!(n != 0),
                18 => m["context"] = json!(n),
                22 => m["id"] = json!(std::str::from_utf8(v)?),
                _ => {}
            }
        }
        if !disabled && m["id"].is_string() {
            list.push(m)
        }
    }
    Ok(json!({"provider":ID,"models":list}))
}
#[derive(Default)]
pub struct Decoder {
    buffer: BytesMut,
    ids: HashSet<String>,
    pub finished: bool,
}
impl Decoder {
    pub fn feed(&mut self, bytes: &[u8], bridge: &mut Bridge) -> Result<Vec<u8>> {
        self.buffer.extend_from_slice(bytes);
        let mut out = vec![];
        while self.buffer.len() >= 5 {
            let flags = self.buffer[0];
            let len = u32::from_be_bytes(self.buffer[1..5].try_into().unwrap()) as usize;
            ensure!(
                matches!(flags, 0 | 2) && len <= 16 * 1024 * 1024 && !self.finished,
                "invalid Connect frame"
            );
            if self.buffer.len() < len + 5 {
                break;
            }
            self.buffer.advance(5);
            let data = self.buffer.split_to(len);
            if flags == 2 {
                let end: V = serde_json::from_slice(&data)?;
                ensure!(
                    end.is_object() && end["error"].is_null() && self.buffer.is_empty(),
                    "Connect stream failed"
                );
                self.finished = true;
                continue;
            }
            for (k, n, b) in fields(&data)? {
                let v = match k {
                    3 => json!({"choices":[{"delta":{"content":std::str::from_utf8(b)?}}]}),
                    5 if n == 13 => bail!("Cascade stopped with error"),
                    5 if n == 3 => json!({"choices":[{"finish_reason":"length"}]}),
                    6 => {
                        let mut call = json!({});
                        for (field, _, v) in fields(b)? {
                            match field {
                                1 => call["id"] = json!(std::str::from_utf8(v)?),
                                2 => call["name"] = json!(std::str::from_utf8(v)?),
                                3 => call["arguments"] = json!(std::str::from_utf8(v)?),
                                _ => {}
                            }
                        }
                        if !self.ids.insert(text(&call["id"]).to_string()) {
                            continue;
                        }
                        json!({"choices":[{"delta":{"tool_calls":[{"id":call["id"],"index":self.ids.len()-1,"function":call}]}}]})
                    }
                    7 => {
                        let mut u = json!({});
                        for (field, n, _) in fields(b)? {
                            match field {
                                2 => u["input_tokens"] = json!(n),
                                3 => u["output_tokens"] = json!(n),
                                5 => u["input_tokens_details"] = json!({"cached_tokens":n}),
                                _ => {}
                            }
                        }
                        json!({"usage":u})
                    }
                    _ => continue,
                };
                out.extend(bridge.accept(&serde_json::to_vec(&v)?)?);
            }
        }
        Ok(out)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fragmented_frames_are_checked() {
        let mut p = Proto::default();
        p.data(3, "hello");
        let mut data = p.frame();
        data.extend_from_slice(b"\x02\0\0\0\x02{}");
        let mut d = Decoder::default();
        let mut b = Bridge::new(Default::default(), "model".into());
        for byte in data.chunks(1) {
            d.feed(byte, &mut b).unwrap();
        }
        assert!(d.finished);
        assert_eq!(
            b.finish().unwrap().0["output"][0]["content"][0]["text"],
            "hello"
        );
        assert!(
            Decoder::default()
                .feed(b"\x02\0\0\0\x0c{\"error\":{}}", &mut b)
                .is_err()
        );
        assert!(fields(&[0x1a, 0xff]).is_err());
    }
}
