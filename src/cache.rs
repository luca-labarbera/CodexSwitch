//! Bounded memory only. Store captions, never input image bytes. Scope entries
//! to the client conversation, selected vision engine and credentials.
use axum::http::HeaderMap;
use sha2::{Digest, Sha256};
use std::{
    collections::VecDeque,
    sync::Mutex,
    time::{Duration, Instant},
};
type Key = [u8; 32];
#[derive(Default)]
pub struct Captions(Mutex<VecDeque<(Key, Instant, String)>>);
pub fn key(h: &HeaderMap, config: &serde_json::Value, image: Key) -> Option<Key> {
    let session = ["thread-id", "session_id", "session-id"]
        .iter()
        .find_map(|k| h.get(*k).filter(|v| !v.is_empty()))?;
    let mut hash = Sha256::new();
    for part in [
        Some(session),
        h.get("chatgpt-account-id"),
        h.get("authorization"),
    ]
    .into_iter()
    .flatten()
    {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part.as_bytes())
    }
    hash.update(config.to_string());
    hash.update(image);
    Some(hash.finalize().into())
}
impl Captions {
    pub fn get(&self, key: Key) -> Option<String> {
        let mut q = self.0.lock().ok()?;
        q.retain(|(_, t, _)| t.elapsed() < Duration::from_secs(600));
        q.iter().find(|r| r.0 == key).map(|r| r.2.clone())
    }
    pub fn put(&self, key: Key, caption: &str) {
        if let Ok(mut q) = self.0.lock() {
            q.retain(|r| r.0 != key);
            if q.len() >= 32 {
                q.pop_front();
            }
            q.push_back((key, Instant::now(), caption.into()));
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn no_cross_thread_hits() {
        let cache = Captions::default();
        let mut h = HeaderMap::new();
        let conf = serde_json::json!({"engine":"local"});
        assert!(key(&h, &conf, [0; 32]).is_none());
        h.insert("thread-id", "one".parse().unwrap());
        let id = key(&h, &conf, [0; 32]).unwrap();
        cache.put(id, "caption");
        assert_eq!(cache.get(id).unwrap(), "caption");
        h.insert("thread-id", "two".parse().unwrap());
        assert!(cache.get(key(&h, &conf, [0; 32]).unwrap()).is_none());
        for n in 0..40 {
            cache.put([n; 32], "test");
        }
        assert_eq!(cache.0.lock().unwrap().len(), 32);
        assert!(cache.get(id).is_none());
    }
}
