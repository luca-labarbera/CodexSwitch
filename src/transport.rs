use axum::{body::Body, http::StatusCode};
use bytes::{Bytes, BytesMut};
use futures_util::StreamExt;
use reqwest::{RequestBuilder, Response};
use std::{sync::Arc, time::Duration};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

const BLOCK: usize = 64 * 1024;
// Bound work on decompressed input independently of the retained history.
const MAX_HISTORY: usize = 1024 * 1024 * 1024;
const MAX_REQUEST: usize = 256 * 1024 * 1024;
#[derive(Clone)]
pub struct Budget(Arc<Semaphore>);
impl Budget {
    pub fn new(limit: usize) -> Self {
        Self(Arc::new(Semaphore::new(limit.div_ceil(BLOCK))))
    }
    pub fn grow(&self, held: &mut Option<OwnedSemaphorePermit>, size: usize) -> bool {
        let needed = size
            .div_ceil(BLOCK)
            .saturating_sub(held.as_ref().map_or(0, OwnedSemaphorePermit::num_permits));
        if needed == 0 {
            return true;
        }
        let Ok(more) = self.0.clone().try_acquire_many_owned(needed as u32) else {
            return false;
        };
        if let Some(permit) = held {
            permit.merge(more)
        } else {
            *held = Some(more)
        }
        true
    }
    #[cfg(test)]
    pub async fn read(&self, body: Body) -> Result<(Bytes, OwnedSemaphorePermit), StatusCode> {
        self.receive(body, false).await.map(|(b, p, _)| (b, p))
    }
    pub async fn receive(
        &self,
        body: Body,
        reduce: bool,
    ) -> Result<(Bytes, OwnedSemaphorePermit, crate::image_replay::Stats), StatusCode> {
        let mut reservation = self
            .0
            .clone()
            .try_acquire_many_owned(0)
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let mut chunks = body.into_data_stream();
        let mut collected = BytesMut::new();
        let mut upload = crate::image_replay::Upload::default();
        let mut received = 0usize;
        while let Some(next) = chunks.next().await {
            let chunk = next.map_err(|_| StatusCode::BAD_REQUEST)?;
            for part in chunk.chunks(BLOCK) {
                received = received
                    .checked_add(part.len())
                    .filter(|n| *n <= MAX_HISTORY && collected.len() + part.len() <= MAX_REQUEST)
                    .ok_or(StatusCode::PAYLOAD_TOO_LARGE)?;
                let blocks = (collected.len() + part.len()).div_ceil(BLOCK);
                if blocks > reservation.num_permits() {
                    let extra = blocks - reservation.num_permits();
                    reservation.merge(
                        self.0
                            .clone()
                            .try_acquire_many_owned(extra as u32)
                            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
                    );
                }
                collected.extend_from_slice(part);
                if reduce && received > crate::image_replay::THRESHOLD {
                    upload
                        .scan(&mut collected)
                        .map_err(|_| StatusCode::BAD_REQUEST)?;
                    if (received / BLOCK).is_multiple_of(8) {
                        tokio::task::yield_now().await
                    }
                }
            }
        }
        let retained = collected.len().div_ceil(BLOCK);
        if reservation.num_permits() > retained {
            let excess = reservation.num_permits() - retained;
            let data = Bytes::copy_from_slice(&collected);
            drop(collected);
            drop(reservation.split(excess));
            return Ok((data, reservation, upload.stats));
        }
        Ok((collected.freeze(), reservation, upload.stats))
    }
}
#[derive(Clone, Copy)]
struct Retry {
    attempts: u8,
    base_ms: u64,
    budget: Duration,
}
impl Retry {
    fn configured() -> Self {
        let number = |key: &str, default: u64, max: u64| {
            if cfg!(test) {
                return default;
            }
            std::env::var(key)
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(default)
                .min(max)
        };
        Self {
            attempts: number("CODEX_ROUTER_NATIVE_RETRIES", 2, 5) as u8,
            base_ms: number("CODEX_ROUTER_NATIVE_RETRY_BACKOFF_MS", 250, 5000),
            budget: Duration::from_millis(number(
                "CODEX_ROUTER_NATIVE_RETRY_BUDGET_MS",
                18000,
                60000,
            )),
        }
    }
    fn delay(self, attempt: u8, elapsed: Duration) -> Option<Duration> {
        if attempt >= self.attempts || elapsed >= self.budget {
            return None;
        }
        let base = (self.base_ms * 3u64.pow(attempt.into())).min(5000);
        // Keep retries from parallel conversations from hitting the same edge together.
        let spread = if base == 0 {
            0
        } else {
            (uuid::Uuid::new_v4().as_u128() as u64) % (base / 5 + 1)
        };
        let delay = Duration::from_millis(base + spread);
        (elapsed + delay < self.budget).then_some(delay)
    }
}
fn transient(e: &reqwest::Error) -> bool {
    use std::error::Error;
    use std::io::ErrorKind::*;
    if e.is_builder() || e.is_redirect() || e.is_decode() || e.is_status() {
        return false;
    }
    let mut source = e.source();
    for _ in 0..8 {
        let Some(cause) = source else { break };
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            if matches!(
                io.kind(),
                ConnectionRefused
                    | ConnectionAborted
                    | ConnectionReset
                    | BrokenPipe
                    | NetworkDown
                    | NetworkUnreachable
                    | HostUnreachable
                    | AddrNotAvailable
                    | TimedOut
                    | UnexpectedEof
            ) {
                return true;
            }
            if io.kind() == InvalidData {
                return false;
            }
        }
        source = cause.source();
    }
    // Includes a temporary DNS resolution failure. Do not retry TLS errors.
    e.is_connect() && e.is_timeout()
        || e.is_connect() && format!("{e:?}").to_ascii_lowercase().contains("dns error")
}
pub async fn send(
    request: RequestBuilder,
    pieces: Vec<Bytes>,
    replayable: bool,
    retries: &mut u8,
) -> Result<Response, reqwest::Error> {
    let policy = Retry::configured();
    let started = tokio::time::Instant::now();
    let size = pieces.iter().map(Bytes::len).sum::<usize>();
    let request = request.header("content-length", size);
    loop {
        let Some(builder) = request.try_clone() else {
            return request.body(pieces.concat()).send().await;
        };
        let body = if pieces.len() == 1 {
            reqwest::Body::from(pieces[0].clone())
        } else {
            reqwest::Body::wrap_stream(futures_util::stream::iter(
                pieces.clone().into_iter().map(Ok::<_, std::io::Error>),
            ))
        };
        let result = builder.body(body).send().await;
        let reason = match &result {
            Ok(r)
                if replayable
                    && matches!(r.status().as_u16(),502..=504|520..=524)
                    && !r.headers().contains_key("retry-after") =>
            {
                r.status().as_str().to_string()
            }
            Err(e) if (replayable || e.is_connect()) && transient(e) => "connection".to_string(),
            _ => return result,
        };
        let Some(delay) = policy.delay(*retries, started.elapsed()) else {
            return result;
        };
        tokio::time::sleep(delay).await;
        if started.elapsed() >= policy.budget {
            return result;
        }
        *retries += 1;
        eprintln!(
            "Codex Switch retry={} reason={} delay_ms={}",
            retries,
            reason,
            delay.as_millis()
        );
    }
}

/// Compress exactly once before the retry loop. The native endpoint accepts
/// zstd windows up to 1 MiB. Keep incompressible bodies in their original slices.
pub async fn native_body(pieces: Vec<Bytes>) -> (Vec<Bytes>, bool) {
    let size = pieces.iter().map(Bytes::len).sum::<usize>();
    if size < 16 * 1024 {
        return (pieces, false);
    }
    let input = pieces.clone();
    let packed = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<u8>> {
        use std::io::Write;
        let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), 1)?;
        encoder.window_log(20)?;
        for part in input {
            encoder.write_all(&part)?;
        }
        encoder.finish()
    })
    .await;
    match packed {
        Ok(Ok(b)) if b.len() < size => (vec![b.into()], true),
        _ => (pieces, false),
    }
}

#[cfg(test)]
mod retry_tests {
    use super::*;
    #[test]
    fn connect_timeout_can_retry() {
        let r = Retry::configured();
        assert!(r.delay(0, Duration::from_secs(8)).is_some());
        assert!(r.delay(1, Duration::from_millis(16300)).is_some());
        assert!(r.delay(2, Duration::from_secs(1)).is_none());
        assert!(r.delay(0, Duration::from_secs(18)).is_none());
    }
}
