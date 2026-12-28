use crate::{
    bridge::text,
    catalog::{Catalog, read},
};
use axum::http::{HeaderMap, StatusCode};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    sync::Mutex,
    time::{Duration, Instant},
};
#[derive(Default)]
pub struct Cooldowns(Mutex<HashMap<String, Instant>>);
impl Cooldowns {
    pub fn active(&self, id: &str) -> bool {
        self.0
            .lock()
            .unwrap()
            .get(id)
            .is_some_and(|t| *t > Instant::now())
    }
    pub fn observe(&self, id: &str, delay: Option<u64>) {
        let mut map = self.0.lock().unwrap();
        match delay {
            Some(0) => {}
            Some(s) => {
                map.insert(
                    id.into(),
                    Instant::now() + Duration::from_secs(s.min(21600)),
                );
            }
            None => {
                map.remove(id);
            }
        }
    }
}
#[derive(Clone, Copy)]
pub struct Exhausted(pub u64);
pub fn classify(status: StatusCode, h: &HeaderMap, bytes: &[u8]) -> Option<Exhausted> {
    if !matches!(status.as_u16(), 402 | 429) {
        return None;
    }
    let seconds = h
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| {
            s.parse::<u64>().ok().or_else(|| {
                chrono::DateTime::parse_from_rfc2822(s)
                    .ok()
                    .map(|t| (t.timestamp() - chrono::Utc::now().timestamp()).max(0) as u64)
            })
        })
        .unwrap_or(0);
    let body = String::from_utf8_lossy(bytes).to_lowercase();
    if [
        "not entitled",
        "not included",
        "does not include",
        "upgrade your plan",
        "permission denied",
        "not authorized",
        "invalid api key",
        "plan does not support",
        "invalid tool",
        "invalid argument",
    ]
    .iter()
    .any(|s| body.contains(s))
    {
        return None;
    }
    if status.as_u16() == 402
        || seconds > 60
        || [
            "insufficient_quota",
            "insufficient balance",
            "usage limit reached",
            "out of credits",
            "credit balance is too low",
            "quota exhausted",
        ]
        .iter()
        .any(|s| body.contains(s))
    {
        Some(Exhausted(seconds))
    } else {
        None
    }
}
pub fn candidates(c: &Catalog, previous: &str, bytes: &[u8], cooldowns: &Cooldowns) -> Vec<String> {
    let path = c.dir.join("failover.json");
    let settings = if path.exists() {
        read(&path).unwrap_or_default()
    } else {
        serde_json::json!({"version":1,"enabled":true,"chain":[]})
    };
    if settings["version"] != 1 || settings["enabled"] != true {
        return vec![];
    }
    let chain = settings["chain"].as_array().cloned().unwrap_or_default();
    let named = !chain.is_empty();
    let Ok(payload) = serde_json::from_slice::<Value>(bytes) else {
        return vec![];
    };
    let input = payload["input"].as_array();
    if input
        .and_then(|items| items.last())
        .is_some_and(|t| t["type"] == "compaction_trigger")
    {
        return vec![];
    }
    let has_image = input.into_iter().flatten().any(|i| {
        ["content", "output"].iter().any(|k| {
            i[*k]
                .as_array()
                .is_some_and(|p| p.iter().any(|part| part["type"] == "input_image"))
        })
    });
    let multi = payload["tools"].as_array().into_iter().flatten().any(|t| {
        matches!(
            text(&t["name"]),
            "collaboration" | "spawn_agent" | "collaboration__spawn_agent"
        )
    });
    let picker = read(&c.dir.join("model-picker.json")).unwrap_or_default();
    let on_disk = read(&c.dir.join("provider-cooldowns.json")).unwrap_or_default();
    let hidden = picker["hidden"].as_array();
    let mut entries = vec![];
    for item in &c.listed {
        let id = text(&item["id"]);
        let index = chain.iter().position(|v| v == id);
        if named && index.is_none() || hidden.is_some_and(|a| a.iter().any(|v| v == id)) {
            continue;
        }
        let Some((family, free, local, priority)) =
            c.candidate(id, bytes.len().div_ceil(2), has_image, multi)
        else {
            continue;
        };
        if family == previous || local && !named || cooldowns.active(family) {
            continue;
        }
        if chrono::DateTime::parse_from_rfc3339(text(&on_disk[family]["until"]))
            .is_ok_and(|t| t > chrono::Utc::now())
        {
            continue;
        }
        entries.push((index, !free, priority, id, family));
    }
    entries.sort();
    let mut used = HashSet::new();
    entries
        .into_iter()
        .filter(|(_, _, _, id, f)| {
            !used.contains(*f) && c.route(id, true).is_ok() && used.insert(*f)
        })
        .take(2)
        .map(|(_, _, _, id, _)| id.to_owned())
        .collect()
}
