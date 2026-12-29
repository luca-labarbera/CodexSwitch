use crate::stream::Usage;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    io::{BufRead, BufReader, Seek, SeekFrom, Write},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Instant,
};
use tokio::sync::OwnedSemaphorePermit;

#[derive(Default)]
pub struct Activity {
    scopes: BTreeMap<u64, crate::quota::Scope>,
    quotas: BTreeMap<crate::quota::Scope, crate::quota::Windows>,
    pub notify: Option<Box<dyn Fn() + Send>>,
    pub active: BTreeMap<u64, Value>,
    pub last: Value,
    pub next: u64,
    pub failed: Option<Instant>,
}
impl Activity {
    pub fn account_quota(&self, id: &str) -> Option<u64> {
        self.profile_window(id).map(|w| w.0)
    }
    pub fn profile_window(&self, id: &str) -> Option<(u64, &'static str)> {
        self.quotas
            .get(&crate::quota::scope("profile", id.as_bytes()))?
            .best()
            .map(|q| (q.0.into(), q.1))
    }
    pub fn active_rows(&self) -> Vec<Value> {
        let now = chrono::Utc::now().timestamp();
        self.active
            .values()
            .map(|r| {
                let mut row = r.clone();
                let at = row["progressAt"].as_i64().unwrap_or(now);
                row["quietSeconds"] = json!((now - at).max(0));
                row["stalled"] = json!(now - at >= 45);
                row
            })
            .collect()
    }
    pub fn failure_deadline(&self) -> Option<Instant> {
        self.failed
            .map(|at| at + std::time::Duration::from_secs(8))
            .filter(|until| *until > Instant::now())
    }
    pub fn view(&self) -> Value {
        let current = self.active.values().next_back().unwrap_or(&self.last);
        let state = if !self.active.is_empty() {
            "generating"
        } else if self.failure_deadline().is_some() {
            "error"
        } else {
            "idle"
        };
        json!({"state":state,"activeCount":self.active.len(),"active":self.active_rows(),"model":current["model"],"provider":current["provider"]})
    }
}
pub type Shared = Arc<Mutex<Activity>>;
pub struct Turn {
    activity: Shared,
    id: u64,
    path: PathBuf,
    start: Instant,
    _permit: Arc<OwnedSemaphorePermit>,
    pub status: u16,
    stream_error: Option<&'static str>,
    last_tick: Instant,
    pub retries: u8,
    pub failover_from: Option<String>,
    pub usage: Usage,
    pub saved: usize,
    pub omitted: usize,
    pub images: crate::image_replay::Stats,
    pub response_ms: Option<u128>,
    pub first_ms: Option<u128>,
}
impl Turn {
    pub fn bind_quota(&self, scope: crate::quota::Scope, initial: crate::quota::Windows) {
        let mut a = self.activity.lock().unwrap();
        a.scopes.insert(self.id, scope);
        if a.quotas.len() >= 128 {
            let active = a.scopes.values().copied().collect::<Vec<_>>();
            a.quotas.retain(|key, _| active.contains(key));
        }
        let samples = a.quotas.entry(scope).or_default();
        if samples.best().is_none() {
            *samples = initial
        }
        let best = samples.best();
        if let Some(v) = a.active.get_mut(&self.id) {
            Self::write_quota(v, best);
        }
        if let Some(update) = &a.notify {
            update()
        }
    }
    fn write_quota(v: &mut Value, best: Option<(u8, &str, i64)>) {
        if let Some((left, period, until)) = best {
            v["remaining"] = json!(left);
            v["quotaWindow"] = json!(period);
            v["quotaUntil"] = json!(until);
        }
    }
    pub fn quota(&self, windows: crate::quota::Windows) {
        if windows.best().is_none() {
            return;
        }
        let mut a = self.activity.lock().unwrap();
        let Some(scope) = a.scopes.get(&self.id).copied() else {
            return;
        };
        let samples = a.quotas.entry(scope).or_default();
        samples.merge(windows);
        let best = samples.best();
        let mut changed = false;
        let Activity { active, scopes, .. } = &mut *a;
        for (id, v) in active.iter_mut() {
            if scopes.get(id) == Some(&scope) {
                changed |= crate::quota::display(v) != best.map(|x| u64::from(x.0));
                Self::write_quota(v, best);
            }
        }
        if changed && let Some(update) = &a.notify {
            update()
        }
    }
    // Keep only an allowlisted category. Provider messages may contain user data.
    pub fn stream_failure(&mut self, event: &Value, status: Option<u16>) {
        let code = [
            &event["response"]["error"]["code"],
            &event["error"]["code"],
            &event["code"],
        ]
        .into_iter()
        .find_map(Value::as_str)
        .unwrap_or_default();
        self.stream_error = Some(match code {
            "context_length_exceeded" | "context_window_exceeded" | "context_length_error" => {
                "context_limit"
            }
            "insufficient_quota" | "usage_limit_reached" => "quota",
            "rate_limit_exceeded" | "rate_limit_error" => "rate_limit",
            "invalid_api_key" | "invalid_token" | "token_expired" | "authentication_error" => {
                "authentication"
            }
            _ => "provider",
        });
        self.status = status.unwrap_or(0);
        self.usage.update(event);
    }
    pub fn set_status(&mut self, code: u16) {
        self.status = code
    }
    pub fn set_usage(&mut self, u: &Usage) {
        self.usage = u.clone()
    }
    pub fn new(
        activity: Shared,
        model: &str,
        provider: &str,
        path: PathBuf,
        permit: Arc<OwnedSemaphorePermit>,
    ) -> Self {
        let mut a = activity.lock().unwrap();
        a.next += 1;
        let id = a.next;
        a.active.insert(
            id,
            json!({"model":model,"provider":provider,"startedAt":chrono::Utc::now().to_rfc3339()}),
        );
        if provider != "openai"
            && let Some(notify) = &a.notify
        {
            notify();
        }
        drop(a);
        Self {
            activity,
            id,
            path,
            start: Instant::now(),
            _permit: permit,
            status: 0,
            stream_error: None,
            last_tick: Instant::now(),
            retries: 0,
            failover_from: None,
            usage: Usage::default(),
            saved: 0,
            omitted: 0,
            images: Default::default(),
            response_ms: None,
            first_ms: None,
        }
    }
    pub fn identify(&self, h: &axum::http::HeaderMap, size: usize) {
        use sha2::{Digest, Sha256};
        let mut a = self.activity.lock().unwrap();
        if let Some(r) = a.active.get_mut(&self.id) {
            r["phase"] = json!("preparing");
            r["progressAt"] = json!(chrono::Utc::now().timestamp());
            r["requestBytes"] = json!(size);
            if let Some(t) = ["thread-id", "session_id", "session-id"]
                .iter()
                .find_map(|k| h.get(*k))
            {
                r["threadTag"] = json!(&format!("{:x}", Sha256::digest(t.as_bytes()))[..8]);
            }
        }
    }
    pub fn websocket(&self) {
        if let Some(row) = self.activity.lock().unwrap().active.get_mut(&self.id) {
            row["transport"] = json!("websocket");
        }
    }
    pub fn phase(&self, stage: &str) {
        if let Some(r) = self.activity.lock().unwrap().active.get_mut(&self.id) {
            r["phase"] = json!(stage);
            r["progressAt"] = json!(chrono::Utc::now().timestamp());
        }
    }
    pub fn progress(&mut self) {
        if self.last_tick.elapsed().as_secs() >= 3 {
            self.last_tick = Instant::now();
            self.phase("streaming");
        }
    }
    pub fn headers(&mut self) {
        self.phase("receiving");
        self.response_ms = Some(self.start.elapsed().as_millis())
    }
    pub fn first(&mut self) {
        if self.first_ms.is_none() {
            self.phase("streaming");
        }
        self.first_ms
            .get_or_insert(self.start.elapsed().as_millis());
    }
}
impl Drop for Turn {
    fn drop(&mut self) {
        let mut a = self.activity.lock().unwrap();
        let Some(mut row) = a.active.remove(&self.id) else {
            return;
        };
        a.scopes.remove(&self.id);
        a.last = row.clone();
        if self.stream_error != Some("context_limit") {
            if self.stream_error.is_some() || self.status >= 400 {
                a.failed = Some(Instant::now())
            } else if (200..300).contains(&self.status) {
                a.failed = None;
            }
        }
        if let Some(notify) = &a.notify {
            notify();
        }
        drop(a);
        row.as_object_mut().unwrap().remove("startedAt");
        for key in [
            "remaining",
            "quotaUntil",
            "quotaWindow",
            "threadTag",
            "phase",
            "progressAt",
        ] {
            row.as_object_mut().unwrap().remove(key);
        }
        if let Some(from) = self.failover_from.take() {
            row["failoverFrom"] = json!(from);
        }
        if self.retries > 0 {
            row["retries"] = json!(self.retries);
        }
        if self.images.count > 0 {
            row["omittedImages"] = json!(self.images.count);
            row["imageBytesSaved"] = json!(self.images.saved);
        }
        let u = &self.usage;
        let fields = json!({"at":chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis,true),"meteringVersion":1,"durationMs":self.start.elapsed().as_millis(),"status":self.status,"inputTokens":u.input,"outputTokens":u.output,"cachedInputTokens":u.cached,"totalTokens":u.input.saturating_add(u.output),"responseStartMs":self.response_ms,"firstTokenMs":self.first_ms,"toolResultBytesSaved":self.saved,"omittedAudio":self.omitted+self.images.audio});
        row.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        if let Some(reason) = self.stream_error {
            row["streamError"] = json!(reason);
            if self.status == 0 {
                row.as_object_mut().unwrap().remove("status");
            }
        }
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        if let Ok(mut f) = options.open(&self.path) {
            let mut line = row.to_string();
            line.push('\n');
            let _ = f.write_all(line.as_bytes());
        }
    }
}
pub fn recent(path: &std::path::Path) -> Vec<Value> {
    let Ok(mut f) = File::open(path) else {
        return vec![];
    };
    let offset = f
        .metadata()
        .map_or(0, |m| m.len().saturating_sub(128 * 1024));
    if f.seek(SeekFrom::Start(offset)).is_err() {
        return vec![];
    }
    let mut rows: Vec<Value> = BufReader::new(f.take(128 * 1024))
        .lines()
        .map_while(Result::ok)
        .filter_map(|s| serde_json::from_str(&s).ok())
        .collect();
    rows.reverse();
    rows.truncate(100);
    rows
}
use std::io::Read;

#[derive(Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct Totals {
    requests: u64,
    errors: u64,
    cancelled: u64,
    retries: u64,
    recovered: u64,
    input_tokens: u64,
    cached_input_tokens: u64,
    output_tokens: u64,
    total_tokens: u64,
    duration_ms: u64,
    tool_result_bytes_saved: u64,
}
impl Totals {
    fn add(&mut self, row: &Value) {
        let value = |k: &str| row[k].as_u64().unwrap_or(0);
        let status = value("status");
        self.requests += 1;
        let failed = row["streamError"].is_string() || status >= 400;
        self.errors += u64::from(failed);
        self.cancelled += u64::from(!failed && status == 0);
        self.retries = self.retries.saturating_add(value("retries"));
        self.recovered +=
            u64::from(!failed && value("retries") > 0 && (200..300).contains(&status));
        self.duration_ms = self.duration_ms.saturating_add(value("durationMs"));
        self.tool_result_bytes_saved = self
            .tool_result_bytes_saved
            .saturating_add(value("toolResultBytesSaved"));
        let input = value("inputTokens");
        let output = value("outputTokens");
        self.input_tokens = self.input_tokens.saturating_add(input);
        self.output_tokens = self.output_tokens.saturating_add(output);
        self.cached_input_tokens = self
            .cached_input_tokens
            .saturating_add(value("cachedInputTokens"));
        self.total_tokens = self.total_tokens.saturating_add(
            row["totalTokens"]
                .as_u64()
                .unwrap_or_else(|| input.saturating_add(output)),
        );
    }
}
pub fn summary(dir: &std::path::Path, days: u32) -> anyhow::Result<Value> {
    anyhow::ensure!((1..=366).contains(&days), "expected 1 to 366 days");
    let now = chrono::Utc::now();
    let floor = now - chrono::Duration::days(days.into());
    let mut all = Totals::default();
    let mut providers = BTreeMap::<String, Totals>::new();
    let mut models = BTreeMap::<String, Totals>::new();
    let mut daily = BTreeMap::<String, Totals>::new();
    let path = dir.join("usage-events.jsonl");
    if path.try_exists()? {
        let f = File::open(path)?;
        let size = f.metadata()?.len();
        let mut input = BufReader::with_capacity(128 * 1024, f.take(size));
        let mut buf = Vec::with_capacity(2048);
        loop {
            buf.clear();
            if (&mut input).take(1024 * 1024).read_until(b'\n', &mut buf)? == 0 {
                break;
            }
            if !buf.ends_with(b"\n") && buf.len() == 1024 * 1024 {
                input.skip_until(b'\n')?;
                continue;
            }
            let Ok(row) = serde_json::from_slice::<Value>(&buf) else {
                continue;
            };
            let (Some(provider), Some(model), Some(at)) = (
                row["provider"].as_str(),
                row["model"].as_str(),
                row["at"].as_str(),
            ) else {
                continue;
            };
            let Ok(t) = chrono::DateTime::parse_from_rfc3339(at) else {
                continue;
            };
            if t < floor || t > now || provider.len() > 256 || model.len() > 512 {
                continue;
            }
            all.add(&row);
            providers.entry(provider.to_string()).or_default().add(&row);
            models.entry(model.to_string()).or_default().add(&row);
            daily
                .entry(t.with_timezone(&chrono::Local).date_naive().to_string())
                .or_default()
                .add(&row);
        }
    }
    Ok(json!({"days":days,"totals":all,"providers":providers,"models":models,"daily":daily}))
}
