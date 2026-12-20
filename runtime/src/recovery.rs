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
//! The work is bounded by the runs that were active at startup, one retry each, in one task that
//! stops with the process.
//!
//! The same lease read gives `conflict` `run_owned` its `data.retry_after_ms` (section 8.9):
//! [`owned_hint`].

use std::sync::Arc;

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

/// Recover the runs of the store at startup, then retry, once each, the runs another process
/// held, when their leases lapse. Returns when every retry is done.
pub(crate) async fn recover(
    engine: Arc<Engine>,
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
    log: Log,
) {
    let resumed = match engine.recover_all().await {
        Ok(runs) => runs,
        Err(error) => {
            log.say(format_args!(
                "recovering the runs of the store failed: {}",
                error.object().message
            ));
            return;
        }
    };
    log.say(format_args!(
        "recovered {} run(s) from the store",
        resumed.len()
    ));
    let deferred = held_elsewhere(&engine, store.as_ref(), &resumed).await;
    if deferred.is_empty() {
        return;
    }
    log.say(format_args!(
        "{} run(s) are held by another process; retrying when their leases lapse",
        deferred.len()
    ));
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
            Err(error) => log.say(format_args!(
                "recovering the run {run} failed: {}",
                error.object().message
            )),
        }
    }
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
