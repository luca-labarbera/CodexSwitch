//! Limit repeated uploads of inline tool images. Work on borrowed JSON spans
//! before building a provider-specific request or invoking a vision reader.
use anyhow::{Result, ensure};
use bytes::Bytes;
use serde::Deserialize;
use serde_json::value::RawValue;

pub const THRESHOLD: usize = 2 * 1024 * 1024;
const RECEIPT:&[u8]=br#"{"type":"input_text","text":"[Earlier tool image omitted after use. Reopen the source to inspect it again.]"}"#;

#[derive(Default, Clone, Copy)]
pub struct Stats {
    pub count: usize,
    pub saved: usize,
}
#[derive(Deserialize)]
struct Entry<'a> {
    #[serde(default, rename = "type")]
    kind: String,
    #[serde(default)]
    role: String,
    #[serde(borrow)]
    output: Option<&'a RawValue>,
}
#[derive(Deserialize)]
struct Part<'a> {
    #[serde(default, rename = "type")]
    kind: String,
    #[serde(borrow)]
    image_url: Option<&'a RawValue>,
}
fn inline(part: &RawValue) -> bool {
    let Ok(p) = serde_json::from_str::<Part>(part.get()) else {
        return false;
    };
    if p.kind != "input_image" {
        return false;
    }
    let Some(url) = p.image_url else { return false };
    let Some(rest) = url.get().strip_prefix("\"data:image/") else {
        return false;
    };
    rest.as_bytes()
        .iter()
        .take(128)
        .position(|b| *b == b',')
        .is_some_and(|i| rest[..i].ends_with(";base64"))
}
pub fn reduce(bytes: Bytes) -> Result<(Bytes, Stats)> {
    let unchanged = Stats::default();
    if bytes.len() <= THRESHOLD {
        return Ok((bytes, unchanged));
    }
    let env = serde_json::from_slice::<crate::replay::Envelope>(&bytes)?;
    let Some(input) = env.input.filter(|i| i.get().starts_with('[')) else {
        return Ok((bytes, unchanged));
    };
    let items: Vec<&RawValue> = serde_json::from_str(input.get())?;
    let mut recent_images = false;
    let mut older = false;
    let mut total = 0usize;
    let mut spans = Vec::new();
    for raw in items.into_iter().rev() {
        let Ok(entry) = serde_json::from_str::<Entry>(raw.get()) else {
            continue;
        };
        // Only a subsequent assistant action proves consumption. Parallel tool
        // results, developer reminders and retries do not end a visual batch.
        if entry.role == "assistant"
            || matches!(
                entry.kind.as_str(),
                "function_call"
                    | "custom_tool_call"
                    | "web_search_call"
                    | "image_generation_call"
                    | "computer_call"
            )
        {
            older |= recent_images;
            continue;
        }
        if !matches!(
            entry.kind.as_str(),
            "function_call_output" | "custom_tool_call_output"
        ) {
            continue;
        }
        let Some(output) = entry.output.filter(|o| o.get().starts_with('[')) else {
            continue;
        };
        let parts: Vec<&RawValue> = serde_json::from_str(output.get())?;
        for part in parts.into_iter().rev().filter(|p| inline(p)) {
            recent_images = true;
            let src = part.get();
            total += src.len();
            if !older || src.len() <= RECEIPT.len() {
                continue;
            }
            let start = (src.as_ptr() as usize)
                .checked_sub(bytes.as_ptr() as usize)
                .ok_or_else(|| anyhow::anyhow!("invalid image range"))?;
            ensure!(start + src.len() <= bytes.len(), "image outside input");
            spans.push((start, start + src.len()));
        }
    }
    if total <= THRESHOLD || spans.is_empty() {
        return Ok((bytes, unchanged));
    }
    let saved = spans
        .iter()
        .map(|(start, end)| end - start - RECEIPT.len())
        .sum::<usize>();
    let count = spans.len();
    let mut out = Vec::with_capacity(bytes.len() - saved);
    let mut cursor = 0;
    for (start, end) in spans.into_iter().rev() {
        ensure!(cursor <= start, "overlapping images");
        out.extend_from_slice(&bytes[cursor..start]);
        out.extend_from_slice(RECEIPT);
        cursor = end;
    }
    out.extend_from_slice(&bytes[cursor..]);
    Ok((out.into(), Stats { count, saved }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    fn check(data: Value) -> (Value, Stats) {
        let input = Bytes::from(data.to_string());
        let (out, stats) = reduce(input.clone()).unwrap();
        assert_eq!(input.len() - out.len(), stats.saved);
        let again = reduce(out.clone()).unwrap();
        assert_eq!(again.0, out);
        (serde_json::from_slice(&out).unwrap(), stats)
    }
    fn image(n: usize) -> Value {
        json!({"type":"input_image","image_url":format!("data:image/png;base64,{}","a".repeat(n))})
    }
    fn result(id: &str, n: usize) -> Value {
        json!({"type":"custom_tool_call_output","call_id":id,"output":[{"type":"input_text","text":"keep this"},image(n)]})
    }
    #[test]
    fn keeps_parallel_results_and_all_user_attachments() {
        let old = result("first", THRESHOLD);
        let body = json!({"model":"sample","input":[{"role":"user","content":[image(1024)]},old,{"type":"function_call","name":"read"},result("two",512),{"role":"developer","content":"reminder"},result("three",1024),{"role":"assistant","content":"done"},{"role":"user","content":"again"}]});
        let (v, stats) = check(body.clone());
        assert_eq!(stats.count, 1);
        let mut expected = body;
        expected["input"][1]["output"][1] = serde_json::from_slice(RECEIPT).unwrap();
        assert_eq!(v, expected);
    }
    #[test]
    fn retries_and_unconsumed_images_are_untouched() {
        let body = json!({"input":[result("one",THRESHOLD),{"type":"reasoning"},{"role":"user","content":"retry"},result("two",1024)]});
        assert_eq!(check(body.clone()).0, body);
    }
    #[test]
    fn small_histories_and_remote_references_are_preserved() {
        let body = json!({"input":[result("one",1024),{"role":"assistant"},result("two",200)]});
        assert_eq!(check(body.clone()).0, body);
        let body = json!({"input":[{"type":"function_call_output","call_id":"f","output":[image(THRESHOLD),{"type":"input_image","image_url":"https://example.invalid/a"},{"type":"input_image","file_id":"id"}]},{"type":"custom_tool_call"},result("two",128)]});
        let (v, stats) = check(body.clone());
        assert_eq!(stats.count, 1);
        assert_eq!(v["input"][0]["output"][1], body["input"][0]["output"][1]);
        assert_eq!(v["input"][0]["output"][2], body["input"][0]["output"][2]);
    }
}

// Scan the outer input array as the network delivers it. Only a complete,
// independently parsed output can become a candidate for replacement. Keep
// the last batch, plus the small history until the original threshold is met.
#[derive(Default)]
pub struct Upload {
    depth: usize,
    quoted: bool,
    escape: bool,
    string_start: usize,
    key: bool,
    colon: bool,
    input: bool,
    start: usize,
    scanned: usize,
    previous: Vec<(usize, usize)>,
    batch: Vec<(usize, usize)>,
    total: usize,
    has_image: bool,
    pub stats: Stats,
}
impl Upload {
    pub fn scan(&mut self, buf: &mut bytes::BytesMut) -> Result<()> {
        while self.scanned < buf.len() {
            let i = self.scanned;
            self.scanned += 1;
            let b = buf[i];
            if self.quoted {
                if self.escape {
                    self.escape = false;
                    continue;
                }
                if b == b'\\' {
                    self.escape = true;
                    continue;
                }
                if b == b'"' {
                    self.quoted = false;
                    if self.depth == 1 {
                        self.key = &buf[self.string_start..i] == b"input";
                        self.colon = false;
                    }
                }
                continue;
            }
            match b {
                b'"' => {
                    self.quoted = true;
                    self.string_start = i + 1;
                }
                b':' if self.depth == 1 => self.colon = self.key,
                b'{' | b'[' => {
                    if self.depth == 1 && self.key && self.colon && b == b'[' {
                        self.input = true;
                        self.start = i + 1;
                    }
                    self.key = false;
                    self.colon = false;
                    self.depth += 1;
                    ensure!(self.depth <= 128, "nested JSON limit");
                }
                b',' | b']' if self.input && self.depth == 2 => {
                    self.item(&buf[self.start..i])?;
                    if self.total > THRESHOLD && !self.previous.is_empty() && self.has_image {
                        // Compact in-place once per batch. Only the current chunk and the
                        // surviving tail are moved. Offsets always refer to the current buffer.
                        let mut cursor = self.previous[0].0;
                        let mut src = cursor;
                        for (a, b) in self.previous.drain(..) {
                            buf.copy_within(src..a, cursor);
                            cursor += a - src;
                            buf[cursor..cursor + RECEIPT.len()].copy_from_slice(RECEIPT);
                            cursor += RECEIPT.len();
                            src = b;
                            self.stats.count += 1;
                        }
                        let delta = src - cursor;
                        buf.copy_within(src.., cursor);
                        buf.truncate(buf.len() - delta);
                        for (a, b) in &mut self.batch {
                            *a -= delta;
                            *b -= delta;
                        }
                        self.stats.saved += delta;
                        self.scanned -= delta;
                    }
                    self.start = self.scanned;
                    if b == b']' {
                        self.input = false;
                        self.depth -= 1
                    }
                }
                b'}' | b']' => {
                    self.depth = self
                        .depth
                        .checked_sub(1)
                        .ok_or_else(|| anyhow::anyhow!("invalid JSON depth"))?
                }
                b',' if self.depth == 1 => {
                    self.key = false;
                    self.colon = false;
                }
                _ => {}
            }
        }
        Ok(())
    }
    fn item(&mut self, raw: &[u8]) -> Result<()> {
        let Ok(entry) = serde_json::from_slice::<Entry>(raw) else {
            return Ok(());
        };
        if entry.role == "assistant"
            || matches!(
                entry.kind.as_str(),
                "function_call"
                    | "custom_tool_call"
                    | "web_search_call"
                    | "image_generation_call"
                    | "computer_call"
            )
        {
            self.previous.append(&mut self.batch);
            self.has_image = false;
            return Ok(());
        }
        if !matches!(
            entry.kind.as_str(),
            "function_call_output" | "custom_tool_call_output"
        ) {
            return Ok(());
        }
        let Some(output) = entry.output.filter(|o| o.get().starts_with('[')) else {
            return Ok(());
        };
        let parts: Vec<&RawValue> = serde_json::from_str(output.get())?;
        for part in parts.into_iter().filter(|v| inline(v)) {
            let src = part.get();
            self.has_image = true;
            self.total += src.len();
            if src.len() > RECEIPT.len() {
                let off = src.as_ptr() as usize - raw.as_ptr() as usize;
                self.batch
                    .push((self.start + off, self.start + off + src.len()));
            }
        }
        Ok(())
    }
}
