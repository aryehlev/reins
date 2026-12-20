//! Failure injection for stores.
//!
//! [`FaultyStore`] wraps a [`Store`] and breaks at one chosen persistence boundary: the n-th
//! write (`create`, `commit`, `put_artifact`, `delete_run` or `reclaim`, counted from 1). With
//! [`Fault::Fail`] the write is refused before it takes effect; with [`Fault::Crash`] it takes
//! effect but its caller never learns so, as when a process dies between the database's commit
//! and its reply. Either way the store then refuses every further operation, like a database
//! connection that went away with its process. A fresh engine over the wrapped store then
//! recovers the run (section 10.3).
//!
//! Without a fault the wrapper only counts writes, which tells a test how many boundaries a run
//! has.
//!
//! [`store_suite`] is a conformance suite for store implementations: it checks every behaviour
//! [`MemoryStore`](crate::store::MemoryStore) guarantees against any [`Store`].
//! [`workspace_suite`] does the same for workspace providers, and [`revision_of_files`] names the
//! revision of files without writing identifiers down.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use reins_protocol::ident::{EffectId, RunId};
use serde_json::Value;

use crate::store::{
    ArtifactRecord, Commit, EffectRecord, FinalRuns, Reclaimed, Store, StoreError, StoredRun,
};

pub mod store_suite;
pub mod workspace_suite;

/// The revision identifier of files given as path and UTF-8 text, every one a regular file: what
/// a [`MemoryWorkspace`](crate::workspace::MemoryWorkspace) with these files reports, and a
/// directory workspace with these regular files too. Tests compare revisions with it instead of
/// writing identifiers down.
pub fn revision_of_files(files: &[(&str, &str)]) -> reins_protocol::ident::RevisionId {
    let hexes: Vec<String> = files
        .iter()
        .map(|(_, content)| crate::hash::sha256_hex(content.as_bytes()))
        .collect();
    crate::workspace::tree_revision(
        files
            .iter()
            .zip(&hexes)
            .map(|((path, _), hex)| (*path, crate::workspace::TreeKind::File, hex.as_str())),
    )
}

/// How a [`FaultyStore`] breaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// The write is refused and has no effect.
    Fail,
    /// The write takes effect, but its caller receives an error.
    Crash,
}

/// A store that breaks at one write. See the module documentation.
pub struct FaultyStore {
    inner: Arc<dyn Store>,
    fault: Option<(usize, Fault)>,
    writes: AtomicUsize,
    dead: AtomicBool,
}

impl std::fmt::Debug for FaultyStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FaultyStore")
            .field("fault", &self.fault)
            .field("writes", &self.writes())
            .field("tripped", &self.tripped())
            .finish()
    }
}

impl FaultyStore {
    /// A wrapper that only counts writes.
    pub fn counting(inner: Arc<dyn Store>) -> Self {
        Self {
            inner,
            fault: None,
            writes: AtomicUsize::new(0),
            dead: AtomicBool::new(false),
        }
    }

    /// A wrapper that breaks at the `n`-th write (from 1) in the way `fault` says.
    pub fn new(inner: Arc<dyn Store>, n: usize, fault: Fault) -> Self {
        Self {
            inner,
            fault: Some((n.max(1), fault)),
            writes: AtomicUsize::new(0),
            dead: AtomicBool::new(false),
        }
    }

    /// The number of writes attempted so far, including the one that broke.
    pub fn writes(&self) -> usize {
        self.writes.load(Ordering::SeqCst)
    }

    /// Whether the fault happened.
    pub fn tripped(&self) -> bool {
        self.dead.load(Ordering::SeqCst)
    }

    fn alive(&self) -> Result<(), StoreError> {
        if self.tripped() {
            Err(StoreError::Unavailable(
                "the store went away with its process".into(),
            ))
        } else {
            Ok(())
        }
    }

    /// Run one write through the fault.
    async fn write<T, F>(&self, write: F) -> Result<T, StoreError>
    where
        F: std::future::Future<Output = Result<T, StoreError>>,
    {
        self.alive()?;
        let n = self.writes.fetch_add(1, Ordering::SeqCst) + 1;
        match self.fault {
            Some((at, Fault::Fail)) if at == n => {
                self.dead.store(true, Ordering::SeqCst);
                Err(StoreError::Unavailable(format!(
                    "injected failure before write {n}"
                )))
            }
            Some((at, Fault::Crash)) if at == n => {
                let _ = write.await;
                self.dead.store(true, Ordering::SeqCst);
                Err(StoreError::Unavailable(format!(
                    "injected crash after write {n}"
                )))
            }
            _ => write.await,
        }
    }
}

#[async_trait]
impl Store for FaultyStore {
    async fn create(&self, commit: Commit) -> Result<u64, StoreError> {
        self.write(self.inner.create(commit)).await
    }

    async fn load(&self, run: &RunId) -> Result<Option<StoredRun>, StoreError> {
        self.alive()?;
        self.inner.load(run).await
    }

    async fn commit(&self, commit: Commit) -> Result<u64, StoreError> {
        self.write(self.inner.commit(commit)).await
    }

    async fn events(
        &self,
        run: &RunId,
        after: u64,
        limit: usize,
    ) -> Result<Vec<Value>, StoreError> {
        self.alive()?;
        self.inner.events(run, after, limit).await
    }

    async fn effect(
        &self,
        run: &RunId,
        effect: &EffectId,
    ) -> Result<Option<EffectRecord>, StoreError> {
        self.alive()?;
        self.inner.effect(run, effect).await
    }

    async fn artifact(
        &self,
        run: &RunId,
        reference: &str,
    ) -> Result<Option<ArtifactRecord>, StoreError> {
        self.alive()?;
        self.inner.artifact(run, reference).await
    }

    async fn put_artifact(&self, run: &RunId, artifact: ArtifactRecord) -> Result<(), StoreError> {
        self.write(self.inner.put_artifact(run, artifact)).await
    }

    async fn acquire(
        &self,
        run: &RunId,
        owner: &str,
        now_ms: u64,
        until_ms: u64,
    ) -> Result<u64, StoreError> {
        self.alive()?;
        self.inner.acquire(run, owner, now_ms, until_ms).await
    }

    async fn release(&self, run: &RunId, owner: &str) -> Result<(), StoreError> {
        self.alive()?;
        self.inner.release(run, owner).await
    }

    async fn runs(&self) -> Result<Vec<RunId>, StoreError> {
        self.alive()?;
        self.inner.runs().await
    }

    async fn final_runs(
        &self,
        ended_before_ms: u64,
        after: Option<&RunId>,
        limit: usize,
    ) -> Result<FinalRuns, StoreError> {
        self.alive()?;
        self.inner.final_runs(ended_before_ms, after, limit).await
    }

    async fn delete_run(&self, run: &RunId) -> Result<(), StoreError> {
        self.write(self.inner.delete_run(run)).await
    }

    async fn reclaim(&self, pages: u32) -> Result<Reclaimed, StoreError> {
        self.write(self.inner.reclaim(pages)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{LeaseChange, MemoryStore};
    use serde_json::json;

    fn create(run: &RunId) -> Commit {
        Commit {
            run: run.clone(),
            owner: "a".into(),
            expected_version: 0,
            now_ms: 0,
            record: json!({}),
            events: vec![json!({"seq": 1})],
            effects: Vec::new(),
            artifacts: Vec::new(),
            lease: LeaseChange::Keep,
            force: false,
        }
    }

    #[tokio::test]
    async fn a_failed_write_has_no_effect_and_a_crashed_one_does() {
        let run = RunId::new("r").unwrap();
        let memory = MemoryStore::new();
        let failing = FaultyStore::new(Arc::new(memory.clone()), 1, Fault::Fail);
        assert!(matches!(
            failing.create(create(&run)).await,
            Err(StoreError::Unavailable(_))
        ));
        assert!(failing.tripped());
        assert!(memory.load(&run).await.unwrap().is_none());
        assert!(
            failing.load(&run).await.is_err(),
            "the store is gone after the fault"
        );

        let crashing = FaultyStore::new(Arc::new(memory.clone()), 1, Fault::Crash);
        assert!(crashing.create(create(&run)).await.is_err());
        assert_eq!(memory.load(&run).await.unwrap().unwrap().version, 1);

        let counting = FaultyStore::counting(Arc::new(MemoryStore::new()));
        counting.create(create(&run)).await.unwrap();
        assert_eq!((counting.writes(), counting.tripped()), (1, false));
    }
}
