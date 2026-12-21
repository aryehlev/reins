//! The store conformance suite (`reins_core::testing::store_suite`) against `MemoryStore`, the
//! reference implementation, and against `FaultyStore` without a fault, which must pass every
//! operation through unchanged, and against stores that break one rule each, which the suite must
//! find.

use std::sync::Arc;

use reins_core::store::{MemoryStore, Store};
use reins_core::testing::store_suite::{self, Subject, CHECKS};
use reins_core::testing::FaultyStore;

#[tokio::test]
async fn memory_store_conforms() {
    store_suite::assert_conforms(|| async {
        let store = MemoryStore::new();
        Subject::new(Arc::new(store.clone()), Arc::new(store))
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn memory_store_conforms_on_several_threads() {
    store_suite::assert_conforms(|| async {
        let store = MemoryStore::new();
        Subject::new(Arc::new(store.clone()), Arc::new(store))
    })
    .await;
}

#[tokio::test]
async fn a_counting_faulty_store_conforms() {
    store_suite::assert_conforms(|| async {
        let store = MemoryStore::new();
        Subject::new(
            Arc::new(FaultyStore::counting(Arc::new(store.clone()))),
            Arc::new(FaultyStore::counting(Arc::new(store))),
        )
    })
    .await;
}

/// The suite is not vacuous: a store that breaks one rule fails exactly the checks of that rule.
#[tokio::test]
async fn the_suite_finds_a_store_that_breaks_the_rules() {
    let failures =
        store_suite::run(|| async { Subject::single(Arc::new(Forgetful::default())) }).await;
    let failed: Vec<&str> = failures.iter().map(|failure| failure.check).collect();
    assert!(failed.contains(&"lease"), "{failures:#?}");
    assert!(failed.contains(&"handles_share_data"), "{failures:#?}");
    assert!(!failed.contains(&"event_log"), "{failures:#?}");
    assert!(failed.len() < CHECKS.len(), "{failures:#?}");
    for failure in &failures {
        assert!(CHECKS.contains(&failure.check));
        assert!(!failure.message.is_empty());
    }
}

/// A `MemoryStore` that ignores every lease: commits are forced and `acquire` takes the lease
/// from whoever holds it.
#[derive(Default)]
struct Forgetful {
    inner: MemoryStore,
}

#[async_trait::async_trait]
impl Store for Forgetful {
    async fn create(
        &self,
        commit: reins_core::store::Commit,
    ) -> Result<u64, reins_core::store::StoreError> {
        self.inner.create(commit).await
    }

    async fn load(
        &self,
        run: &reins_protocol::ident::RunId,
    ) -> Result<Option<reins_core::store::StoredRun>, reins_core::store::StoreError> {
        self.inner.load(run).await
    }

    async fn commit(
        &self,
        mut commit: reins_core::store::Commit,
    ) -> Result<u64, reins_core::store::StoreError> {
        commit.force = true;
        self.inner.commit(commit).await
    }

    async fn events(
        &self,
        run: &reins_protocol::ident::RunId,
        after: u64,
        limit: usize,
    ) -> Result<Vec<serde_json::Value>, reins_core::store::StoreError> {
        self.inner.events(run, after, limit).await
    }

    async fn effect(
        &self,
        run: &reins_protocol::ident::RunId,
        effect: &reins_protocol::ident::EffectId,
    ) -> Result<Option<reins_core::store::EffectRecord>, reins_core::store::StoreError> {
        self.inner.effect(run, effect).await
    }

    async fn artifact(
        &self,
        run: &reins_protocol::ident::RunId,
        reference: &str,
    ) -> Result<Option<reins_core::store::ArtifactRecord>, reins_core::store::StoreError> {
        self.inner.artifact(run, reference).await
    }

    async fn put_artifact(
        &self,
        run: &reins_protocol::ident::RunId,
        artifact: reins_core::store::ArtifactRecord,
    ) -> Result<(), reins_core::store::StoreError> {
        self.inner.put_artifact(run, artifact).await
    }

    async fn acquire(
        &self,
        run: &reins_protocol::ident::RunId,
        owner: &str,
        now_ms: u64,
        until_ms: u64,
    ) -> Result<u64, reins_core::store::StoreError> {
        let holder = self
            .inner
            .load(run)
            .await?
            .and_then(|stored| stored.lease)
            .map(|lease| lease.owner);
        if let Some(holder) = holder {
            self.inner.release(run, &holder).await?;
        }
        self.inner.acquire(run, owner, now_ms, until_ms).await
    }

    async fn release(
        &self,
        run: &reins_protocol::ident::RunId,
        owner: &str,
    ) -> Result<(), reins_core::store::StoreError> {
        self.inner.release(run, owner).await
    }

    async fn runs(
        &self,
    ) -> Result<Vec<reins_protocol::ident::RunId>, reins_core::store::StoreError> {
        self.inner.runs().await
    }
}

/// The retention checks (revision 1.4) are not vacuous either: a store that claims to delete
/// runs but keeps them fails exactly the checks that delete, and one whose `final_runs` ignores
/// the end time fails exactly the check of `final_runs`.
#[tokio::test]
async fn the_suite_finds_a_store_that_breaks_the_retention_rules() {
    let failures = store_suite::run(|| async {
        let store = MemoryStore::new();
        Subject::new(
            Arc::new(Bent::new(store.clone(), Bend::Hoarding)),
            Arc::new(Bent::new(store, Bend::Hoarding)),
        )
    })
    .await;
    let failed: Vec<&str> = failures.iter().map(|failure| failure.check).collect();
    assert_eq!(
        failed,
        [
            "delete_run_removes_everything_of_a_final_run",
            "delete_run_refuses_a_running_run",
            "delete_run_is_idempotent",
            "reclaim_keeps_every_run"
        ],
        "{failures:#?}"
    );

    let failures = store_suite::run(|| async {
        let store = MemoryStore::new();
        Subject::new(
            Arc::new(Bent::new(store.clone(), Bend::Unbounded)),
            Arc::new(Bent::new(store, Bend::Unbounded)),
        )
    })
    .await;
    let failed: Vec<&str> = failures.iter().map(|failure| failure.check).collect();
    assert_eq!(failed, ["final_runs_pages_by_end_time"], "{failures:#?}");
}

/// The check of child-run records (revision 1.4) is not vacuous: a store that keeps only the
/// members of a record it knew before child runs fails exactly that check.
#[tokio::test]
async fn the_suite_finds_a_store_that_drops_the_members_of_child_runs() {
    let failures = store_suite::run(|| async {
        let store = MemoryStore::new();
        Subject::new(
            Arc::new(Bent::new(store.clone(), Bend::Dated)),
            Arc::new(Bent::new(store, Bend::Dated)),
        )
    })
    .await;
    let failed: Vec<&str> = failures.iter().map(|failure| failure.check).collect();
    assert_eq!(failed, ["child_run_records_round_trip"], "{failures:#?}");
}

/// How a [`Bent`] store breaks a retention rule.
#[derive(Clone, Copy)]
enum Bend {
    /// `delete_run` succeeds and deletes nothing.
    Hoarding,
    /// `final_runs` lists every final run, whenever it ended.
    Unbounded,
    /// Records lose the members of child runs (`parent`, `children`, `child_usage`) when they
    /// are written.
    Dated,
}

/// A `MemoryStore` with one retention rule broken.
struct Bent {
    inner: MemoryStore,
    bend: Bend,
}

impl Bent {
    fn new(inner: MemoryStore, bend: Bend) -> Self {
        Self { inner, bend }
    }

    fn written(&self, mut commit: reins_core::store::Commit) -> reins_core::store::Commit {
        if let (Bend::Dated, Some(record)) = (self.bend, commit.record.as_object_mut()) {
            for member in ["parent", "children", "child_usage"] {
                record.remove(member);
            }
        }
        commit
    }
}

#[async_trait::async_trait]
impl Store for Bent {
    async fn create(
        &self,
        commit: reins_core::store::Commit,
    ) -> Result<u64, reins_core::store::StoreError> {
        self.inner.create(self.written(commit)).await
    }

    async fn load(
        &self,
        run: &reins_protocol::ident::RunId,
    ) -> Result<Option<reins_core::store::StoredRun>, reins_core::store::StoreError> {
        self.inner.load(run).await
    }

    async fn commit(
        &self,
        commit: reins_core::store::Commit,
    ) -> Result<u64, reins_core::store::StoreError> {
        self.inner.commit(self.written(commit)).await
    }

    async fn events(
        &self,
        run: &reins_protocol::ident::RunId,
        after: u64,
        limit: usize,
    ) -> Result<Vec<serde_json::Value>, reins_core::store::StoreError> {
        self.inner.events(run, after, limit).await
    }

    async fn effect(
        &self,
        run: &reins_protocol::ident::RunId,
        effect: &reins_protocol::ident::EffectId,
    ) -> Result<Option<reins_core::store::EffectRecord>, reins_core::store::StoreError> {
        self.inner.effect(run, effect).await
    }

    async fn artifact(
        &self,
        run: &reins_protocol::ident::RunId,
        reference: &str,
    ) -> Result<Option<reins_core::store::ArtifactRecord>, reins_core::store::StoreError> {
        self.inner.artifact(run, reference).await
    }

    async fn put_artifact(
        &self,
        run: &reins_protocol::ident::RunId,
        artifact: reins_core::store::ArtifactRecord,
    ) -> Result<(), reins_core::store::StoreError> {
        self.inner.put_artifact(run, artifact).await
    }

    async fn acquire(
        &self,
        run: &reins_protocol::ident::RunId,
        owner: &str,
        now_ms: u64,
        until_ms: u64,
    ) -> Result<u64, reins_core::store::StoreError> {
        self.inner.acquire(run, owner, now_ms, until_ms).await
    }

    async fn release(
        &self,
        run: &reins_protocol::ident::RunId,
        owner: &str,
    ) -> Result<(), reins_core::store::StoreError> {
        self.inner.release(run, owner).await
    }

    async fn runs(
        &self,
    ) -> Result<Vec<reins_protocol::ident::RunId>, reins_core::store::StoreError> {
        self.inner.runs().await
    }

    async fn final_runs(
        &self,
        ended_before_ms: u64,
        after: Option<&reins_protocol::ident::RunId>,
        limit: usize,
    ) -> Result<reins_core::store::FinalRuns, reins_core::store::StoreError> {
        let bound = match self.bend {
            Bend::Unbounded => u64::MAX,
            Bend::Hoarding | Bend::Dated => ended_before_ms,
        };
        self.inner.final_runs(bound, after, limit).await
    }

    async fn delete_run(
        &self,
        run: &reins_protocol::ident::RunId,
    ) -> Result<(), reins_core::store::StoreError> {
        match self.bend {
            Bend::Hoarding => Ok(()),
            Bend::Unbounded | Bend::Dated => self.inner.delete_run(run).await,
        }
    }
}
