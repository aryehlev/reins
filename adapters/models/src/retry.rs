//! Retries of failed provider requests: the policy, the backoff and the pause between attempts.
//!
//! An adapter retries a request that failed in a way a retry can fix (a rate limit, an overloaded
//! or failing server, a dropped connection) at most [`RetryPolicy::max_retries`] times, never
//! after it has emitted the first delta of a stream, and never past the call's deadline. The
//! pause before retry `n` (1-based) is `min(initial_delay_ms · 2^(n-1), max_delay_ms)`, reduced
//! by a random fraction of up to `jitter`, unless the server said how long to wait
//! (`retry-after-ms`, or `retry-after` in seconds). A server that asks for more than
//! `max_retry_after_ms` is not retried: the failure is returned at once so that the runtime's
//! fallback chain can act.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::header::HeaderMap;

/// Waits between attempts. The default, [`TokioSleeper`], uses tokio's timer; tests inject one
/// that records the pauses and returns at once.
pub trait Sleeper: Send + Sync {
    /// A future that completes after `ms` milliseconds.
    fn sleep(&self, ms: u64) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>>;
}

/// Sleeps with `tokio::time::sleep`.
#[derive(Clone, Copy, Debug, Default)]
pub struct TokioSleeper;

impl Sleeper for TokioSleeper {
    fn sleep(&self, ms: u64) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
        Box::pin(tokio::time::sleep(Duration::from_millis(ms)))
    }
}

/// How an adapter retries.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RetryPolicy {
    /// Retries after the first attempt. Default 2. The option `max_retries` of a model binding
    /// overrides it per call.
    pub max_retries: u32,
    /// Pause before the first retry, in milliseconds. Default 500.
    pub initial_delay_ms: u64,
    /// Upper bound of the computed pause, in milliseconds. Default 8000.
    pub max_delay_ms: u64,
    /// The computed pause is reduced by a random fraction of up to this much (0 to 1). Default
    /// 0.25. A pause the server asked for is never shortened.
    pub jitter: f64,
    /// The longest pause a server may ask for; a longer `retry-after` ends the retries.
    /// Default 60000.
    pub max_retry_after_ms: u64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: 2,
            initial_delay_ms: 500,
            max_delay_ms: 8_000,
            jitter: 0.25,
            max_retry_after_ms: 60_000,
        }
    }
}

/// The most retries an option may ask for.
pub const MAX_RETRIES_LIMIT: u32 = 10;

impl RetryPolicy {
    /// The computed pause before retry number `retry` (1 for the first retry), with jitter.
    pub fn backoff_ms(&self, retry: u32) -> u64 {
        let exponent = retry.saturating_sub(1).min(32);
        let base = self
            .initial_delay_ms
            .saturating_mul(1u64 << exponent)
            .min(self.max_delay_ms);
        let jitter = self.jitter.clamp(0.0, 1.0);
        if jitter == 0.0 {
            return base;
        }
        let reduction = (base as f64 * jitter * random_unit()).floor() as u64;
        base - reduction.min(base)
    }
}

/// What the response headers say about retrying.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RetryHints {
    /// How long the server asked the client to wait, in milliseconds.
    pub retry_after_ms: Option<u64>,
    /// `x-should-retry`: the server's own verdict, which overrides the status.
    pub should_retry: Option<bool>,
}

impl RetryHints {
    /// Read `retry-after-ms`, `retry-after` (seconds, possibly fractional; an HTTP date is
    /// ignored) and `x-should-retry`.
    pub fn from_headers(headers: &HeaderMap) -> Self {
        let text = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
        let retry_after_ms = text("retry-after-ms")
            .and_then(|value| value.trim().parse::<f64>().ok())
            .or_else(|| {
                text("retry-after")
                    .and_then(|value| value.trim().parse::<f64>().ok())
                    .map(|seconds| seconds * 1000.0)
            })
            .filter(|ms| ms.is_finite() && *ms >= 0.0)
            .map(|ms| ms.ceil() as u64);
        let should_retry = match text("x-should-retry").map(str::trim) {
            Some("true") => Some(true),
            Some("false") => Some(false),
            _ => None,
        };
        Self {
            retry_after_ms,
            should_retry,
        }
    }
}

/// A number in [0, 1) from a SplitMix64 sequence seeded by the time and a process-wide counter.
/// Jitter only spreads retries; it needs no cryptographic quality.
fn random_unit() -> f64 {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() as u64)
        .unwrap_or(0);
    let mut z = nanos.wrapping_add(
        COUNTER
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_mul(0x9E37_79B9_7F4A_7C15),
    );
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    (z >> 11) as f64 / (1u64 << 53) as f64
}

#[cfg(test)]
mod tests {
    use reqwest::header::HeaderValue;

    use super::*;

    #[test]
    fn backoff_doubles_up_to_the_maximum() {
        let policy = RetryPolicy {
            jitter: 0.0,
            ..RetryPolicy::default()
        };
        let pauses: Vec<u64> = (1..=6).map(|retry| policy.backoff_ms(retry)).collect();
        assert_eq!(pauses, vec![500, 1000, 2000, 4000, 8000, 8000]);
        assert_eq!(policy.backoff_ms(200), 8000);
    }

    #[test]
    fn jitter_only_shortens() {
        let policy = RetryPolicy::default();
        for _ in 0..1000 {
            let pause = policy.backoff_ms(2);
            assert!((750..=1000).contains(&pause), "{pause}");
        }
        for _ in 0..1000 {
            let unit = random_unit();
            assert!((0.0..1.0).contains(&unit));
        }
    }

    #[test]
    fn hints_from_headers() {
        let mut headers = HeaderMap::new();
        assert_eq!(RetryHints::from_headers(&headers), RetryHints::default());
        headers.insert("retry-after", HeaderValue::from_static("2.5"));
        assert_eq!(
            RetryHints::from_headers(&headers).retry_after_ms,
            Some(2500)
        );
        headers.insert("retry-after-ms", HeaderValue::from_static("120"));
        headers.insert("x-should-retry", HeaderValue::from_static("false"));
        assert_eq!(
            RetryHints::from_headers(&headers),
            RetryHints {
                retry_after_ms: Some(120),
                should_retry: Some(false)
            }
        );
        let mut headers = HeaderMap::new();
        headers.insert(
            "retry-after",
            HeaderValue::from_static("Wed, 21 Oct 2026 07:28:00 GMT"),
        );
        headers.insert("x-should-retry", HeaderValue::from_static("true"));
        assert_eq!(
            RetryHints::from_headers(&headers),
            RetryHints {
                retry_after_ms: None,
                should_retry: Some(true)
            }
        );
        headers.insert("retry-after", HeaderValue::from_static("-3"));
        assert_eq!(RetryHints::from_headers(&headers).retry_after_ms, None);
    }
}
