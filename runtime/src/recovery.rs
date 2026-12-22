//! Startup recovery (section 10.3, revision 1.4).
//!
//! With `--recover`, the runtime recovers every non-final run of the store when it starts
//! ([`Engine::recover_all`]). A run whose lease another process holds is skipped by that pass: a
//! store that can prove the owner has ended (the owner locks of SQLite) hands it over at once,
//! but where the owner's state is unknown the lease is honoured until it expires. This module
//! finishes the job: it notes each run skipped that way with the lease it found, waits until
//! that lease lapses (plus [`RETRY_MARGIN_MS`]), reads the head again, and then tries once more:
//!
//! * the same owner with a later expiry: the owner is alive and renewing, so the run is left to it;
//! * another owner: another process took the run, so it is left to that process;
//! * otherwise (no lease, or the same lease, now expired): `resume`, once.
//!
//! A run that fails with a retryable error (its workspace is locked by a process that hangs, say, or
//! the store does not answer) is tried again with growing pauses, for [`AGAIN_FOR_MS`] at most;
//! nobody else would. A run that fails for good stays in the store as it is, and the log says why.
//!
//! The work is bounded by the runs that were active at startup, in one task that stops with the
//! process.
//!
//! The same lease read gives `conflict` `run_owned` its `data.retry_after_ms` (section 8.9):
//! [`owned_hint`].

use std::sync::Arc;
use std::time::Duration;

use reins_core::engine::DEFAULT_WATCH_MS;
use reins_core::store::{Lease, Store};
use reins_core::time::Clock;
use reins_core::Engine;
use reins_protocol::ident::RunId;
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::Value;

use crate::log::Log;

/// How long after a lease's expiry the retry reads the run's head again: the engine's watch
/// interval, so that a renewal the owner committed at the last moment is seen.
pub(crate) const RETRY_MARGIN_MS: u64 = DEFAULT_WATCH_MS;

/// The pauses before a run is tried again that failed with a retryable error: they double from the
/// first to the longest, until all of them together took this long.
const AGAIN_FIRST_MS: u64 = 1_000;
const AGAIN_MAX_MS: u64 = 60_000;
const AGAIN_FOR_MS: u64 = 600_000;

/// Recover the runs of the store at startup, then retry, once each, the runs another process
/// held, when their leases lapse, and those that failed for a passing reason. Returns when every
/// retry is done.
pub(crate) async fn recover(
    engine: Arc<Engine>,
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
    log: Log,
) {
    let outcomes = match engine.recover_each().await {
        Ok(outcomes) => outcomes,
        Err(error) => {
            log.say(format_args!(
                "recovering the runs of the store failed: {}",
                error.object().message
            ));
            return;
        }
    };
    let mut resumed = Vec::new();
    let mut passing = Vec::new();
    for (run, outcome) in outcomes {
        match outcome {
            Ok(true) => resumed.push(run),
            Ok(false) => {}
            // Held by another process: see below.
            Err(error) if error.object().code == ErrorCode::Conflict => {}
            Err(error) => passing.extend(failed(&log, run, error.object())),
        }
    }
    log.say(format_args!(
        "recovered {} run(s) from the store",
        resumed.len()
    ));
    let deferred = held_elsewhere(&engine, store.as_ref(), &resumed).await;
    if !deferred.is_empty() {
        log.say(format_args!(
            "{} run(s) are held by another process; retrying when their leases lapse",
            deferred.len()
        ));
    }
    let lapsing = resume_lapsed(&engine, store.as_ref(), clock.as_ref(), &log, deferred);
    let ((), passing) = tokio::join!(resume_again(&engine, &log, passing), lapsing);
    resume_again(&engine, &log, passing).await;
}

/// Log why `run` was not recovered, and return it when that may pass.
fn failed(log: &Log, run: RunId, error: &ErrorObject) -> Option<RunId> {
    log.say(format_args!(
        "recovering the run {run} failed: {}",
        error.message
    ));
    error.is_retryable().then_some(run)
}

/// Resume `runs`, which failed for a reason that may pass, with growing pauses, until each is
/// recovered or fails for good, or it took too long.
async fn resume_again(engine: &Engine, log: &Log, mut runs: Vec<RunId>) {
    let (mut pause, mut waited) = (AGAIN_FIRST_MS, 0);
    while !runs.is_empty() && waited < AGAIN_FOR_MS {
        tokio::time::sleep(Duration::from_millis(pause)).await;
        waited += pause;
        pause = (pause * 2).min(AGAIN_MAX_MS);
        let mut passing = Vec::new();
        for run in runs {
            match engine.resume(&run).await {
                Ok(_) => log.say(format_args!("recovered the run {run} at another try")),
                Err(error) => passing.extend(failed(log, run, error.object())),
            }
        }
        runs = passing;
    }
}

/// Resume the runs another process held once their leases lapsed, unless that process renews them
/// or another one took them. Returns those that failed for a reason that may pass.
async fn resume_lapsed(
    engine: &Engine,
    store: &dyn Store,
    clock: &dyn Clock,
    log: &Log,
    deferred: Vec<(RunId, Lease)>,
) -> Vec<RunId> {
    let mut passing = Vec::new();
    for (run, lease) in deferred {
        clock
            .sleep_until(lease.expires_at_ms.saturating_add(RETRY_MARGIN_MS))
            .await;
        match store.head(&run).await {
            Ok(Some(head)) if !head.status.is_some_and(|status| status.is_final()) => {
                if let Some(current) = &head.lease {
                    if current.owner == engine.owner() {
                        continue;
                    }
                    if current.owner != lease.owner {
                        log.say(format_args!(
                            "the run {run} was taken over by another process"
                        ));
                        continue;
                    }
                    if current.expires_at_ms > lease.expires_at_ms {
                        log.say(format_args!(
                            "the process that owns the run {run} is renewing its lease; \
                             the run is left to it"
                        ));
                        continue;
                    }
                }
            }
            // Ended, deleted or unreadable meanwhile: nothing to recover.
            _ => continue,
        }
        match engine.resume(&run).await {
            Ok(_) => log.say(format_args!(
                "recovered the run {run} after its lease lapsed"
            )),
            Err(error) => passing.extend(failed(log, run, error.object())),
        }
    }
    passing
}

/// The active runs of the store that `recover_all` did not resume because another owner holds
/// their lease, each with that lease, in the order their leases lapse.
async fn held_elsewhere(
    engine: &Engine,
    store: &dyn Store,
    resumed: &[RunId],
) -> Vec<(RunId, Lease)> {
    let Ok(active) = store.active_runs().await else {
        return Vec::new();
    };
    let mut held = Vec::new();
    for run in active {
        if resumed.contains(&run) {
            continue;
        }
        if let Ok(Some(head)) = store.head(&run).await {
            if head.status.is_some_and(|status| status.is_final()) {
                continue;
            }
            if let Some(lease) = head.lease {
                if lease.owner != engine.owner() {
                    held.push((run, lease));
                }
            }
        }
    }
    held.sort_by_key(|(_, lease)| lease.expires_at_ms);
    held
}

/// `error` with `data.retry_after_ms` when it is `conflict` `run_owned` and the store shows
/// another owner's lease on `run`: the milliseconds until that lease expires, 0 when it already
/// has (section 8.9, revision 1.4). Any other error, or a lease this runtime cannot read, leaves
/// the error as it is: the member is absent when unknown.
pub(crate) async fn owned_hint(
    engine: &Engine,
    store: &dyn Store,
    clock: &dyn Clock,
    run: &RunId,
    error: ErrorObject,
) -> ErrorObject {
    if error.code != ErrorCode::Conflict
        || error.data_member("reason") != Some(&Value::from("run_owned"))
        || error.data_member("retry_after_ms").is_some()
    {
        return error;
    }
    match store.head(run).await {
        Ok(Some(head)) => match head.lease {
            Some(lease) if lease.owner != engine.owner() => error.with_data(
                "retry_after_ms",
                lease.expires_at_ms.saturating_sub(clock.now_ms()),
            ),
            _ => error,
        },
        _ => error,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use reins_core::controller::{DecideCall, Decision, FnController};
    use reins_core::store::MemoryStore;
    use reins_core::time::ManualClock;
    use reins_core::workspace::{MemoryWorkspaces, OpenWorkspace, Workspace, WorkspaceProvider};
    use serde_json::json;

    use super::*;

    /// Workspaces that cannot be opened the first times.
    struct Locked {
        inner: Arc<MemoryWorkspaces>,
        failures: usize,
        retryable: bool,
        opens: AtomicUsize,
    }

    #[async_trait]
    impl WorkspaceProvider for Locked {
        async fn open(&self, request: OpenWorkspace) -> Result<Arc<dyn Workspace>, ErrorObject> {
            if self.opens.fetch_add(1, Ordering::SeqCst) < self.failures {
                let error = ErrorObject::new(ErrorCode::Internal, "the workspace is locked");
                return Err(error.with_retryable(self.retryable));
            }
            self.inner.open(request).await
        }
    }

    /// Recover a run whose workspace cannot be opened the first times, and return how often that
    /// was tried and whether the run went on.
    async fn recovered(failures: usize, retryable: bool) -> (usize, bool) {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let clock = Arc::new(ManualClock::at_example_time());
        let inner = Arc::new(MemoryWorkspaces::new());
        let engine = |workspaces: Arc<dyn WorkspaceProvider>, answers: bool| {
            let controller = FnController::new(move |_call: DecideCall| {
                let action = match answers {
                    true => json!({"type": "finish", "output": "done"}),
                    false => json!({"type": "input", "prompt": "?"}),
                };
                Ok(Decision::new(
                    serde_json::Map::new(),
                    serde_json::from_value(action).unwrap(),
                ))
            });
            let builder = Engine::builder()
                .store(store.clone())
                .clock(clock.clone())
                .workspaces(workspaces)
                .controller("ctl", Arc::new(controller));
            Arc::new(builder.build().unwrap())
        };
        let first = engine(inner.clone(), false);
        let workspace = MemoryWorkspaces::spec(&[("a.txt", "one\n")], Default::default());
        let params = json!({
            "run": "r1",
            "task": {"input": {}, "workspace": workspace},
            "config": {"version": 1, "controller": {"kind": "builtin", "name": "ctl"}},
        });
        first
            .start(serde_json::from_value(params).unwrap())
            .await
            .unwrap();
        first.shutdown().await;

        let locked = Arc::new(Locked {
            inner,
            failures,
            retryable,
            opens: AtomicUsize::new(0),
        });
        let second = engine(locked.clone(), true);
        recover(second.clone(), store, clock, Log::off()).await;
        let run: RunId = "r1".parse().unwrap();
        let events = second.events(&run, 0, None, None).await.unwrap().events;
        let resumed = events
            .iter()
            .any(|event| serde_json::to_value(event).unwrap()["type"] == "run.resumed");
        (locked.opens.load(Ordering::SeqCst), resumed)
    }

    #[tokio::test(start_paused = true)]
    async fn a_run_that_fails_for_a_passing_reason_is_tried_again() {
        assert_eq!(recovered(0, true).await, (1, true));
        assert_eq!(recovered(3, true).await, (4, true));
    }

    #[tokio::test(start_paused = true)]
    async fn a_run_that_fails_for_good_is_not_tried_again() {
        assert_eq!(recovered(1, false).await, (1, false));
    }

    /// 1 s, 2 s, 4 s, ... up to 32 s, then nine times 60 s: ten minutes.
    #[tokio::test(start_paused = true)]
    async fn the_tries_end() {
        let begun = tokio::time::Instant::now();
        assert_eq!(recovered(usize::MAX, true).await, (16, false));
        let took = begun.elapsed();
        let expected = Duration::from_millis(AGAIN_FOR_MS);
        assert!(took >= expected && took < 2 * expected, "{took:?}");
    }
}
