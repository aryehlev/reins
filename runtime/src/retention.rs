//! Retention (protocol section 10.3, revision 1.4): the sweeper that reclaims the workspaces of
//! final runs, and removes final runs from the store, once they ended long enough ago
//! (`retention.*` in the settings).
//!
//! Every `sweep_interval_ms` a sweep, as long as one of the periods is set:
//!
//! 1. runs that ended more than `workspaces_after_ms` ago: their workspaces are released
//!    ([`WorkspaceProvider::release_run`]; a directory workspace moves the run's directory to the
//!    trash and removes it there);
//! 2. runs that ended more than `runs_after_ms` ago: their workspaces are released, then the
//!    run is deleted from the store ([`Store::delete_run`]): workspaces go first, because the
//!    sweeper finds runs through the store, so a crash between the two leaves a run that the next
//!    sweep finds again;
//! 3. the objects and manifests no run uses any more are collected
//!    ([`DirWorkspaces::collect_garbage_if_pending`], which empties the trash too), but only when
//!    there can be something to collect: at the first sweep (what a crash or another process
//!    left), after a sweep that released a run's workspaces, and after a collection that found a
//!    partition busy with a snapshot or failed. A sweep that released nothing reads no marker;
//! 4. after a sweep that deleted a run, up to `reclaim_pages` pages of the store file are given
//!    back to the file system ([`Store::reclaim`]).
//!
//! Each pass handles at most `sweep_batch` runs and goes on after the last one the next time
//! (the cursors are in memory, so a restart begins again from the first run); every step can be
//! repeated. A run is reclaimed only when [`store::eligible`] says so (it is final; child runs
//! add their parent's state), and runs are reclaimed by tree: a child run whose parent is
//! stored is skipped, and an eligible root has the workspaces of every run of its tree released,
//! then its descendants deleted, children before their parents ([`store::descendants`]), then
//! itself. A child whose parent is gone is a root. Only runs with an end time (`ended_ms`, revision 1.4) are ever
//! listed; a store migrated from an earlier revision gives its old final runs the migration time.

use std::sync::Arc;

use reins_core::store::{self, Store, StoreError};
use reins_core::time::Clock;
use reins_core::workspace::WorkspaceProvider;
use reins_protocol::ident::RunId;
use reins_tools::DirWorkspaces;

use crate::log::Log;
use crate::settings::RetentionSettings;

/// What one sweep did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SweepReport {
    /// Runs whose workspaces were released: only runs the provider still held something of
    /// (a repeated release of a released run is not counted).
    pub released: usize,
    /// Runs deleted from the store.
    pub deleted: usize,
    /// Pages of the store file given back.
    pub reclaimed: u64,
    /// Objects and manifests the garbage collection deleted.
    pub collected: usize,
    /// Partitions the garbage collection found busy (tried again by the next sweep).
    pub busy: usize,
}

impl SweepReport {
    /// Whether the sweep changed anything (what is worth a line in the log).
    fn changed(&self) -> bool {
        self.released > 0 || self.deleted > 0 || self.reclaimed > 0 || self.collected > 0
    }
}

/// The retention sweeper of one runtime process.
pub(crate) struct Sweeper {
    settings: RetentionSettings,
    store: Arc<dyn Store>,
    /// The engine's workspace provider: what `release_run` goes to.
    workspaces: Arc<dyn WorkspaceProvider>,
    /// The directory workspaces whose shared objects are collected.
    garbage: Option<DirWorkspaces>,
    clock: Arc<dyn Clock>,
    log: Log,
    /// Where the pass over workspaces goes on.
    workspaces_after: Option<RunId>,
    /// Where the pass over runs goes on.
    runs_after: Option<RunId>,
}

impl Sweeper {
    pub(crate) fn new(
        settings: RetentionSettings,
        store: Arc<dyn Store>,
        workspaces: Arc<dyn WorkspaceProvider>,
        garbage: Option<DirWorkspaces>,
        clock: Arc<dyn Clock>,
        log: Log,
    ) -> Self {
        Self {
            settings,
            store,
            workspaces,
            garbage,
            clock,
            log,
            workspaces_after: None,
            runs_after: None,
        }
    }

    /// Sweep now, then every `sweep_interval_ms`, for ever (the task is aborted when the
    /// process stops).
    pub(crate) async fn run(mut self) {
        loop {
            let started = self.clock.now_ms();
            let report = self.sweep().await;
            if report.changed() {
                self.log.say(format_args!(
                    "retention: released the workspaces of {} run(s), deleted {} run(s), \
                     collected {} object(s) and manifest(s), gave back {} page(s)",
                    report.released, report.deleted, report.collected, report.reclaimed
                ));
            }
            self.clock
                .sleep_until(started.saturating_add(self.settings.sweep_interval_ms))
                .await;
        }
    }

    /// One sweep. Failures are logged and leave the rest of the sweep to be done; the next
    /// sweep tries again.
    pub(crate) async fn sweep(&mut self) -> SweepReport {
        let mut report = SweepReport::default();
        let now = self.clock.now_ms();
        if let Some(after_ms) = self.settings.workspaces_after_ms {
            let cursor = self.workspaces_after.take();
            let (runs, next) = self.batch(now.saturating_sub(after_ms), cursor).await;
            self.workspaces_after = next;
            for run in runs {
                let Some(tree) = self.tree(&run).await else {
                    continue;
                };
                if let Some(released) = self.release(&tree).await {
                    report.released += released;
                }
            }
        }
        if let Some(after_ms) = self.settings.runs_after_ms {
            let cursor = self.runs_after.take();
            let (runs, next) = self.batch(now.saturating_sub(after_ms), cursor).await;
            self.runs_after = next;
            for run in runs {
                let Some(tree) = self.tree(&run).await else {
                    continue;
                };
                // Workspaces first: the runs are how the sweeper finds them.
                match self.release(&tree).await {
                    None => continue,
                    Some(released) => report.released += released,
                }
                // Children before their parents, the root last: a sweep interrupted here
                // leaves the root, which the next sweep finds again with what is left of its
                // tree.
                for member in &tree {
                    match self.store.delete_run(member).await {
                        Ok(()) => report.deleted += 1,
                        Err(error) => {
                            self.log.say(format_args!(
                                "retention: deleting the run {member} failed: {error}"
                            ));
                            break;
                        }
                    }
                }
            }
        }
        if let Some(garbage) = self.garbage.clone() {
            // Only when something may be garbage: a release (here or by the engine's provider,
            // which is the same), the first sweep, or a collection to be tried again.
            match tokio::task::spawn_blocking(move || garbage.collect_garbage_if_pending()).await {
                Ok(Ok(None)) => {}
                Ok(Ok(Some(gc))) => {
                    report.collected = gc.objects + gc.manifests;
                    report.busy = gc.busy;
                }
                Ok(Err(error)) => self.log.say(format_args!(
                    "retention: collecting unused workspace objects failed: {error}"
                )),
                Err(error) => self.log.say(format_args!(
                    "retention: collecting unused workspace objects failed: {error}"
                )),
            }
        }
        if report.deleted > 0 && self.settings.reclaim_pages > 0 {
            match self.store.reclaim(self.settings.reclaim_pages).await {
                Ok(reclaimed) => report.reclaimed = reclaimed.pages,
                Err(error) => self.log.say(format_args!(
                    "retention: giving store pages back failed: {error}"
                )),
            }
        }
        report
    }

    /// The next batch of final runs that ended before `ended_before_ms`, after `cursor`, and
    /// the cursor of the batch after it (`None`: the pass starts again from the first run).
    async fn batch(
        &self,
        ended_before_ms: u64,
        cursor: Option<RunId>,
    ) -> (Vec<RunId>, Option<RunId>) {
        let limit = self.settings.sweep_batch;
        match self
            .store
            .final_runs(ended_before_ms, cursor.as_ref(), limit)
            .await
        {
            // A store without an index of end times looks at a bounded number of runs per page:
            // its page can be short while the listing goes on, so the cursor is the page's own.
            Ok(page) => (page.runs, page.next),
            Err(error) => {
                self.log.say(format_args!(
                    "retention: listing the final runs failed: {error}"
                ));
                (Vec::new(), cursor)
            }
        }
    }

    /// The tree of `run` when `run` is an eligible root ([`store::eligible`]): its descendants,
    /// children before their parents ([`store::descendants`]), then `run`. `None` when it is not
    /// eligible (a child whose parent is stored, a run of a tree not yet ended, a run that is
    /// gone) or reading the store failed. A child whose parent is gone is a root.
    async fn tree(&self, run: &RunId) -> Option<Vec<RunId>> {
        match store::eligible(self.store.as_ref(), run).await {
            Ok(true) => {}
            Ok(false) => return None,
            Err(StoreError::NotFound(_)) => return None,
            Err(error) => {
                self.log.say(format_args!(
                    "retention: reading the run {run} failed: {error}"
                ));
                return None;
            }
        }
        match store::descendants(self.store.as_ref(), run).await {
            Ok(mut tree) => {
                tree.push(run.clone());
                Some(tree)
            }
            Err(error) => {
                self.log.say(format_args!(
                    "retention: reading the tree of the run {run} failed: {error}"
                ));
                None
            }
        }
    }

    /// Release the workspaces of every run of `tree`: `None` when a release failed (the rest
    /// is left to the next sweep), otherwise the number of runs the provider released something
    /// of (a run released by an earlier sweep is not counted).
    async fn release(&self, tree: &[RunId]) -> Option<usize> {
        let mut released = 0;
        for run in tree {
            match self.workspaces.release_run(run).await {
                Ok(true) => released += 1,
                Ok(false) => {}
                Err(error) => {
                    self.log.say(format_args!(
                        "retention: releasing the workspaces of the run {run} failed: {}",
                        error.message
                    ));
                    return None;
                }
            }
        }
        Some(released)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Mutex;

    use async_trait::async_trait;
    use reins_core::store::{
        ArtifactRecord, Commit, EffectRecord, LeaseChange, MemoryStore, Reclaimed, StoredRun,
    };
    use reins_core::time::ManualClock;
    use reins_core::workspace::{OpenWorkspace, Workspace};
    use reins_protocol::ident::EffectId;
    use reins_protocol::ErrorObject;
    use serde_json::{json, Value};

    use super::*;

    /// A memory store that can refuse the next deletion (a sweep interrupted between the release
    /// of a run's workspaces and its deletion) and counts what it gives back.
    #[derive(Default)]
    struct Probe {
        inner: MemoryStore,
        refuse_delete: AtomicBool,
        reclaims: Mutex<Vec<u32>>,
        /// Answer `final_runs` with pages of at most one run that go on, as a store without an
        /// index of end times may.
        short_pages: AtomicBool,
        /// Refuse the next deletion of this run (a sweep interrupted inside a tree).
        refuse_delete_of: Mutex<Option<String>>,
    }

    #[async_trait]
    impl Store for Probe {
        async fn create(&self, commit: Commit) -> Result<u64, StoreError> {
            self.inner.create(commit).await
        }
        async fn load(&self, run: &RunId) -> Result<Option<StoredRun>, StoreError> {
            self.inner.load(run).await
        }
        async fn head(&self, run: &RunId) -> Result<Option<store::RunHead>, StoreError> {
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
            self.inner.acquire(run, owner, now_ms, until_ms).await
        }
        async fn release(&self, run: &RunId, owner: &str) -> Result<(), StoreError> {
            self.inner.release(run, owner).await
        }
        async fn runs(&self) -> Result<Vec<RunId>, StoreError> {
            self.inner.runs().await
        }
        async fn final_runs(
            &self,
            ended_before_ms: u64,
            after: Option<&RunId>,
            limit: usize,
        ) -> Result<store::FinalRuns, StoreError> {
            if self.short_pages.load(Ordering::SeqCst) {
                let page = self.inner.final_runs(ended_before_ms, after, 1).await?;
                return Ok(store::FinalRuns::new(page.runs, page.next));
            }
            self.inner.final_runs(ended_before_ms, after, limit).await
        }
        async fn delete_run(&self, run: &RunId) -> Result<(), StoreError> {
            if self.refuse_delete.swap(false, Ordering::SeqCst) {
                return Err(StoreError::Unavailable("interrupted".into()));
            }
            {
                let mut refused = self.refuse_delete_of.lock().unwrap();
                if refused.as_deref() == Some(run.as_str()) {
                    *refused = None;
                    return Err(StoreError::Unavailable("interrupted".into()));
                }
            }
            self.inner.delete_run(run).await
        }
        async fn reclaim(&self, pages: u32) -> Result<Reclaimed, StoreError> {
            self.reclaims.lock().unwrap().push(pages);
            Ok(Reclaimed::new(u64::from(pages)))
        }
    }

    /// A workspace provider that records the runs it releases, and checks that each still exists
    /// in the store when its workspaces go.
    struct Releases {
        store: Arc<Probe>,
        released: Mutex<Vec<String>>,
        /// Every run released so far (a later release of one has nothing to release).
        done: Mutex<Vec<String>>,
        orphaned: AtomicUsize,
    }

    #[async_trait]
    impl WorkspaceProvider for Releases {
        async fn open(&self, _request: OpenWorkspace) -> Result<Arc<dyn Workspace>, ErrorObject> {
            Err(reins_core::error::errors::internal("no workspaces here"))
        }

        async fn release_run(&self, run: &RunId) -> Result<bool, ErrorObject> {
            if self.store.head(run).await.unwrap().is_none() {
                self.orphaned.fetch_add(1, Ordering::SeqCst);
            }
            let mut released = self.released.lock().unwrap();
            // Like a provider: a run is held until its first release.
            let first = !self.done.lock().unwrap().contains(&run.to_string());
            self.done.lock().unwrap().push(run.to_string());
            released.push(run.to_string());
            Ok(first)
        }
    }

    impl Releases {
        fn take(&self) -> Vec<String> {
            std::mem::take(&mut *self.released.lock().unwrap())
        }
    }

    /// A run `name` in `status` that ended at `ended_ms` (when final).
    async fn run(store: &Probe, name: &str, status: &str, ended_ms: Option<u64>) {
        let mut record = json!({"status": status});
        if let Some(ended_ms) = ended_ms {
            record["ended_ms"] = json!(ended_ms);
        }
        store
            .create(Commit {
                run: name.parse().unwrap(),
                owner: "engine_test".into(),
                expected_version: 0,
                now_ms: 0,
                record,
                events: Vec::new(),
                effects: Vec::new(),
                artifacts: Vec::new(),
                lease: LeaseChange::Release,
                force: false,
            })
            .await
            .unwrap();
    }

    /// A final run `name` of a tree: its parent (when it is a child) and its children.
    async fn member(
        store: &Probe,
        name: &str,
        status: &str,
        parent: Option<&str>,
        children: &[&str],
    ) {
        let mut record = json!({"status": status, "ended_ms": 1_000});
        if let Some(parent) = parent {
            record["parent"] = json!({"run": parent});
        }
        record["children"] = children.iter().map(|run| json!({"run": run})).collect();
        store
            .create(Commit {
                run: name.parse().unwrap(),
                owner: "engine_test".into(),
                expected_version: 0,
                now_ms: 0,
                record,
                events: Vec::new(),
                effects: Vec::new(),
                artifacts: Vec::new(),
                lease: LeaseChange::Release,
                force: false,
            })
            .await
            .unwrap();
    }

    async fn exists(store: &Probe, name: &str) -> bool {
        store.head(&name.parse().unwrap()).await.unwrap().is_some()
    }

    fn sweeper(
        settings: RetentionSettings,
        store: &Arc<Probe>,
        clock: &Arc<ManualClock>,
    ) -> (Sweeper, Arc<Releases>) {
        let releases = Arc::new(Releases {
            store: store.clone(),
            released: Mutex::default(),
            done: Mutex::default(),
            orphaned: AtomicUsize::new(0),
        });
        let sweeper = Sweeper::new(
            settings,
            store.clone(),
            releases.clone(),
            None,
            clock.clone(),
            Log::new(false),
        );
        (sweeper, releases)
    }

    #[tokio::test]
    async fn the_sweeper_reclaims_workspaces_then_deletes_runs() {
        let store = Arc::new(Probe::default());
        run(&store, "old", "completed", Some(2_000)).await;
        run(&store, "recent", "failed", Some(9_500)).await;
        run(&store, "live", "running", None).await;
        run(&store, "waiting", "waiting", None).await;
        let clock = Arc::new(ManualClock::new(10_000));
        let settings = RetentionSettings {
            workspaces_after_ms: Some(1_000),
            runs_after_ms: Some(5_000),
            ..RetentionSettings::default()
        };
        let (mut sweeper, releases) = sweeper(settings, &store, &clock);

        // At 10 000: `old` ended more than 5 s ago, its workspaces go, then the run.
        let report = sweeper.sweep().await;
        assert_eq!(releases.take(), ["old", "old"]);
        // The second release of `old` (by the runs pass) had nothing left to release.
        assert_eq!((report.released, report.deleted), (1, 1));
        assert!(!exists(&store, "old").await);
        assert!(exists(&store, "recent").await);
        assert_eq!(*store.reclaims.lock().unwrap(), [4_096]);
        assert_eq!(report.reclaimed, 4_096);

        // At 10 600: `recent` ended more than 1 s ago: its workspaces go, the run stays.
        clock.advance(600);
        let report = sweeper.sweep().await;
        assert_eq!(releases.take(), ["recent"]);
        assert_eq!((report.released, report.deleted), (1, 0));
        assert!(exists(&store, "recent").await);
        // Nothing was deleted: nothing to give back.
        assert_eq!(store.reclaims.lock().unwrap().len(), 1);

        // At 14 600: `recent` ended more than 5 s ago.
        clock.advance(4_000);
        let report = sweeper.sweep().await;
        assert_eq!(releases.take(), ["recent", "recent"]);
        assert_eq!(report.deleted, 1);
        assert!(!exists(&store, "recent").await);

        // Runs that have not ended are never touched, however late it is.
        clock.advance(1_000_000);
        sweeper.sweep().await;
        assert!(releases.take().is_empty());
        assert!(exists(&store, "live").await && exists(&store, "waiting").await);
        assert_eq!(releases.orphaned.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn the_cursor_goes_on_where_the_last_batch_stopped() {
        let store = Arc::new(Probe::default());
        for name in ["r1", "r2", "r3", "r4", "r5"] {
            run(&store, name, "completed", Some(1)).await;
        }
        let clock = Arc::new(ManualClock::new(10_000));
        let settings = RetentionSettings {
            workspaces_after_ms: Some(0),
            sweep_batch: 2,
            ..RetentionSettings::default()
        };
        let (mut sweeper, releases) = sweeper(settings, &store, &clock);
        let mut seen = Vec::new();
        for _ in 0..4 {
            sweeper.sweep().await;
            seen.push(releases.take());
        }
        assert_eq!(
            seen,
            [
                vec!["r1", "r2"],
                vec!["r3", "r4"],
                vec!["r5"],
                vec!["r1", "r2"]
            ]
        );
        // Workspaces only: no run is deleted, nothing given back.
        assert_eq!(store.inner.runs().await.unwrap().len(), 5);
        assert!(store.reclaims.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_sweep_interrupted_between_release_and_deletion_is_finished_by_the_next() {
        let store = Arc::new(Probe::default());
        run(&store, "old", "cancelled", Some(1)).await;
        let clock = Arc::new(ManualClock::new(10_000));
        let settings = RetentionSettings {
            runs_after_ms: Some(0),
            reclaim_pages: 0,
            ..RetentionSettings::default()
        };
        let (mut sweeper, releases) = sweeper(settings, &store, &clock);
        store.refuse_delete.store(true, Ordering::SeqCst);
        let report = sweeper.sweep().await;
        assert_eq!((report.released, report.deleted), (1, 0));
        assert!(exists(&store, "old").await);
        let report = sweeper.sweep().await;
        assert_eq!((report.released, report.deleted), (0, 1));
        assert_eq!(releases.take(), ["old", "old"]);
        assert!(!exists(&store, "old").await);
        // reclaim_pages 0: nothing is given back.
        assert!(store.reclaims.lock().unwrap().is_empty());
    }

    /// Review finding S8P2-ROBUST-05: the workspace pass lists the same old runs again at every
    /// cycle, and counted every repeated release, so the log said "released the workspaces of
    /// 1 run(s)" every sweep for ever. Only a release that let something go counts now, and a
    /// sweep that changed nothing is not logged. Revert check: counting every eligible run
    /// gives 1 at every sweep.
    #[tokio::test]
    async fn a_released_run_is_not_counted_or_logged_again() {
        let store = Arc::new(Probe::default());
        run(&store, "old", "completed", Some(1)).await;
        let clock = Arc::new(ManualClock::new(10_000));
        let settings = RetentionSettings {
            workspaces_after_ms: Some(1_000),
            ..RetentionSettings::default()
        };
        let (mut sweeper, releases) = sweeper(settings, &store, &clock);
        let first = sweeper.sweep().await;
        assert_eq!(first.released, 1);
        assert!(first.changed());
        for _ in 0..3 {
            clock.advance(60_000);
            let again = sweeper.sweep().await;
            assert_eq!(again, SweepReport::default());
            assert!(!again.changed(), "{again:?}");
        }
        // The pass did ask (a release can be repeated), it just had nothing to do.
        assert_eq!(releases.take(), ["old", "old", "old", "old"]);
        assert!(exists(&store, "old").await);
    }

    /// Review finding S8P2-ROBUST-02: every sweep collected the object store, reading every
    /// marker of every run, even when nothing had been released. Now the first sweep collects
    /// (what a crash left), a sweep that releases nothing does not, and the sweep after a
    /// release does. Revert check: collecting at every sweep deletes the orphan at the second.
    #[tokio::test]
    async fn the_object_store_is_collected_only_after_a_release() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.txt"), "a\n").unwrap();
        let workspaces = DirWorkspaces::new(dir.path().join("state")).unwrap();
        let opened = workspaces
            .open_dir(OpenWorkspace::new(
                "old".parse().unwrap(),
                "ws_1".parse().unwrap(),
                DirWorkspaces::spec(
                    reins_protocol::common::WorkspaceKind::Disposable,
                    &root,
                    vec![reins_protocol::common::EffectClass::FsRead],
                ),
            ))
            .await
            .unwrap();
        let partition = workspaces.state_dir().join("roots").join(opened.root_key());
        let orphan = partition.join(format!("objects/ff/{}", "f".repeat(62)));
        drop(opened);

        let store = Arc::new(Probe::default());
        let clock = Arc::new(ManualClock::new(10_000));
        let settings = RetentionSettings {
            workspaces_after_ms: Some(1_000),
            ..RetentionSettings::default()
        };
        let mut sweeper = Sweeper::new(
            settings,
            store.clone(),
            Arc::new(workspaces.clone()),
            Some(workspaces.clone()),
            clock.clone(),
            Log::new(false),
        );
        let plant = || {
            std::fs::create_dir_all(orphan.parent().unwrap()).unwrap();
            std::fs::write(&orphan, "orphan").unwrap();
        };
        // The first sweep collects.
        plant();
        let first = sweeper.sweep().await;
        assert_eq!(first.collected, 1, "{first:?}");
        // Nothing released: the store is not read again, and what another process left waits.
        plant();
        clock.advance(60_000);
        let idle = sweeper.sweep().await;
        assert_eq!(idle, SweepReport::default());
        assert!(orphan.exists());
        // The run ends and its workspaces are released: the same sweep collects.
        run(&store, "old", "completed", Some(1)).await;
        clock.advance(60_000);
        let released = sweeper.sweep().await;
        assert_eq!(released.released, 1, "{released:?}");
        assert!(released.collected >= 1, "{released:?}");
        assert!(!orphan.exists());
        clock.advance(60_000);
        assert_eq!(sweeper.sweep().await, SweepReport::default());
    }

    /// Review finding S8P2-ROBUST-07: a store without an index of end times answers with pages
    /// shorter than the batch that still go on; the sweeper follows the page's cursor instead
    /// of starting again from the first run whenever a page is short. Revert check: with the
    /// cursor derived from the page's length, the sweeper releases `r1` again and again and never
    /// gets to `r2` and `r3`.
    #[tokio::test]
    async fn the_cursor_follows_pages_shorter_than_the_batch() {
        let store = Arc::new(Probe::default());
        store.short_pages.store(true, Ordering::SeqCst);
        for name in ["r1", "r2", "r3"] {
            run(&store, name, "completed", Some(1)).await;
        }
        let clock = Arc::new(ManualClock::new(10_000));
        let settings = RetentionSettings {
            workspaces_after_ms: Some(0),
            sweep_batch: 2,
            ..RetentionSettings::default()
        };
        let (mut sweeper, releases) = sweeper(settings, &store, &clock);
        let mut seen = Vec::new();
        for _ in 0..5 {
            sweeper.sweep().await;
            seen.push(releases.take());
        }
        // The page after `r3` is empty and ends the listing; the next sweep starts again.
        let none: Vec<&str> = Vec::new();
        assert_eq!(seen, [vec!["r1"], vec!["r2"], vec!["r3"], none, vec!["r1"]]);
    }

    /// `root` with the children `c1` (whose child is `g1`) and `c2`, all final.
    async fn tree(store: &Probe) {
        member(store, "root", "completed", None, &["c1", "c2"]).await;
        member(store, "c1", "completed", Some("root"), &["g1"]).await;
        member(store, "g1", "failed", Some("c1"), &[]).await;
        member(store, "c2", "cancelled", Some("root"), &[]).await;
    }

    #[tokio::test]
    async fn a_tree_is_reclaimed_together_children_first() {
        let store = Arc::new(Probe::default());
        tree(&store).await;
        let clock = Arc::new(ManualClock::new(10_000));
        let settings = RetentionSettings {
            workspaces_after_ms: Some(1_000),
            runs_after_ms: Some(5_000),
            ..RetentionSettings::default()
        };
        let (mut sweeper, releases) = sweeper(settings, &store, &clock);

        let report = sweeper.sweep().await;
        // The children are listed too, but skipped: their parent is stored. The root takes its
        // whole tree, once per pass, children before their parents.
        assert_eq!(
            releases.take(),
            ["g1", "c1", "c2", "root", "g1", "c1", "c2", "root"]
        );
        assert_eq!((report.released, report.deleted), (4, 4));
        for name in ["root", "c1", "c2", "g1"] {
            assert!(!exists(&store, name).await, "{name} is deleted");
        }
        // Every run's workspaces went while the run was still stored.
        assert_eq!(releases.orphaned.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_child_is_not_reclaimed_alone_and_an_orphan_is_a_root() {
        let store = Arc::new(Probe::default());
        // A child that ended long ago, under a parent still running.
        member(&store, "parent", "running", None, &["child"]).await;
        member(&store, "child", "completed", Some("parent"), &[]).await;
        // A child whose parent is gone (deleted by an earlier runtime).
        member(&store, "orphan", "completed", Some("gone"), &[]).await;
        let clock = Arc::new(ManualClock::new(1_000_000));
        let settings = RetentionSettings {
            workspaces_after_ms: Some(1_000),
            runs_after_ms: Some(5_000),
            ..RetentionSettings::default()
        };
        let (mut sweeper, releases) = sweeper(settings, &store, &clock);

        let report = sweeper.sweep().await;
        // Once per pass: the second release has nothing left.
        assert_eq!(releases.take(), ["orphan", "orphan"]);
        assert_eq!((report.released, report.deleted), (1, 1));
        assert!(exists(&store, "child").await && exists(&store, "parent").await);
        assert!(!exists(&store, "orphan").await);
    }

    #[tokio::test]
    async fn a_tree_interrupted_before_its_root_is_finished_by_the_next_sweep() {
        let store = Arc::new(Probe::default());
        tree(&store).await;
        *store.refuse_delete_of.lock().unwrap() = Some("root".into());
        let clock = Arc::new(ManualClock::new(10_000));
        let settings = RetentionSettings {
            runs_after_ms: Some(5_000),
            ..RetentionSettings::default()
        };
        let (mut sweeper, releases) = sweeper(settings, &store, &clock);

        // The descendants go, the root's deletion fails: what is left is a root alone.
        let report = sweeper.sweep().await;
        assert_eq!(report.deleted, 3);
        assert!(exists(&store, "root").await);
        for name in ["c1", "c2", "g1"] {
            assert!(!exists(&store, name).await);
        }
        releases.take();

        // The next sweep finds the root again, with nothing left of its tree.
        let report = sweeper.sweep().await;
        assert_eq!(releases.take(), ["root"]);
        assert_eq!((report.released, report.deleted), (0, 1));
        assert!(!exists(&store, "root").await);
    }
}
