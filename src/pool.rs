//! Candidate ordering is pure. Only cursors, opaque session bindings and
//! short-lived cooldowns are retained between requests, never access tokens.
use crate::bridge::text;
use axum::http::HeaderMap;
use serde_json::Value as V;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct Pool(Mutex<Runtime>);
#[derive(Default)]
struct Runtime {
    cursor: Option<usize>,
    clock: u64,
    sticky: HashMap<[u8; 32], Binding>,
    blocked: HashMap<String, Instant>,
}
struct Binding {
    id: String,
    turns: u64,
    stamp: u64,
}
pub(crate) fn valid_id(id: &str) -> bool {
    id.strip_prefix("acct_").is_some_and(|s| {
        (8..=80).contains(&s.len())
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
    })
}
fn remaining(account: &V) -> Option<f64> {
    account["quota"]["windows"]
        .as_array()?
        .iter()
        .take(16)
        .filter_map(|w| {
            let limit = w["limit"].as_f64()?;
            let left = w["remaining"].as_f64()?;
            (limit > 0.).then_some(left / limit)
        })
        .reduce(f64::min)
}
fn eligible(a: &V, policy: &V, id: &str) -> bool {
    valid_id(id)
        && a["state"] == "active"
        && a["paused"] != true
        && !policy["pausedAccountIds"]
            .as_array()
            .is_some_and(|x| x.iter().any(|e| e == id))
        && !matches!(text(&a["health"]["state"]), "reauth-required" | "failed")
        && !chrono::DateTime::parse_from_rfc3339(text(&a["health"]["cooldownUntil"]))
            .is_ok_and(|t| t > chrono::Utc::now())
        && remaining(a).is_none_or(|v| v > 0.)
}
fn affinity(h: &HeaderMap) -> Option<[u8; 32]> {
    ["session_id", "session-id", "thread-id"]
        .iter()
        .find_map(|k| {
            h.get(*k)
                .and_then(|v| v.to_str().ok())
                .filter(|s| !s.is_empty() && s.len() <= 256)
        })
        .map(|s| Sha256::digest(s).into())
}
impl Pool {
    pub fn select<T>(
        &self,
        state: &V,
        pin: Option<&str>,
        headers: &HeaderMap,
        mut load: impl FnMut(&str) -> Option<T>,
    ) -> Option<(String, T)> {
        let p = &state["policy"];
        if pin.is_none() && p["enabled"] != true {
            return None;
        }
        let selected = p["selectedAccountId"].as_str();
        // Only explicit pool mode can choose another login.
        let forced = match pin {
            Some(id) => Some(id),
            None if p["mode"] == "pool" => None,
            None => Some(selected?),
        };
        let order = |id: &str| {
            p["priorityOrder"]
                .as_array()
                .and_then(|a| a.iter().position(|v| v == id))
                .unwrap_or(usize::MAX)
        };
        let mut ids = state["accounts"]
            .as_object()?
            .iter()
            .filter(|(id, a)| forced.is_none_or(|s| id.as_str() == s) && eligible(a, p, id))
            .map(|(id, _)| id.as_str())
            .take(64)
            .collect::<Vec<_>>();
        let mut runtime = self.0.lock().ok()?;
        runtime.blocked.retain(|_, until| *until > Instant::now());
        // Cooldowns steer rotation. A pinned account has no alternative to rotate to.
        if forced.is_none() {
            ids.retain(|id| !runtime.blocked.contains_key(*id));
        }
        let threshold = p["autoSwitchThreshold"].as_f64().unwrap_or(0.1);
        let ratio = |id: &str| remaining(&state["accounts"][id]);
        let priority = |id: &str| state["accounts"][id]["priority"].as_i64().unwrap_or(0);
        ids.sort_by_key(|id| (order(id), std::cmp::Reverse(priority(id)), *id));
        let key = affinity(headers);
        let sticky = p["sticky"] != false;
        let limit = p["stickyLimit"].as_u64().unwrap_or(50);
        let bound = key
            .and_then(|k| runtime.sticky.get(&k))
            .filter(|b| sticky && b.turns < limit)
            .map(|b| (b.id.clone(), b.turns));
        let mut cursor = runtime
            .cursor
            .unwrap_or(state["roundRobinCursor"].as_u64().unwrap_or(0) as usize);
        let strategy = text(&p["strategy"]);
        if ids.is_empty() {
            return None;
        }
        match strategy {
            "round-robin" => {
                cursor %= ids.len();
                ids.rotate_left(cursor);
            }
            "fill-first" => ids.sort_by_key(|id| ratio(id).is_some_and(|n| n <= threshold)),
            _ => ids.sort_by(|a, b| {
                let rank = |id: &str| {
                    let v = ratio(id);
                    (v.is_none_or(|n| n > threshold), v.unwrap_or(-1.))
                };
                let x = rank(a);
                let y = rank(b);
                y.0.cmp(&x.0).then(y.1.total_cmp(&x.1))
            }),
        }
        if let Some((id, _)) = &bound {
            ids.sort_by_key(|x| *x != id)
        }
        // Keep the foreground account as the last resort in pool mode.
        if forced.is_none() && p["mode"] == "pool" {
            ids.sort_by_key(|id| Some(*id) == selected)
        }
        let count = ids.len();
        for id in ids {
            let Some(token) = load(id) else { continue };
            let turns = bound
                .as_ref()
                .filter(|(s, _)| s == id)
                .map_or(0, |(_, n)| *n);
            if strategy == "round-robin" && turns == 0 {
                runtime.cursor = Some((cursor + 1) % count)
            }
            if sticky && let Some(k) = key {
                if runtime.sticky.len() >= 2048
                    && let Some(old) = runtime
                        .sticky
                        .iter()
                        .min_by_key(|(_, b)| b.stamp)
                        .map(|(k, _)| *k)
                {
                    runtime.sticky.remove(&old);
                }
                runtime.clock = runtime.clock.wrapping_add(1);
                let stamp = runtime.clock;
                runtime.sticky.insert(
                    k,
                    Binding {
                        id: id.into(),
                        turns: turns + 1,
                        stamp,
                    },
                );
            }
            return Some((id.into(), token));
        }
        None
    }
    pub fn observe(&self, id: &str, status: u16, headers: &HeaderMap) {
        if !matches!(status, 401 | 403 | 429 | 503) {
            return;
        }
        let delay = headers
            .get("retry-after")
            .and_then(|s| s.to_str().ok()?.parse::<u64>().ok())
            .unwrap_or(if status == 429 { 60 } else { 15 })
            .clamp(1, 300);
        if let Ok(mut r) = self.0.lock() {
            r.blocked
                .insert(id.into(), Instant::now() + Duration::from_secs(delay));
        }
    }
}
