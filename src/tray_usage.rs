//! Index the last month off the main thread. Menu opens read only the new tail.
use chrono::{Local, NaiveDate};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Default, Copy, Clone, Debug, PartialEq)]
pub struct Total {
    pub requests: u64,
    pub tokens: u64,
    input: u64,
    output: u64,
    cached: u64,
}
impl Total {
    pub fn add(&mut self, other: Self) {
        self.requests = self.requests.saturating_add(other.requests);
        self.input = self.input.saturating_add(other.input);
        self.output = self.output.saturating_add(other.output);
        self.cached = self.cached.saturating_add(other.cached);
        self.tokens = self.tokens.saturating_add(other.tokens)
    }
    pub fn line(&self) -> String {
        let noun = if self.requests == 1 {
            "richiesta"
        } else {
            "richieste"
        };
        format!(
            "{} token  ·  {} {noun}",
            compact(self.tokens),
            compact(self.requests)
        )
    }
}
pub fn compact(n: u64) -> String {
    let (div, unit) = match n {
        0..=999 => return n.to_string(),
        1000..=999999 => (1000., "k"),
        1000000..=999999999 => (1e6, "M"),
        _ => (1e9, "mld"),
    };
    let scaled = n as f64 / div;
    let number = if scaled >= 100. {
        format!("{scaled:.0}")
    } else {
        format!("{scaled:.1}")
            .trim_end_matches(".0")
            .replace('.', ",")
    };
    format!("{number} {unit}")
}
#[derive(Default)]
pub struct Summary {
    pub providers: BTreeMap<String, Total>,
    pub today: Total,
    pub week: Total,
    pub month: Total,
    pub models: Vec<(String, Total)>,
    pub latest: Option<(String, String)>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Event<'a> {
    at: &'a str,
    model: &'a str,
    provider: &'a str,
    total_tokens: Option<u64>,
    cached_input_tokens: Option<u64>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
}
#[derive(Default)]
struct Index {
    pos: u64,
    recent: std::collections::VecDeque<(i64, String, Total)>,
    inode: u64,
    days: BTreeMap<NaiveDate, BTreeMap<(String, String), Total>>,
    latest: Option<(String, String)>,
}
impl Index {
    fn read(&mut self, path: &Path, today: NaiveDate) -> std::io::Result<()> {
        let mut file = match std::fs::File::open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                *self = Self::default();
                return Ok(());
            }
            Err(e) => return Err(e),
        };
        let meta = file.metadata()?;
        #[cfg(unix)]
        let inode = {
            use std::os::unix::fs::MetadataExt;
            meta.ino()
        };
        #[cfg(not(unix))]
        let inode = 0;
        if inode != self.inode || self.pos > meta.len() {
            *self = Self {
                inode,
                ..Default::default()
            }
        }
        let floor = today - chrono::Days::new(89);
        let cutoff = Local::now().timestamp() - 86400;
        self.recent.retain(|(t, _, _)| *t >= cutoff);
        self.days.retain(|d, _| *d >= floor);
        if meta.len() == self.pos {
            return Ok(());
        }
        file.seek(SeekFrom::Start(self.pos))?;
        let mut reader = BufReader::new(file.take(meta.len() - self.pos));
        let mut buf = Vec::with_capacity(1024);
        loop {
            buf.clear();
            if (&mut reader)
                .take(1024 * 1024)
                .read_until(b'\n', &mut buf)?
                == 0
            {
                break;
            }
            if !buf.ends_with(b"\n") {
                if buf.len() == 1024 * 1024 {
                    self.pos += buf.len() as u64 + reader.skip_until(b'\n')? as u64;
                    continue;
                }
                break;
            }
            self.pos += buf.len() as u64;
            let Ok(v) = serde_json::from_slice::<Event>(&buf) else {
                continue;
            };
            if v.model.len() > 512 || v.provider.len() > 128 {
                continue;
            }
            let Ok(t) = chrono::DateTime::parse_from_rfc3339(v.at) else {
                continue;
            };
            let date = t.with_timezone(&Local).date_naive();
            if date < floor || date > today {
                continue;
            }
            let tokens = v.total_tokens.unwrap_or_else(|| {
                v.input_tokens
                    .unwrap_or_default()
                    .saturating_add(v.output_tokens.unwrap_or_default())
            });
            let total = Total {
                requests: 1,
                tokens,
                input: v.input_tokens.unwrap_or_default(),
                output: v.output_tokens.unwrap_or_default(),
                cached: v.cached_input_tokens.unwrap_or_default(),
            };
            self.days
                .entry(date)
                .or_default()
                .entry((v.provider.into(), v.model.into()))
                .or_default()
                .add(total);
            if t.timestamp() >= cutoff {
                self.recent
                    .push_back((t.timestamp(), v.provider.into(), total));
            }
            if self
                .latest
                .as_ref()
                .is_none_or(|(p, m)| p != v.provider || m != v.model)
            {
                self.latest = Some((v.provider.to_string(), v.model.to_string()))
            }
        }
        Ok(())
    }
    fn summarize(&self, today: NaiveDate) -> Summary {
        let mut result = Summary {
            latest: self.latest.clone(),
            ..Default::default()
        };
        let mut models = BTreeMap::<String, Total>::new();
        for (date, day) in &self.days {
            let age = (today - *date).num_days();
            if !(0..30).contains(&age) {
                continue;
            }
            for ((provider, name), t) in day {
                if age == 0 {
                    result
                        .providers
                        .entry(provider.clone())
                        .or_default()
                        .add(*t);
                    result.today.add(*t)
                }
                if age < 7 {
                    result.week.add(*t);
                    models.entry(name.clone()).or_default().add(*t)
                }
                result.month.add(*t);
            }
        }
        result.models = models.into_iter().collect();
        result
            .models
            .sort_by_key(|(_, t)| std::cmp::Reverse(t.requests));
        result.models.truncate(3);
        result
    }
}
pub struct Cache {
    path: PathBuf,
    index: Arc<Mutex<Option<Index>>>,
}
impl Cache {
    pub fn start(dir: &Path) -> Self {
        let path = dir.join("usage-events.jsonl");
        let index = Arc::new(Mutex::new(None));
        let shared = index.clone();
        let file = path.clone();
        std::thread::spawn(move || {
            let mut guard = shared.lock().unwrap();
            let state = guard.get_or_insert_with(Index::default);
            let _ = state.read(&file, Local::now().date_naive());
        });
        Self { path, index }
    }
    pub fn dashboard(&self, c: &crate::catalog::Catalog) -> anyhow::Result<serde_json::Value> {
        use serde_json::json;
        let mut guard = self.index.lock().unwrap();
        let state = guard.get_or_insert_with(Index::default);
        state.read(&self.path, Local::now().date_naive())?;
        #[derive(Default)]
        struct Row {
            sum: Total,
            recent: Total,
            days: BTreeMap<NaiveDate, Total>,
            models: BTreeMap<String, Total>,
        }
        let mut rows = BTreeMap::<String, Row>::new();
        for p in &c.enabled {
            rows.entry(p.clone()).or_default();
        }
        for (day, items) in &state.days {
            for ((p, m), t) in items {
                let r = rows.entry(c.family(p).into()).or_default();
                r.sum.add(*t);
                r.days.entry(*day).or_default().add(*t);
                r.models.entry(m.clone()).or_default().add(*t);
            }
        }
        for (_, p, t) in &state.recent {
            rows.entry(c.family(p).into()).or_default().recent.add(*t);
        }
        drop(guard);
        let providers=rows.into_iter().map(|(id,r)|{
          let days=r.days.into_iter().map(|(d,t)|json!({"startDate":d.to_string(),"requests":t.requests,"tokens":t.tokens,"inputTokens":t.input,"outputTokens":t.output,"cachedInputTokens":t.cached})).collect::<Vec<_>>();
          let models=r.models.into_iter().map(|(m,t)|json!({"slug":m,"displayName":c.name(&m),"requests":t.requests,"totalTokens":t.tokens,"inputTokens":t.input,"outputTokens":t.output})).collect::<Vec<_>>();
          json!({"id":id,"displayName":c.provider_name(&id),"requests":r.sum.requests,"totalTokens":r.sum.tokens,"inputTokens":r.sum.input,"outputTokens":r.sum.output,"cachedInputTokens":r.sum.cached,"last24hTokens":r.recent.tokens,"last24hRequests":r.recent.requests,"last24hInputTokens":r.recent.input,"last24hOutputTokens":r.recent.output,"last24hCachedInputTokens":r.recent.cached,"dailyUsageBuckets":days,"models":models})
        }).collect::<Vec<_>>();
        Ok(json!({"providers":providers,"fetchedAt":Local::now().to_rfc3339()}))
    }
    pub fn get(&self) -> Option<Summary> {
        let mut guard = self.index.try_lock().ok()?;
        let state = guard.as_mut()?;
        let today = Local::now().date_naive();
        state.read(&self.path, today).ok()?;
        Some(state.summarize(today))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn usage_menu_handles_days_partial_append_and_rotation() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("usage-events.jsonl");
        let now = Local::now();
        let day = now.date_naive();
        let row = |age: u64| {
            serde_json::json!({"at":(now-chrono::Days::new(age)).to_rfc3339(),"model":"sample","provider":"mock","inputTokens":100,"outputTokens":5}).to_string()
        };
        let data = [0, 1, 6, 7, 29, 30].map(row).join("\n") + "\n";
        let mut state = Index::default();
        std::fs::write(&path, format!("{data}{}", row(0))).unwrap();
        state.read(&path, day).unwrap();
        let s = state.summarize(day);
        assert_eq!(
            (s.today.requests, s.week.requests, s.month.requests),
            (1, 3, 5)
        );
        use std::io::Write;
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"\n")
            .unwrap();
        for _ in 0..2 {
            state.read(&path, day).unwrap();
        }
        let s = state.summarize(day);
        assert_eq!(s.today.tokens, 210);
        assert_eq!(s.models[0].1.requests, 4);
        std::fs::write(&path, "").unwrap();
        state.read(&path, day).unwrap();
        assert_eq!(state.summarize(day).month.requests, 0);
        assert_eq!(compact(1250000), "1,2 M");
        assert_eq!(
            Total {
                requests: 1,
                tokens: 22,
                ..Default::default()
            }
            .line(),
            "22 token  ·  1 richiesta"
        );
    }
}
