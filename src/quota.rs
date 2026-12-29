//! Window choice for display only. Provider selection still checks all limits.
use axum::http::HeaderMap;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::Path;

pub type Scope = [u8; 32];
pub fn scope(provider: &str, account: &[u8]) -> Scope {
    Sha256::new()
        .chain_update(provider)
        .chain_update([0])
        .chain_update(account)
        .finalize()
        .into()
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Period {
    FiveHours,
    Week,
    Month,
}
impl Period {
    fn minutes(n: u64) -> Option<Self> {
        match n {
            300 => Some(Self::FiveHours),
            10080 => Some(Self::Week),
            40320..=44640 => Some(Self::Month),
            _ => None,
        }
    }
    fn named(key: &str) -> Option<Self> {
        match key.to_ascii_lowercase().as_str() {
            "5h" | "five_hour" | "five_hours" => Some(Self::FiveHours),
            "weekly" | "week" | "7d" => Some(Self::Week),
            "monthly" | "month" | "30d" => Some(Self::Month),
            _ => None,
        }
    }
    fn label(self) -> &'static str {
        match self {
            Self::FiveHours => "5h",
            Self::Week => "weekly",
            Self::Month => "monthly",
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq)]
struct Sample {
    left: u8,
    until: i64,
}
#[derive(Clone, Copy, Default, Debug)]
pub struct Windows([Option<Sample>; 3]);
fn timestamp(v: &Value) -> Option<i64> {
    if let Some(n) = v.as_i64() {
        return Some(if n > 10_000_000_000 { n / 1000 } else { n });
    }
    let s = v.as_str()?;
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|t| t.timestamp())
        .or_else(|| s.parse().ok())
}
fn now() -> i64 {
    chrono::Utc::now().timestamp()
}
impl Windows {
    fn add(&mut self, period: Period, left: f64, until: Option<i64>) {
        let at = now();
        let until = until.unwrap_or(at + 900);
        if !(0.0..=100.).contains(&left) || until <= at {
            return;
        }
        self.0[period as usize] = Some(Sample {
            left: left.round() as u8,
            until: until.min(at + 86400),
        });
    }
    pub fn best(self) -> Option<(u8, &'static str, i64)> {
        let at = now();
        [Period::FiveHours, Period::Week, Period::Month]
            .into_iter()
            .find_map(|p| {
                self.0[p as usize]
                    .filter(|s| s.until > at)
                    .map(|s| (s.left, p.label(), s.until))
            })
    }
    pub fn merge(&mut self, new: Self) {
        for (old, v) in self.0.iter_mut().zip(new.0) {
            if v.is_some() {
                *old = v
            }
        }
    }
}
fn window_duration(w: &Value, name: &str) -> Option<Period> {
    let mins = w["windowDurationMins"]
        .as_u64()
        .or(w["window_minutes"].as_u64())
        .or(w["window_duration_mins"].as_u64())
        .or_else(|| w["limit_window_seconds"].as_u64().map(|v| v / 60));
    match mins {
        Some(v) => Period::minutes(v),
        None => Period::named(name),
    }
}
pub(crate) fn current_windows(q: &Value) -> impl Iterator<Item = &Value> {
    let at = now();
    let fresh = timestamp(&q["nextRefreshAt"]).is_none_or(|t| t > at);
    q["windows"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(move |w| {
            fresh
                && timestamp(&w["observedAt"]).is_none_or(|t| t >= at - 86400)
                && timestamp(&w["resetAt"]).is_none_or(|t| t > at)
        })
}
pub fn stored(q: &Value) -> Windows {
    let mut result = Windows::default();
    for w in current_windows(q) {
        let Some(period) = window_duration(w, w["name"].as_str().unwrap_or_default()) else {
            continue;
        };
        if let (Some(left), Some(limit)) = (w["remaining"].as_f64(), w["limit"].as_f64())
            && limit > 0.
        {
            result.add(period, 100. * left / limit, timestamp(&w["resetAt"]));
        }
    }
    result
}
pub fn cached(dir: &Path, id: &str) -> Windows {
    crate::catalog::read(&dir.join("chatgpt-account-pool.json"))
        .map(|v| stored(&v["accounts"][id]["quota"]))
        .unwrap_or_default()
}
pub fn headers(h: &HeaderMap) -> Windows {
    let mut result = Windows::default();
    for key in [
        "primary",
        "secondary",
        "tertiary",
        "5h",
        "weekly",
        "monthly",
    ] {
        let get = |field: &str| h.get(format!("x-codex-{key}-{field}"))?.to_str().ok();
        let Some(used) = get("used-percent").and_then(|v| v.parse::<f64>().ok()) else {
            continue;
        };
        let period = match get("window-minutes") {
            Some(v) => v.parse().ok().and_then(Period::minutes),
            None => Period::named(key),
        };
        let Some(period) = period else { continue };
        let reset = get("reset-at").and_then(|v| v.parse().ok()).or_else(|| {
            get("reset-after-seconds")?
                .parse::<i64>()
                .ok()?
                .checked_add(now())
        });
        result.add(period, 100. - used, reset)
    }
    result
}
pub fn event(v: &Value) -> Windows {
    let mut result = Windows::default();
    let Some(limits) = v.get("rate_limits").or_else(|| v.get("rate_limit")) else {
        return result;
    };
    for key in [
        "primary",
        "secondary",
        "tertiary",
        "5h",
        "weekly",
        "monthly",
        "primary_window",
        "secondary_window",
    ] {
        let w = &limits[key];
        if let Some(period) = window_duration(w, key)
            && let Some(used) = w["used_percent"].as_f64()
        {
            let reset = timestamp(&w["resets_at"])
                .or_else(|| timestamp(&w["reset_at"]))
                .or_else(|| w["reset_after_seconds"].as_i64()?.checked_add(now()));
            result.add(period, 100. - used, reset)
        }
    }
    result
}
pub fn display(row: &Value) -> Option<u64> {
    if row["quotaUntil"].as_i64().is_some_and(|t| t <= now()) {
        return None;
    }
    row["remaining"].as_u64()
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn priority_is_duration_not_position_or_lowest_percentage() {
        let mut h = HeaderMap::new();
        for (key, n, used) in [
            ("primary", 10080, 85),
            ("secondary", 300, 20),
            ("tertiary", 43200, 99),
        ] {
            h.insert(
                format!("x-codex-{key}-window-minutes")
                    .parse::<axum::http::HeaderName>()
                    .unwrap(),
                n.to_string().parse().unwrap(),
            );
            h.insert(
                format!("x-codex-{key}-used-percent")
                    .parse::<axum::http::HeaderName>()
                    .unwrap(),
                used.to_string().parse().unwrap(),
            );
        }
        assert_eq!(headers(&h).best().unwrap().0, 80);
        h.insert("x-codex-secondary-used-percent", "100".parse().unwrap());
        assert_eq!(headers(&h).best().unwrap().0, 0);
        h.insert("x-codex-secondary-window-minutes", "0".parse().unwrap());
        assert_eq!(headers(&h).best().unwrap().0, 15);
        h.insert("x-codex-primary-used-percent", "nan".parse().unwrap());
        assert_eq!(headers(&h).best().unwrap().0, 1);
    }
    #[test]
    fn stored_and_streamed_limits_follow_the_same_order() {
        let q = json!({"windows":[{"name":"monthly","remaining":2,"limit":100},{"windowDurationMins":10080,"remaining":74,"limit":100},{"windowDurationMins":300,"remaining":91,"limit":100,"resetAt":now()-1}]});
        assert_eq!(stored(&q).best().unwrap().0, 74);
        let mut limits = event(
            &json!({"rate_limits":{"primary":{"window_minutes":300,"used_percent":6},"secondary":{"window_minutes":10080,"used_percent":27}}}),
        );
        limits.merge(event(
            &json!({"rate_limit":{"monthly":{"used_percent":99}}}),
        ));
        assert_eq!(limits.best().unwrap().0, 94);
        assert!(
            stored(&json!({"windows":q["windows"],"nextRefreshAt":now()-2}))
                .best()
                .is_none()
        );
    }
}
