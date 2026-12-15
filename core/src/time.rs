//! Time, as the engine sees it.
//!
//! Everything with a meaning in the protocol is measured with a [`Clock`]: event timestamps,
//! approval and input deadlines (`expires_at`), the deadlines of decide and invoke calls, the
//! active time that `max_elapsed_ms` limits, and ownership leases. Tests inject a
//! [`ManualClock`] and advance it explicitly, so expiry and deadlines are deterministic.
//!
//! How long a *host* call such as `result` with `wait_ms` blocks is not part of the protocol's
//! semantics and is measured in real time.

use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reins_protocol::ident::Timestamp;
use tokio::sync::watch;

/// A future the engine can await without caring about its type.
pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

/// A source of time in milliseconds since the Unix epoch.
pub trait Clock: Send + Sync {
    /// The current time.
    fn now_ms(&self) -> u64;

    /// A future that completes once [`now_ms`](Clock::now_ms) is at least `deadline_ms`.
    fn sleep_until(&self, deadline_ms: u64) -> BoxFuture<()>;
}

/// The system clock and tokio timers.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis() as u64)
            .unwrap_or(0)
    }

    fn sleep_until(&self, deadline_ms: u64) -> BoxFuture<()> {
        let now = self.now_ms();
        let wait = Duration::from_millis(deadline_ms.saturating_sub(now));
        Box::pin(tokio::time::sleep(wait))
    }
}

/// A clock that moves only when told to. Sleepers wake when it is advanced past their deadline.
#[derive(Debug)]
pub struct ManualClock {
    now: Mutex<u64>,
    changed: watch::Sender<u64>,
}

impl ManualClock {
    /// A clock that stands at `start_ms`.
    pub fn new(start_ms: u64) -> Self {
        let (changed, _) = watch::channel(start_ms);
        Self {
            now: Mutex::new(start_ms),
            changed,
        }
    }

    /// A clock that stands at 2026-12-14T09:30:00Z, the moment of the specification's examples.
    pub fn at_example_time() -> Self {
        Self::new(1_797_240_600_000)
    }

    /// Move the clock forward by `ms` milliseconds.
    pub fn advance(&self, ms: u64) {
        let mut now = self
            .now
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *now += ms;
        self.changed.send_replace(*now);
    }

    /// Set the clock. It never moves backwards: an earlier time is ignored.
    pub fn set(&self, ms: u64) {
        let mut now = self
            .now
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if ms > *now {
            *now = ms;
            self.changed.send_replace(*now);
        }
    }
}

impl Clock for ManualClock {
    fn now_ms(&self) -> u64 {
        *self
            .now
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn sleep_until(&self, deadline_ms: u64) -> BoxFuture<()> {
        let mut receiver = self.changed.subscribe();
        Box::pin(async move {
            // `wait_for` checks the current value first, so a deadline in the past completes at once.
            if receiver.wait_for(|now| *now >= deadline_ms).await.is_err() {
                // The clock was dropped: time will never reach the deadline.
                std::future::pending::<()>().await;
            }
        })
    }
}

/// Format a time in milliseconds since the epoch as an RFC 3339 timestamp in UTC with
/// millisecond precision, for example `2026-12-14T09:30:00.250Z`.
pub fn timestamp(ms: u64) -> Timestamp {
    let seconds = ms / 1000;
    let millis = ms % 1000;
    let days = (seconds / 86_400) as i64;
    let in_day = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    let text = format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        in_day / 3600,
        (in_day % 3600) / 60,
        in_day % 60
    );
    Timestamp::new(text).expect("a formatted UTC time is an RFC 3339 timestamp")
}

/// Days since 1970-01-01 to a proleptic Gregorian date (Howard Hinnant's algorithm).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_are_rfc3339_utc() {
        assert_eq!(timestamp(0).as_str(), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            timestamp(1_797_240_600_250).as_str(),
            "2026-12-14T09:30:00.250Z"
        );
        assert_eq!(
            timestamp(951_782_400_000).as_str(),
            "2000-02-29T00:00:00.000Z"
        );
        assert_eq!(
            timestamp(ManualClock::at_example_time().now_ms()).as_str(),
            "2026-12-14T09:30:00.000Z"
        );
    }

    #[tokio::test]
    async fn a_manual_clock_wakes_sleepers_when_advanced() {
        let clock = std::sync::Arc::new(ManualClock::new(1_000));
        let sleeper = clock.sleep_until(1_500);
        let task = tokio::spawn(sleeper);
        tokio::task::yield_now().await;
        assert!(!task.is_finished());
        clock.advance(400);
        tokio::task::yield_now().await;
        assert!(!task.is_finished());
        clock.advance(100);
        task.await.unwrap();
        clock.sleep_until(10).await;
        clock.set(5);
        assert_eq!(clock.now_ms(), 1_500);
    }
}
