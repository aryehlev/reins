//! The tool calls in flight, by run.
//!
//! A run that is given up here, because the store failed, say, tells its call to stop and does
//! not wait for it: the call has [`STOP_GRACE_MS`](super::driver::STOP_GRACE_MS) to wind down, and
//! its effect may still land in that time. The run can be active again before that. Its recovery
//! would ask the tool whether the effect happened, be told that it did not, and execute the call a
//! second time. So the recovery here first waits until the call has ended, and a shutdown waits
//! for it before it gives up the lease, which lets another engine recover the run.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reins_protocol::ident::RunId;
use tokio::sync::Notify;
use tokio::time::Instant;

use super::driver::STOP_GRACE_MS;
use super::lock;

/// Until when, in real time, to wait for calls that were told to stop: longer than such a call
/// may take before its task is aborted. Only one that never yields goes on after that.
pub(crate) fn deadline() -> Instant {
    Instant::now() + Duration::from_millis(2 * STOP_GRACE_MS)
}

/// The calls in flight.
#[derive(Default)]
pub(crate) struct Calls {
    runs: Mutex<HashMap<RunId, usize>>,
    /// The last call of a run ended.
    ended: Notify,
}

/// A call in flight, until it is dropped. The task that executes the call owns it.
pub(crate) struct InFlight {
    calls: Arc<Calls>,
    run: RunId,
}

impl Calls {
    /// A call of `run` begins. To be called before the token of the run is looked at: either the
    /// call is counted when an eviction cancels the token, or it is never executed.
    pub(crate) fn begin(self: &Arc<Self>, run: &RunId) -> InFlight {
        *lock(&self.runs).entry(run.clone()).or_default() += 1;
        InFlight {
            calls: self.clone(),
            run: run.clone(),
        }
    }

    /// Whether no call of `run` is in flight any more, at `deadline` at the latest.
    pub(crate) async fn ended_by(&self, run: &RunId, deadline: Instant) -> bool {
        tokio::time::timeout_at(deadline, self.ended(run))
            .await
            .is_ok()
    }

    /// Wait until no call of `run` is in flight.
    async fn ended(&self, run: &RunId) {
        loop {
            // Made before the look: a call that ends in between wakes it.
            let ended = self.ended.notified();
            if !lock(&self.runs).contains_key(run) {
                return;
            }
            ended.await;
        }
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        let mut runs = lock(&self.calls.runs);
        if let Some(count) = runs.get_mut(&self.run) {
            *count -= 1;
            if *count == 0 {
                runs.remove(&self.run);
                self.calls.ended.notify_waiters();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_wait_ends_with_the_last_call_of_the_run() {
        let calls = Arc::new(Calls::default());
        let [run, other]: [RunId; 2] = ["run_1", "run_2"].map(|run| run.parse().unwrap());
        calls.ended(&run).await;
        let (first, second, others) = (calls.begin(&run), calls.begin(&run), calls.begin(&other));
        let waiting = tokio::spawn({
            let (calls, run) = (calls.clone(), run.clone());
            async move { calls.ended(&run).await }
        });
        drop(first);
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(!waiting.is_finished());
        assert!(!calls.ended_by(&run, Instant::now()).await);
        drop(second);
        waiting.await.unwrap();
        assert!(calls.ended_by(&run, Instant::now()).await);
        assert_eq!(lock(&calls.runs).len(), 1);
        drop(others);
        assert!(lock(&calls.runs).is_empty());
    }
}
