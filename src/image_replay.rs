//! Limit repeated uploads of old audio and inline tool images. Work on borrowed JSON spans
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
    pub audio: usize,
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
    #[serde(borrow)]
    content: Option<&'a RawValue>,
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
    Ok((
        out.into(),
        Stats {
            count,
            saved,
            audio: 0,
        },
    ))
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
enum Media {
    Audio,
    Image,
}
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
    pending: Vec<(usize, usize, Media)>,
    boundary: usize,
    has_audio: bool,
    total: usize,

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
                    self.item(buf, i)?;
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
    fn item(&mut self, buf: &mut bytes::BytesMut, end: usize) -> Result<()> {
        let raw = &buf[self.start..end];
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
            // Audio becomes redundant only after a later assistant action.
            if self.has_audio {
                self.compact(buf, Media::Audio);
                self.has_audio = false;
            }
            self.boundary = self.pending.len();
            return Ok(());
        }
        let tool = matches!(
            entry.kind.as_str(),
            "function_call_output" | "custom_tool_call_output"
        );
        let parts = if tool {
            entry.output
        } else if entry.role == "user" {
            entry.content
        } else {
            None
        };
        let Some(parts) = parts.filter(|v| v.get().starts_with('[')) else {
            return Ok(());
        };
        let mut new_image = false;
        for part in serde_json::from_str::<Vec<&RawValue>>(parts.get())? {
            let src = part.get();
            let kind = if tool && inline(part) {
                new_image = true;
                self.total += src.len();
                if src.len() <= RECEIPT.len() {
                    continue;
                }
                Media::Image
            } else if src.len() > AUDIO_RECEIPT.len()
                && src.contains("input_audio")
                && serde_json::from_str::<Part>(src).is_ok_and(|p| p.kind == "input_audio")
            {
                self.has_audio = true;
                Media::Audio
            } else {
                continue;
            };
            let start = src.as_ptr() as usize - buf.as_ptr() as usize;
            self.pending.push((start, start + src.len(), kind));
        }
        if new_image && self.total > THRESHOLD && self.boundary > 0 {
            self.compact(buf, Media::Image);
            self.boundary = 0;
        }
        Ok(())
    }
    fn compact(&mut self, buf: &mut bytes::BytesMut, kind: Media) {
        let mut src = 0;
        let mut removed = 0;
        let mut index = 0;
        self.pending.retain_mut(|(a, b, media)| {
            let earlier = index < self.boundary;
            index += 1;
            let replacement = match (&kind, &*media) {
                (Media::Image, Media::Image) if earlier => {
                    self.stats.count += 1;
                    self.stats.saved += *b - *a - RECEIPT.len();
                    RECEIPT
                }
                (Media::Audio, Media::Audio) => {
                    self.stats.audio += 1;
                    AUDIO_RECEIPT.as_slice()
                }
                _ => {
                    *a -= removed;
                    *b -= removed;
                    return true;
                }
            };
            if removed != 0 {
                buf.copy_within(src..*a, src - removed);
            }
            let dst = *a - removed;
            buf[dst..dst + replacement.len()].copy_from_slice(replacement);
            removed += *b - *a - replacement.len();
            src = *b;
            false
        });
        if removed > 0 {
            buf.copy_within(src.., src - removed);
            buf.truncate(buf.len() - removed);
            self.scanned -= removed;
        }
    }
}
static AUDIO_RECEIPT: std::sync::LazyLock<Vec<u8>> =
    std::sync::LazyLock::new(|| serde_json::to_vec(&crate::bridge::omitted_audio()).unwrap());
