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
//! * otherwise (no lease, the same lease, now expired, or that of another owner): `resume`. When
//!   another process has the run by then, its lease is noted and waited for in turn: that process
//!   may only be trying the run, as this one does, and give it up because it lacks something.
//!
//! A run that fails with a retryable error (its workspace is locked by a process that hangs, say, or
//! the store does not answer) is tried again with growing pauses, for [`AGAIN_FOR_MS`] at most;
//! nobody else would. So is one whose lease is gone already when it is to be noted: its owner gave
//! it up during the first pass, as the old runtime of a rolling restart does. A run that fails for
//! good stays in the store as it is, and the log says why. Each run has pauses of its own, so that
//! none holds up another, but at most [`AT_ONCE`] runs are tried at a time: leases that were renewed
//! together lapse together, and the workers of all those runs would start at once.
//!
//! The work is bounded by the runs that were active at startup, in one task that stops with the
//! process.
//!
//! The same lease read gives `conflict` `run_owned` its `data.retry_after_ms` (section 8.9):
//! [`owned_hint`].

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use reins_core::engine::DEFAULT_WATCH_MS;
use reins_core::store::{Lease, Store, StoreError};
use reins_core::time::Clock;
use reins_core::Engine;
use reins_protocol::ident::RunId;
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::Value;
use tokio::sync::Semaphore;

use crate::log::Log;

/// How long after a lease's expiry the retry reads the run's head again: the engine's watch
/// interval, so that a renewal the owner committed at the last moment is seen.
pub(crate) const RETRY_MARGIN_MS: u64 = DEFAULT_WATCH_MS;

/// The pauses before a run is tried again that failed with a retryable error: they double from the
/// first to the longest, until all of them together took this long.
const AGAIN_FIRST_MS: u64 = 1_000;
const AGAIN_MAX_MS: u64 = 60_000;
const AGAIN_FOR_MS: u64 = 600_000;

/// How many runs are tried again at a time: as many as the engine recovers at a time in the first
/// pass.
const AT_ONCE: usize = 8;

/// Recover the runs of the store at startup, then try those again that another process held, when
/// their leases lapse, and those that failed for a passing reason. Returns when that is done.
pub(crate) async fn recover(
    engine: Arc<Engine>,
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
    log: Log,
) {
    let mut pauses = Pauses::default();
    let outcomes = loop {
        match engine.recover_each().await {
            Ok(outcomes) => break outcomes,
            Err(error) => log.say(format_args!(
                "recovering the runs of the store failed: {}",
                error.object().message
            )),
        }
        if !pauses.next().await {
            return;
        }
    };
    let mut recovered = 0;
    let turns = Semaphore::new(AT_ONCE);
    let mut waiting: Vec<Pin<Box<dyn Future<Output = ()> + Send + '_>>> = Vec::new();
    for (run, outcome) in outcomes {
        match outcome {
            Ok(true) => recovered += 1,
            Ok(false) => {}
            Err(error) => {
                let later = Later {
                    engine: &engine,
                    store: store.as_ref(),
                    clock: clock.as_ref(),
                    log: &log,
                    turns: &turns,
                    run,
                };
                waiting.push(Box::pin(later.recover(error.into_object())));
            }
        }
    }
    log.say(format_args!("recovered {recovered} run(s) from the store"));
    // On this task, which knows where the recovery came from (see `with_origin`). Each run has
    // pauses of its own: one that stays locked holds up no other.
    std::future::poll_fn(|context| {
        waiting.retain_mut(|run| run.as_mut().poll(context).is_pending());
        match waiting.is_empty() {
            true => Poll::Ready(()),
            false => Poll::Pending,
        }
    })
    .await;
}

/// The pauses between the tries: see [`AGAIN_FOR_MS`].
struct Pauses {
    next_ms: u64,
    waited_ms: u64,
}

impl Default for Pauses {
    fn default() -> Self {
        Self {
            next_ms: AGAIN_FIRST_MS,
            waited_ms: 0,
        }
    }
}

impl Pauses {
    /// Wait for the next try; false when it took too long already.
    async fn next(&mut self) -> bool {
        if self.waited_ms >= AGAIN_FOR_MS {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(self.next_ms)).await;
        self.waited_ms += self.next_ms;
        self.next_ms = (self.next_ms * 2).min(AGAIN_MAX_MS);
        true
    }
}

/// A run that the first pass did not recover.
struct Later<'a> {
    engine: &'a Engine,
    store: &'a dyn Store,
    clock: &'a dyn Clock,
    log: &'a Log,
    /// The turns of all these runs. One is taken for a try, not for the pauses.
    turns: &'a Semaphore,
    run: RunId,
}

impl Later<'_> {
    /// Try the run again, which failed with `error`, until it is recovered, ended, fails for good,
    /// is driven by another process, or it took too long.
    async fn recover(self, mut error: ErrorObject) {
        let (log, run) = (self.log, &self.run);
        let mut pauses = Pauses::default();
        let mut waited_for = None;
        loop {
            let owned = error.code == ErrorCode::Conflict;
            if !owned {
                log.say(format_args!(
                    "recovering the run {run} failed: {}",
                    error.message
                ));
                if !error.is_retryable() {
                    return;
                }
            }
            // The holder may have given the run up since: then it is tried like any other. So is
            // one whose lease was waited for and is honoured all the same, by a store whose clock
            // differs, say.
            match self.holder().await {
                Ok(Some(lease)) if owned && waited_for.as_ref() != Some(&lease) => {
                    log.say(format_args!(
                        "the run {run} is held by another process; retrying when its lease lapses"
                    ));
                    if !self.lapsed(&lease).await {
                        return;
                    }
                    waited_for = Some(lease);
                }
                _ => {
                    if !pauses.next().await {
                        log.say(format_args!("the run {run} is not tried again"));
                        return;
                    }
                }
            }
            let turn = self.turns.acquire().await;
            let tried = self.engine.resume(run).await;
            drop(turn);
            match tried {
                Ok(snapshot) => {
                    if !snapshot.status.is_final() {
                        log.say(format_args!("recovered the run {run} at another try"));
                    }
                    return;
                }
                Err(next) => error = next.into_object(),
            }
        }
    }

    /// The lease another process has on the run.
    async fn holder(&self) -> Result<Option<Lease>, StoreError> {
        let head = self.store.head(&self.run).await?;
        Ok(head
            .and_then(|head| head.lease)
            .filter(|lease| lease.owner != self.engine.owner()))
    }

    /// Wait until `lease` lapses, and return whether the run is to be tried then: not when its
    /// owner renews it. Another owner may give the run up again (see the module), and a store that
    /// does not answer does not say who has it.
    async fn lapsed(&self, lease: &Lease) -> bool {
        let (log, run) = (self.log, &self.run);
        self.clock
            .sleep_until(lease.expires_at_ms.saturating_add(RETRY_MARGIN_MS))
            .await;
        match self.holder().await {
            Ok(Some(current))
                if current.owner == lease.owner && current.expires_at_ms > lease.expires_at_ms =>
            {
                log.say(format_args!(
                    "the process that owns the run {run} is renewing its lease; \
                     the run is left to it"
                ));
                false
            }
            _ => true,
        }
    }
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
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Mutex;

    use async_trait::async_trait;
    use reins_core::controller::{DecideCall, Decision, FnController};
    use reins_core::store::{
        ArtifactRecord, Commit, EffectRecord, MemoryStore, RunHead, StoredRun,
    };
    use reins_core::time::ManualClock;
    use reins_core::workspace::{MemoryWorkspaces, OpenWorkspace, Workspace, WorkspaceProvider};
    use reins_protocol::ident::EffectId;
    use serde_json::json;

    use super::*;

    /// Who had the runs before.
    const OLD: &str = "engine_old";

    /// A store that fails for a moment, or whose runs change hands at a bad one.
    struct Shaky {
        inner: MemoryStore,
        clock: Arc<ManualClock>,
        /// The next listing of the active runs fails.
        listing_fails: AtomicBool,
        /// The first read of a run after this time fails.
        head_fails_after_ms: Mutex<Option<u64>>,
        /// The old owner gives its run up right after somebody else asked for it.
        gives_up: AtomicBool,
        /// How often the store still says that a run is owned, whatever its lease.
        refusals: AtomicUsize,
        /// How often it was asked for a lease.
        asked: AtomicUsize,
    }

    #[async_trait]
    impl Store for Shaky {
        async fn create(&self, commit: Commit) -> Result<u64, StoreError> {
            self.inner.create(commit).await
        }
        async fn load(&self, run: &RunId) -> Result<Option<StoredRun>, StoreError> {
            self.inner.load(run).await
        }
        async fn head(&self, run: &RunId) -> Result<Option<RunHead>, StoreError> {
            {
                let mut fails = self.head_fails_after_ms.lock().unwrap();
                if fails.is_some_and(|after| self.clock.now_ms() > after) {
                    *fails = None;
                    return Err(StoreError::Unavailable("for a moment".into()));
                }
            }
            self.inner.head(run).await
        }
        async fn commit(&self, commit: Commit) -> Result<u64, StoreError> {
            self.inner.commit(commit).await
        }
        async fn events(
            &self,
            run: &RunId,
            after: u64,
            limit: usize,
        ) -> Result<Vec<Value>, StoreError> {
            self.inner.events(run, after, limit).await
        }
        async fn effect(
            &self,
            run: &RunId,
            effect: &EffectId,
        ) -> Result<Option<EffectRecord>, StoreError> {
            self.inner.effect(run, effect).await
        }
        async fn artifact(
            &self,
            run: &RunId,
            reference: &str,
        ) -> Result<Option<ArtifactRecord>, StoreError> {
            self.inner.artifact(run, reference).await
        }
        async fn put_artifact(
            &self,
            run: &RunId,
            artifact: ArtifactRecord,
        ) -> Result<(), StoreError> {
            self.inner.put_artifact(run, artifact).await
        }
        async fn acquire(
            &self,
            run: &RunId,
            owner: &str,
            now_ms: u64,
            until_ms: u64,
        ) -> Result<u64, StoreError> {
            if owner != OLD {
                self.asked.fetch_add(1, Ordering::SeqCst);
                let refusals = self.refusals.load(Ordering::SeqCst);
                if refusals > 0 {
                    self.refusals.store(refusals - 1, Ordering::SeqCst);
                    return Err(StoreError::Owned);
                }
            }
            let taken = self.inner.acquire(run, owner, now_ms, until_ms).await;
            if taken.is_err() && self.gives_up.swap(false, Ordering::SeqCst) {
                self.inner.release(run, OLD).await?;
            }
            taken
        }
        async fn release(&self, run: &RunId, owner: &str) -> Result<(), StoreError> {
            self.inner.release(run, owner).await
        }
        async fn runs(&self) -> Result<Vec<RunId>, StoreError> {
            self.inner.runs().await
        }
        async fn active_runs(&self) -> Result<Vec<RunId>, StoreError> {
            if self.listing_fails.swap(false, Ordering::SeqCst) {
                return Err(StoreError::Unavailable("for a moment".into()));
            }
            self.inner.active_runs().await
        }
    }

    /// Workspaces of which those of a run cannot be opened the first times.
    #[derive(Default)]
    struct Locked {
        inner: MemoryWorkspaces,
        /// How often the workspace of a run is locked.
        failures: Mutex<HashMap<String, usize>>,
        /// Whether that may pass.
        for_good: bool,
        /// Which run was opened, and when.
        opens: Mutex<Vec<(String, tokio::time::Instant)>>,
        /// How long an open takes, how many are at work, and how many were at most.
        takes: Mutex<Duration>,
        opening: AtomicUsize,
        most: AtomicUsize,
    }

    #[async_trait]
    impl WorkspaceProvider for Locked {
        async fn open(&self, request: OpenWorkspace) -> Result<Arc<dyn Workspace>, ErrorObject> {
            let run = request.run.to_string();
            let now = tokio::time::Instant::now();
            self.opens.lock().unwrap().push((run.clone(), now));
            let opening = self.opening.fetch_add(1, Ordering::SeqCst) + 1;
            self.most.fetch_max(opening, Ordering::SeqCst);
            let takes = *self.takes.lock().unwrap();
            tokio::time::sleep(takes).await;
            self.opening.fetch_sub(1, Ordering::SeqCst);
            {
                let mut failures = self.failures.lock().unwrap();
                if let Some(left) = failures.get_mut(&run).filter(|left| **left > 0) {
                    *left -= 1;
                    let error = ErrorObject::new(ErrorCode::Internal, "the workspace is locked");
                    return Err(error.with_retryable(!self.for_good));
                }
            }
            self.inner.open(request).await
        }
    }

    /// Runs that an engine left in a store, and what another one needs to recover them.
    struct Left {
        clock: Arc<ManualClock>,
        store: Arc<Shaky>,
        workspaces: Arc<Locked>,
    }

    impl Left {
        async fn new(runs: &[&str], workspaces: Locked) -> Self {
            let clock = Arc::new(ManualClock::at_example_time());
            let store = Arc::new(Shaky {
                inner: MemoryStore::new(),
                clock: clock.clone(),
                listing_fails: AtomicBool::new(false),
                head_fails_after_ms: Mutex::new(None),
                gives_up: AtomicBool::new(false),
                refusals: AtomicUsize::new(0),
                asked: AtomicUsize::new(0),
            });
            let failures = std::mem::take(&mut *workspaces.failures.lock().unwrap());
            let left = Self {
                clock,
                store,
                workspaces: Arc::new(workspaces),
            };
            let first = left.engine(json!({"type": "input", "prompt": "?"}));
            for run in runs {
                let workspace = MemoryWorkspaces::spec(&[("a.txt", "one\n")], Default::default());
                let params = json!({
                    "run": run,
                    "task": {"input": {}, "workspace": workspace},
                    "config": {"version": 1, "controller": {"kind": "builtin", "name": "ctl"}},
                });
                let params = serde_json::from_value(params).unwrap();
                first.start(params).await.unwrap();
            }
            first.shutdown().await;
            left.workspaces.opens.lock().unwrap().clear();
            *left.workspaces.failures.lock().unwrap() = failures;
            left
        }

        fn engine(&self, action: Value) -> Arc<Engine> {
            let controller = FnController::new(move |_call: DecideCall| {
                Ok(Decision::new(
                    serde_json::Map::new(),
                    serde_json::from_value(action.clone()).unwrap(),
                ))
            });
            let builder = Engine::builder()
                .store(self.store.clone())
                .clock(self.clock.clone())
                .workspaces(self.workspaces.clone())
                .controller("ctl", Arc::new(controller));
            Arc::new(builder.build().unwrap())
        }

        /// The old owner has `run` for `lease_ms` more.
        async fn owned(&self, run: &str, lease_ms: u64) {
            let now = self.clock.now_ms();
            let run = run.parse().unwrap();
            let taken = self.store.inner.acquire(&run, OLD, now, now + lease_ms);
            taken.await.unwrap();
        }

        /// Recover the runs, and return those that went on. The clock of the leases goes with
        /// that of the pauses.
        async fn recover(&self) -> Vec<String> {
            let engine = self.engine(json!({"type": "finish", "output": "done"}));
            let clock = self.clock.clone();
            let ticking = tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    clock.advance(100);
                }
            });
            let recovery = recover(
                engine.clone(),
                self.store.clone(),
                self.clock.clone(),
                Log::off(),
            );
            let done = tokio::time::timeout(Duration::from_secs(1_000), recovery).await;
            ticking.abort();
            done.expect("the recovery ends");
            let mut resumed = Vec::new();
            for run in self.store.runs().await.unwrap() {
                let events = engine.events(&run, 0, None, None).await.unwrap().events;
                let mut types = events
                    .iter()
                    .map(|event| serde_json::to_value(event).unwrap()["type"].clone());
                if types.any(|kind| kind == "run.resumed") {
                    resumed.push(run.to_string());
                }
            }
            resumed
        }

        /// When `run` was opened.
        fn opens(&self, run: &str) -> Vec<tokio::time::Instant> {
            let opens = self.workspaces.opens.lock().unwrap();
            let mine = opens.iter().filter(|(opened, _)| opened == run);
            mine.map(|(_, at)| *at).collect()
        }
    }

    fn locked(failures: &[(&str, usize)]) -> Locked {
        let failures = failures
            .iter()
            .map(|(run, times)| ((*run).to_owned(), *times));
        Locked {
            failures: Mutex::new(failures.collect()),
            ..Locked::default()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_run_that_fails_for_a_passing_reason_is_tried_again() {
        for failures in [0, 3] {
            let left = Left::new(&["r1"], locked(&[("r1", failures)])).await;
            assert_eq!(left.recover().await, ["r1"]);
            assert_eq!(left.opens("r1").len(), failures + 1);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_run_that_fails_for_good_is_not_tried_again() {
        let workspaces = Locked {
            for_good: true,
            ..locked(&[("r1", 1)])
        };
        let left = Left::new(&["r1"], workspaces).await;
        assert!(left.recover().await.is_empty());
        assert_eq!(left.opens("r1").len(), 1);
    }

    /// 1 s, 2 s, 4 s, ... up to 32 s, then nine times 60 s: ten minutes.
    #[tokio::test(start_paused = true)]
    async fn the_tries_end() {
        let left = Left::new(&["r1"], locked(&[("r1", usize::MAX)])).await;
        assert!(left.recover().await.is_empty());
        let opens = left.opens("r1");
        assert_eq!(opens.len(), 16);
        let took = *opens.last().unwrap() - opens[0];
        let expected = Duration::from_millis(AGAIN_FOR_MS);
        assert!(took >= expected && took < 2 * expected, "{took:?}");
    }

    /// The old runtime of a rolling restart ends while the new one makes its first pass: it gives
    /// its run up after the new one found it owned.
    #[tokio::test(start_paused = true)]
    async fn a_run_given_up_during_the_first_pass_is_recovered() {
        let left = Left::new(&["r1"], locked(&[])).await;
        left.owned("r1", 3_600_000).await;
        left.store.gives_up.store(true, Ordering::SeqCst);
        assert_eq!(left.recover().await, ["r1"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_store_that_fails_for_a_moment_does_not_end_the_recovery() {
        let left = Left::new(&["r1"], locked(&[])).await;
        left.store.listing_fails.store(true, Ordering::SeqCst);
        assert_eq!(left.recover().await, ["r1"]);
        assert!(!left.store.listing_fails.load(Ordering::SeqCst));
    }

    #[tokio::test(start_paused = true)]
    async fn a_store_that_fails_for_a_moment_does_not_lose_a_run_whose_lease_lapsed() {
        let left = Left::new(&["r1"], locked(&[])).await;
        left.owned("r1", 5_000).await;
        let lapsed = left.clock.now_ms() + 5_000;
        *left.store.head_fails_after_ms.lock().unwrap() = Some(lapsed);
        assert_eq!(left.recover().await, ["r1"]);
        assert_eq!(*left.store.head_fails_after_ms.lock().unwrap(), None);
    }

    /// A run whose lease lapsed and that is locked for a moment is tried again soon, also while
    /// another run, which failed in the first pass, stays locked.
    #[tokio::test(start_paused = true)]
    async fn a_run_does_not_wait_for_the_tries_of_the_others() {
        let workspaces = locked(&[("stuck", usize::MAX), ("r1", 1)]);
        let left = Left::new(&["stuck", "r1"], workspaces).await;
        left.owned("r1", 5_000).await;
        assert_eq!(left.recover().await, ["r1"]);
        let opens = left.opens("r1");
        assert_eq!(opens.len(), 2);
        let pause = opens[1] - opens[0];
        assert!(pause < Duration::from_secs(5), "{pause:?}");
    }

    /// The leases of a process that ended lapse together. The runs are not all opened together: on
    /// a small machine, none of so many workers would be ready in time.
    #[tokio::test(start_paused = true)]
    async fn runs_whose_leases_lapse_together_are_not_all_tried_at_once() {
        let runs: Vec<String> = (0..20).map(|run| format!("r{run:02}")).collect();
        let names: Vec<&str> = runs.iter().map(String::as_str).collect();
        let left = Left::new(&names, locked(&[])).await;
        *left.workspaces.takes.lock().unwrap() = Duration::from_secs(3);
        for run in &names {
            left.owned(run, 5_000).await;
        }
        assert_eq!(left.recover().await, names);
        assert_eq!(left.workspaces.most.load(Ordering::SeqCst), AT_ONCE);
    }

    /// Two processes wait for the same lease. The other one is first, finds that it cannot drive
    /// the run, and gives it back.
    #[tokio::test(start_paused = true)]
    async fn a_run_that_another_process_only_tried_is_recovered() {
        let left = Left::new(&["r1"], locked(&[])).await;
        left.owned("r1", 5_000).await;
        let (store, clock) = (left.store.clone(), left.clock.clone());
        let other = tokio::spawn(async move {
            let (run, other) = ("r1".parse().unwrap(), "engine_other");
            tokio::time::sleep(Duration::from_millis(5_110)).await;
            let now = clock.now_ms();
            store
                .inner
                .acquire(&run, other, now, now + 60_000)
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_secs(1)).await;
            store.release(&run, other).await.unwrap();
        });
        assert_eq!(left.recover().await, ["r1"]);
        other.await.unwrap();
    }

    /// One that keeps the run has it: it renews its lease.
    #[tokio::test(start_paused = true)]
    async fn a_run_that_another_process_took_over_is_left_to_it() {
        let left = Left::new(&["r1"], locked(&[])).await;
        left.owned("r1", 5_000).await;
        let (store, clock) = (left.store.clone(), left.clock.clone());
        let other = tokio::spawn(async move {
            let run = "r1".parse().unwrap();
            tokio::time::sleep(Duration::from_millis(5_110)).await;
            loop {
                let now = clock.now_ms();
                let taken = store.inner.acquire(&run, "engine_other", now, now + 6_000);
                taken.await.unwrap();
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        });
        assert!(left.recover().await.is_empty());
        assert!(!other.is_finished());
        other.abort();
    }

    /// A lease that lapsed here and not in the store, whose clock may differ, is not asked for
    /// again and again.
    #[tokio::test(start_paused = true)]
    async fn a_store_that_honours_a_lease_for_longer_is_asked_with_pauses() {
        let left = Left::new(&["r1"], locked(&[])).await;
        left.owned("r1", 5_000).await;
        left.store.refusals.store(6, Ordering::SeqCst);
        let begun = tokio::time::Instant::now();
        assert_eq!(left.recover().await, ["r1"]);
        assert_eq!(left.store.refusals.load(Ordering::SeqCst), 0);
        let took = begun.elapsed();
        assert!(took > Duration::from_secs(5 + 1 + 2 + 4 + 8), "{took:?}");
    }
}
