//! Durable state of runs behind a narrow transactional interface (specification section 10.3).
//!
//! Everything the engine needs to continue a run in another process goes through [`Store`]:
//!
//! * the **run record**, one serialisable JSON document per run ([`crate::record::RunRecord`]),
//!   replaced as a whole by each commit under a compare-and-swap on its `version`;
//! * the **event log**, durable events in `seq` order without gaps;
//! * **effect records**, one per effect ID, which hold at most one result;
//! * **artifacts**, content-addressed blobs scoped to the run;
//! * an **ownership lease**, so that at most one live engine executes a run.
//!
//! Each [`Commit`] is one atomic transaction: the record, the events, the effect records and the
//! artifacts of a commit become visible together or not at all. The engine commits exactly at the
//! boundaries of section 10.3: decision and intent together, the started mark, result and next
//! event together, and every change a host operation makes.
//!
//! Only plain data crosses the trait: JSON values, strings and integers. A SQL implementation maps
//! it to four tables (runs, events, effects, artifacts) and one transaction per commit.
//! [`MemoryStore`] keeps everything in memory; it is cheap to clone and shareable between
//! engines, which is how tests simulate a restart of the process.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use reins_protocol::common::{ArtifactKind, ArtifactRef, RunStatus};
use reins_protocol::ident::{CallId, EffectId, RunId};
use reins_protocol::ErrorObject;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::errors;

/// Why a store operation failed.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum StoreError {
    /// `create` for a run that exists.
    #[error("the run {0} exists")]
    RunExists(RunId),
    /// The run is not in the store.
    #[error("the run {0} is not in the store")]
    NotFound(RunId),
    /// The compare-and-swap failed: someone else committed in between.
    #[error("the run was changed concurrently: expected version {expected}, found {actual}")]
    VersionMismatch {
        /// The version the commit was based on.
        expected: u64,
        /// The version in the store.
        actual: u64,
    },
    /// Another live owner holds the lease of the run.
    #[error("the run is owned by another process")]
    Owned,
    /// The commit breaks an invariant of the store (a gap in `seq`, a second result for an
    /// effect, different content under one artifact reference). Nothing was changed.
    #[error("the commit was rejected: {0}")]
    Rejected(String),
    /// The store cannot be reached or failed. Whether the commit took effect is unknown to the
    /// caller; the engine stops driving the run and recovers it from the store later.
    #[error("the store is unavailable: {0}")]
    Unavailable(String),
}

impl StoreError {
    /// The structured error a host receives when a store operation fails.
    pub fn to_error(&self, run: &RunId) -> ErrorObject {
        match self {
            StoreError::RunExists(_) => {
                errors::conflict("run_exists", run.as_str(), format!("the run {run} exists"))
            }
            StoreError::NotFound(_) => errors::not_found("run", "run", run.as_str()),
            StoreError::Owned => errors::conflict(
                "run_owned",
                run.as_str(),
                format!("another process owns the run {run}"),
            ),
            // Another process committed between this engine's read and its write: the reason the
            // specification has for that is `run_owned` (section 4.3 lists no other).
            StoreError::VersionMismatch { .. } => errors::conflict(
                "run_owned",
                run.as_str(),
                format!("another process changed the run {run} meanwhile"),
            ),
            // Transient by nature: the same request may succeed later.
            StoreError::Unavailable(_) => {
                errors::internal(format!("the store failed: {self}")).with_retryable(true)
            }
            other => errors::internal(format!("the store failed: {other}")),
        }
    }
}

/// The ownership lease of a run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lease {
    /// An identifier of the owning engine, unique per engine instance.
    pub owner: String,
    /// When the lease runs out unless renewed, in milliseconds since the Unix epoch.
    pub expires_at_ms: u64,
}

/// What a commit does to the lease.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LeaseChange {
    /// Hold (take or renew) the lease until the given time.
    Hold {
        /// Expiry in milliseconds since the Unix epoch.
        until_ms: u64,
    },
    /// Give the lease up: the run waits or has ended, and any engine may take it.
    Release,
    /// Leave the lease as it is.
    Keep,
}

/// The small part of a stored run that readers poll: enough to tell whether a run changed, and
/// its status, without reading the whole record.
#[derive(Clone, Debug, PartialEq)]
pub struct RunHead {
    /// The version (see [`StoredRun::version`]).
    pub version: u64,
    /// The `seq` of the last durable event.
    pub seq: u64,
    /// The member `status` of the record.
    pub status: Option<RunStatus>,
    /// The lease, when one was taken and not released.
    pub lease: Option<Lease>,
}

impl RunHead {
    /// The head of a stored run.
    pub fn of(stored: &StoredRun) -> Self {
        Self {
            version: stored.version,
            seq: stored.seq,
            status: record_status(&stored.record),
            lease: stored.lease.clone(),
        }
    }
}

/// The member `status` of a stored record.
pub fn record_status(record: &Value) -> Option<RunStatus> {
    record
        .get("status")
        .and_then(|status| serde_json::from_value(status.clone()).ok())
}

/// The member `ended_ms` of a stored record: when the run became final (revision 1.4). `None`
/// for a run that has not ended, and for one that ended before the member existed.
pub fn record_ended_ms(record: &Value) -> Option<u64> {
    record.get("ended_ms").and_then(Value::as_u64)
}

/// One page of [`Store::final_runs`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct FinalRuns {
    /// Final runs that ended before the bound, in run ID order, after the cursor.
    pub runs: Vec<RunId>,
    /// Where the listing goes on: the `after` of the next page. `None` when this page reached
    /// the last run. A page can hold fewer runs than the limit, even none, and still go on (a
    /// store without an index of end times looks at a bounded number of runs per page).
    pub next: Option<RunId>,
}

impl FinalRuns {
    /// A page of `runs` that goes on after `next`.
    pub fn new(runs: Vec<RunId>, next: Option<RunId>) -> Self {
        Self { runs, next }
    }

    /// A page of an indexed listing asked for at most `limit` runs: a full page goes on after
    /// its last run, a shorter one is the last.
    pub fn of(runs: Vec<RunId>, limit: usize) -> Self {
        let next = if limit > 0 && runs.len() >= limit {
            runs.last().cloned()
        } else {
            None
        };
        Self { runs, next }
    }
}

/// What [`Store::reclaim`] gave back.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Reclaimed {
    /// Pages of storage returned to the file system.
    pub pages: u64,
}

impl Reclaimed {
    /// `pages` pages returned.
    pub fn new(pages: u64) -> Self {
        Self { pages }
    }
}

/// Whether a run may be reclaimed by retention (section 10.3, revision 1.4): it exists and is
/// final. A sweeper asks this before it releases a run's workspaces or deletes the run.
///
/// Runs are reclaimed by tree (revision 1.4): a child run whose parent's record exists is kept
/// (its parent's `join` reads its final record, and the parent's tree goes as a whole), and a
/// run with children is eligible only once every run of its tree has ended. A child whose
/// parent's record is gone is a root. A sweeper deletes an eligible root's tree with
/// [`descendants`], deepest first, then the root.
pub async fn eligible(store: &dyn Store, run: &RunId) -> Result<bool, StoreError> {
    let final_head = store
        .head(run)
        .await?
        .is_some_and(|head| head.status.is_some_and(RunStatus::is_final));
    if !final_head {
        return Ok(false);
    }
    let Some(stored) = store.load(run).await? else {
        return Ok(false);
    };
    if let Some(parent) = parent_of(&stored.record) {
        if store.head(&parent).await?.is_some() {
            return Ok(false);
        }
    }
    for descendant in descendants(store, run).await? {
        let ended = store
            .head(&descendant)
            .await?
            .is_none_or(|head| head.status.is_some_and(RunStatus::is_final));
        if !ended {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Every run of the tree under `run` that exists in the store, children before their parents
/// and siblings in the order of the parent's `children` (revision 1.4): the order in which a
/// sweeper deletes them before `run` itself. Planned children that were never created are not
/// listed, nor is a run under a child's identifier whose record does not name its parent (a
/// run that is not that child). Empty for a run without children or a run that is not stored.
pub async fn descendants(store: &dyn Store, run: &RunId) -> Result<Vec<RunId>, StoreError> {
    let mut found = Vec::new();
    let mut seen = std::collections::HashSet::from([run.clone()]);
    // Depth first, iteratively: (run, its children not yet visited).
    let mut stack = vec![(run.clone(), children_of(store, run).await?, 0usize)];
    while let Some((current, children, next)) = stack.last_mut() {
        let Some(child) = children.get(*next).cloned() else {
            let (done, _, _) = stack.pop().expect("the stack is not empty");
            if &done != run {
                found.push(done);
            }
            continue;
        };
        *next += 1;
        let current = current.clone();
        if !seen.insert(child.clone()) {
            continue;
        }
        let Some(stored) = store.load(&child).await? else {
            continue;
        };
        if parent_of(&stored.record) != Some(current) {
            continue;
        }
        let grandchildren = child_runs(&stored.record);
        stack.push((child, grandchildren, 0));
    }
    Ok(found)
}

/// Whether `run` is a descendant of `ancestor`: walking up from `run`, each run's record names
/// its parent and that parent's record lists it among its children, until `ancestor` (at most
/// 1024 levels). False for `run` equal to `ancestor`, and for a run that is not stored.
pub async fn is_descendant(
    store: &dyn Store,
    ancestor: &RunId,
    run: &RunId,
) -> Result<bool, StoreError> {
    let mut current = run.clone();
    for _ in 0..1024 {
        let Some(stored) = store.load(&current).await? else {
            return Ok(false);
        };
        let Some(parent) = parent_of(&stored.record) else {
            return Ok(false);
        };
        if !children_of(store, &parent).await?.contains(&current) {
            return Ok(false);
        }
        if &parent == ancestor {
            return Ok(true);
        }
        current = parent;
    }
    Ok(false)
}

/// The parent a stored record names, if any.
fn parent_of(record: &Value) -> Option<RunId> {
    record.get("parent")?.get("run")?.as_str()?.parse().ok()
}

/// The children a stored record lists, in order.
fn child_runs(record: &Value) -> Vec<RunId> {
    record
        .get("children")
        .and_then(Value::as_array)
        .map(|children| {
            children
                .iter()
                .filter_map(|child| child.get("run")?.as_str()?.parse().ok())
                .collect()
        })
        .unwrap_or_default()
}

async fn children_of(store: &dyn Store, run: &RunId) -> Result<Vec<RunId>, StoreError> {
    Ok(store
        .load(run)
        .await?
        .map(|stored| child_runs(&stored.record))
        .unwrap_or_default())
}

/// A run as stored.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredRun {
    /// The run.
    pub run: RunId,
    /// The version, incremented by every commit; the compare-and-swap token.
    pub version: u64,
    /// The run record.
    pub record: Value,
    /// The `seq` of the last durable event.
    pub seq: u64,
    /// The lease, when one was taken and not released.
    pub lease: Option<Lease>,
}

/// What is recorded about one effect.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EffectRecord {
    /// The effect ID, `<run>/<revision>`.
    pub effect: EffectId,
    /// The revision whose decision proposed the action.
    pub revision: u64,
    /// The action type.
    pub action: String,
    /// The action's name (model role or tool), when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The call of the last started attempt: the durable started mark.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started: Option<CallId>,
    /// The recorded outcome: `{"value": …}` or `{"error": …}`. At most one per effect.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
}

/// A stored artifact.
#[derive(Clone, Debug, PartialEq)]
pub struct ArtifactRecord {
    /// The descriptor, with the reference, kind, size, media type and digest.
    pub descriptor: ArtifactRef,
    /// The bytes.
    pub content: Vec<u8>,
}

impl ArtifactRecord {
    /// A content-addressed artifact: its reference is the kind followed by the first 16
    /// hexadecimal digits of the SHA-256 of the content, so equal content stored twice is one
    /// artifact and a re-execution after a restart produces the same reference.
    pub fn new(kind: ArtifactKind, media_type: Option<&str>, content: Vec<u8>) -> Self {
        let hex = crate::hash::sha256_hex(&content);
        let descriptor = ArtifactRef {
            reference: crate::ids::id(format!("{}_{}", kind.as_str(), &hex[..16])),
            kind,
            bytes: content.len() as u64,
            media_type: media_type.map(str::to_owned),
            digest: Some(crate::hash::digest(&content)),
        };
        Self {
            descriptor,
            content,
        }
    }

    /// A JSON value as an artifact of kind `json`.
    pub fn json(value: &Value) -> Self {
        Self::new(
            ArtifactKind::Json,
            Some("application/json"),
            serde_json::to_vec(value).unwrap_or_default(),
        )
    }
}

/// One atomic transaction.
#[derive(Clone, Debug, PartialEq)]
pub struct Commit {
    /// The run.
    pub run: RunId,
    /// The engine that commits. The commit fails with [`StoreError::Owned`] when another owner
    /// holds an unexpired lease, unless `force` is set.
    pub owner: String,
    /// The version the commit is based on; 0 for [`Store::create`].
    pub expected_version: u64,
    /// The time of the commit, for the lease check.
    pub now_ms: u64,
    /// The new run record.
    pub record: Value,
    /// Durable events to append, each with its `seq`. They must continue the log without a gap.
    pub events: Vec<Value>,
    /// Effect records to write. A record whose stored version has a result cannot change.
    pub effects: Vec<EffectRecord>,
    /// Artifacts to store. Storing the same content under the same reference again is a no-op.
    pub artifacts: Vec<ArtifactRecord>,
    /// What happens to the lease.
    pub lease: LeaseChange,
    /// Commit even if another owner holds the lease (used by `cancel`, which takes effect on a
    /// stored run without recovering it). The version check still applies.
    pub force: bool,
}

/// Durable state of runs. See the module documentation.
#[async_trait]
pub trait Store: Send + Sync {
    /// Create a run: the first commit, with `expected_version` 0. Fails with
    /// [`StoreError::RunExists`] when the run exists. Returns the new version (1).
    async fn create(&self, commit: Commit) -> Result<u64, StoreError>;

    /// Load a run.
    async fn load(&self, run: &RunId) -> Result<Option<StoredRun>, StoreError>;

    /// The version, last `seq`, status and lease of a run, without the record. Readers that wait
    /// for a change poll this. The default loads the whole run; a store with a status column
    /// answers it from one row.
    async fn head(&self, run: &RunId) -> Result<Option<RunHead>, StoreError> {
        Ok(self.load(run).await?.as_ref().map(RunHead::of))
    }

    /// Apply one atomic commit. Returns the new version.
    async fn commit(&self, commit: Commit) -> Result<u64, StoreError>;

    /// Durable events with `seq` greater than `after`, in order, at most `limit`.
    async fn events(&self, run: &RunId, after: u64, limit: usize)
        -> Result<Vec<Value>, StoreError>;

    /// The record of one effect.
    async fn effect(
        &self,
        run: &RunId,
        effect: &EffectId,
    ) -> Result<Option<EffectRecord>, StoreError>;

    /// An artifact of the run.
    async fn artifact(
        &self,
        run: &RunId,
        reference: &str,
    ) -> Result<Option<ArtifactRecord>, StoreError>;

    /// Store an artifact outside a commit: content-addressed, so storing it again is a no-op.
    /// Used for the diffs of a partial result, which a host may read while the run is active.
    ///
    /// A store may refuse ([`StoreError::Rejected`]) an artifact whose descriptor contradicts its
    /// content (`bytes`, a SHA-256 `digest`), here and in a commit, so that it can verify what it
    /// reads back; [`ArtifactRecord::new`] always describes its content truthfully.
    async fn put_artifact(&self, run: &RunId, artifact: ArtifactRecord) -> Result<(), StoreError>;

    /// Take or renew the lease of a run for `owner` until `until_ms`. Fails with
    /// [`StoreError::Owned`] when another owner holds a lease that has not expired at `now_ms`.
    /// Returns the current version.
    async fn acquire(
        &self,
        run: &RunId,
        owner: &str,
        now_ms: u64,
        until_ms: u64,
    ) -> Result<u64, StoreError>;

    /// Give up the lease when `owner` holds it.
    async fn release(&self, run: &RunId, owner: &str) -> Result<(), StoreError>;

    /// Every run in the store.
    async fn runs(&self) -> Result<Vec<RunId>, StoreError>;

    /// The runs that are not in a final state: what a process recovers when it starts. The
    /// default reads the head of every run; a store with a status column (or an index of active
    /// runs) answers it without touching ended runs.
    async fn active_runs(&self) -> Result<Vec<RunId>, StoreError> {
        let mut active = Vec::new();
        for run in self.runs().await? {
            if let Some(head) = self.head(&run).await? {
                if !head.status.is_some_and(RunStatus::is_final) {
                    active.push(run);
                }
            }
        }
        Ok(active)
    }

    /// Final runs that ended before `ended_before_ms` (their record's `ended_ms`, see
    /// [`record_ended_ms`]), in run ID order after `after`, at most `limit`, and where the
    /// listing goes on ([`FinalRuns::next`]): what retention reclaims (section 10.3, revision
    /// 1.4). A final run whose record has no `ended_ms` is never listed. Following `next` from
    /// `None` until it is `None` lists every run that qualified throughout.
    ///
    /// A store used with retention should answer from an index of end times, reading O(`limit`)
    /// runs per page (as SQLite and [`MemoryStore`] do). The default has no index: it lists
    /// `runs()` and reads the head, and the record when final, of at most `limit` runs after
    /// `after`, so one page costs at most `limit` heads and `limit` records however many runs
    /// the store holds, and a page can be short or empty while `next` goes on.
    async fn final_runs(
        &self,
        ended_before_ms: u64,
        after: Option<&RunId>,
        limit: usize,
    ) -> Result<FinalRuns, StoreError> {
        if limit == 0 {
            return Ok(FinalRuns::default());
        }
        let mut runs = self.runs().await?;
        runs.retain(|run| after.is_none_or(|after| run > after));
        runs.sort();
        let more = runs.len() > limit;
        runs.truncate(limit);
        let mut found = Vec::new();
        for run in &runs {
            let ended = self
                .head(run)
                .await?
                .is_some_and(|head| head.status.is_some_and(RunStatus::is_final));
            if !ended {
                continue;
            }
            let Some(stored) = self.load(run).await? else {
                continue;
            };
            if record_ended_ms(&stored.record).is_some_and(|ended_ms| ended_ms < ended_before_ms) {
                found.push(run.clone());
            }
        }
        let next = if more { runs.pop() } else { None };
        Ok(FinalRuns::new(found, next))
    }

    /// Delete a final run with its events, effect records and artifacts, atomically: afterwards
    /// it is not found (section 10.3, revision 1.4). A run that is not final is refused with
    /// [`StoreError::Rejected`] and kept; a run that does not exist is not an error, so a
    /// deletion can be repeated. The default refuses: the store does not delete runs.
    async fn delete_run(&self, _run: &RunId) -> Result<(), StoreError> {
        Err(StoreError::Rejected(
            "this store does not delete runs".into(),
        ))
    }

    /// Return up to `pages` pages of storage that deleted runs left free to the file system.
    /// Never changes what any run holds. The default returns nothing: a store in memory frees
    /// what it deletes at once.
    async fn reclaim(&self, _pages: u32) -> Result<Reclaimed, StoreError> {
        Ok(Reclaimed::default())
    }
}

#[derive(Default)]
struct StoredState {
    version: u64,
    record: Value,
    events: Vec<Value>,
    effects: BTreeMap<String, EffectRecord>,
    artifacts: HashMap<String, ArtifactRecord>,
    lease: Option<Lease>,
}

/// A [`Store`] in memory. Clones share the same data, so two engines built with clones of one
/// `MemoryStore` see the same runs, as two processes would with one database.
#[derive(Clone, Default)]
pub struct MemoryStore {
    runs: Arc<Mutex<BTreeMap<String, StoredState>>>,
}

impl std::fmt::Debug for MemoryStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MemoryStore")
            .field("runs", &self.lock().len())
            .finish()
    }
}

impl MemoryStore {
    /// An empty store.
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<String, StoredState>> {
        self.runs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Every effect record of a run, in effect ID order. For tests and inspection.
    pub fn effects(&self, run: &RunId) -> Vec<EffectRecord> {
        self.lock()
            .get(run.as_str())
            .map(|state| state.effects.values().cloned().collect())
            .unwrap_or_default()
    }
}

fn check_lease(state: &StoredState, owner: &str, now_ms: u64) -> Result<(), StoreError> {
    match &state.lease {
        Some(lease) if lease.owner != owner && lease.expires_at_ms > now_ms => {
            Err(StoreError::Owned)
        }
        _ => Ok(()),
    }
}

fn apply(state: &mut StoredState, commit: Commit) -> Result<u64, StoreError> {
    // Check everything before changing anything: the commit is atomic.
    for (next, event) in (state.events.len() as u64..).zip(commit.events.iter()) {
        let seq = event.get("seq").and_then(Value::as_u64);
        if seq != Some(next + 1) {
            return Err(StoreError::Rejected(format!(
                "event seq {seq:?} does not continue the log at {next}"
            )));
        }
    }
    for effect in &commit.effects {
        if let Some(known) = state.effects.get(effect.effect.as_str()) {
            if known.result.is_some() && known != effect {
                return Err(StoreError::Rejected(format!(
                    "the effect {} already has a result",
                    effect.effect
                )));
            }
        }
    }
    for artifact in &commit.artifacts {
        if let Some(known) = state.artifacts.get(artifact.descriptor.reference.as_str()) {
            if known.content != artifact.content {
                return Err(StoreError::Rejected(format!(
                    "the artifact {} exists with other content",
                    artifact.descriptor.reference
                )));
            }
        }
    }
    state.version += 1;
    state.record = commit.record;
    state.events.extend(commit.events);
    for effect in commit.effects {
        state
            .effects
            .insert(effect.effect.as_str().to_owned(), effect);
    }
    for artifact in commit.artifacts {
        state
            .artifacts
            .entry(artifact.descriptor.reference.as_str().to_owned())
            .or_insert(artifact);
    }
    match commit.lease {
        LeaseChange::Hold { until_ms } => {
            state.lease = Some(Lease {
                owner: commit.owner,
                expires_at_ms: until_ms,
            })
        }
        LeaseChange::Release => state.lease = None,
        LeaseChange::Keep => {}
    }
    Ok(state.version)
}

#[async_trait]
impl Store for MemoryStore {
    async fn create(&self, commit: Commit) -> Result<u64, StoreError> {
        let mut runs = self.lock();
        if runs.contains_key(commit.run.as_str()) {
            return Err(StoreError::RunExists(commit.run));
        }
        if commit.expected_version != 0 {
            return Err(StoreError::VersionMismatch {
                expected: commit.expected_version,
                actual: 0,
            });
        }
        let mut state = StoredState::default();
        let run = commit.run.as_str().to_owned();
        apply(&mut state, commit)?;
        runs.insert(run, state);
        Ok(1)
    }

    async fn load(&self, run: &RunId) -> Result<Option<StoredRun>, StoreError> {
        Ok(self.lock().get(run.as_str()).map(|state| StoredRun {
            run: run.clone(),
            version: state.version,
            record: state.record.clone(),
            seq: state.events.len() as u64,
            lease: state.lease.clone(),
        }))
    }

    async fn head(&self, run: &RunId) -> Result<Option<RunHead>, StoreError> {
        Ok(self.lock().get(run.as_str()).map(|state| RunHead {
            version: state.version,
            seq: state.events.len() as u64,
            status: record_status(&state.record),
            lease: state.lease.clone(),
        }))
    }

    async fn commit(&self, commit: Commit) -> Result<u64, StoreError> {
        let mut runs = self.lock();
        let state = runs
            .get_mut(commit.run.as_str())
            .ok_or_else(|| StoreError::NotFound(commit.run.clone()))?;
        if state.version != commit.expected_version {
            return Err(StoreError::VersionMismatch {
                expected: commit.expected_version,
                actual: state.version,
            });
        }
        if !commit.force {
            check_lease(state, &commit.owner, commit.now_ms)?;
        }
        apply(state, commit)
    }

    async fn events(
        &self,
        run: &RunId,
        after: u64,
        limit: usize,
    ) -> Result<Vec<Value>, StoreError> {
        let runs = self.lock();
        let state = runs
            .get(run.as_str())
            .ok_or_else(|| StoreError::NotFound(run.clone()))?;
        let start = usize::try_from(after)
            .unwrap_or(usize::MAX)
            .min(state.events.len());
        Ok(state.events[start..].iter().take(limit).cloned().collect())
    }

    async fn effect(
        &self,
        run: &RunId,
        effect: &EffectId,
    ) -> Result<Option<EffectRecord>, StoreError> {
        let runs = self.lock();
        let state = runs
            .get(run.as_str())
            .ok_or_else(|| StoreError::NotFound(run.clone()))?;
        Ok(state.effects.get(effect.as_str()).cloned())
    }

    async fn artifact(
        &self,
        run: &RunId,
        reference: &str,
    ) -> Result<Option<ArtifactRecord>, StoreError> {
        let runs = self.lock();
        let state = runs
            .get(run.as_str())
            .ok_or_else(|| StoreError::NotFound(run.clone()))?;
        Ok(state.artifacts.get(reference).cloned())
    }

    async fn put_artifact(&self, run: &RunId, artifact: ArtifactRecord) -> Result<(), StoreError> {
        let mut runs = self.lock();
        let state = runs
            .get_mut(run.as_str())
            .ok_or_else(|| StoreError::NotFound(run.clone()))?;
        let reference = artifact.descriptor.reference.as_str().to_owned();
        if let Some(known) = state.artifacts.get(&reference) {
            if known.content != artifact.content {
                return Err(StoreError::Rejected(format!(
                    "the artifact {reference} exists with other content"
                )));
            }
            return Ok(());
        }
        state.artifacts.insert(reference, artifact);
        Ok(())
    }

    async fn acquire(
        &self,
        run: &RunId,
        owner: &str,
        now_ms: u64,
        until_ms: u64,
    ) -> Result<u64, StoreError> {
        let mut runs = self.lock();
        let state = runs
            .get_mut(run.as_str())
            .ok_or_else(|| StoreError::NotFound(run.clone()))?;
        check_lease(state, owner, now_ms)?;
        state.lease = Some(Lease {
            owner: owner.to_owned(),
            expires_at_ms: until_ms,
        });
        Ok(state.version)
    }

    async fn release(&self, run: &RunId, owner: &str) -> Result<(), StoreError> {
        let mut runs = self.lock();
        let state = runs
            .get_mut(run.as_str())
            .ok_or_else(|| StoreError::NotFound(run.clone()))?;
        if state
            .lease
            .as_ref()
            .is_some_and(|lease| lease.owner == owner)
        {
            state.lease = None;
        }
        Ok(())
    }

    async fn runs(&self) -> Result<Vec<RunId>, StoreError> {
        Ok(self
            .lock()
            .keys()
            .filter_map(|run| RunId::new(run).ok())
            .collect())
    }

    async fn final_runs(
        &self,
        ended_before_ms: u64,
        after: Option<&RunId>,
        limit: usize,
    ) -> Result<FinalRuns, StoreError> {
        let runs = self.lock();
        let start = match after {
            Some(after) => std::ops::Bound::Excluded(after.as_str()),
            None => std::ops::Bound::Unbounded,
        };
        let found = runs
            .range::<str, _>((start, std::ops::Bound::Unbounded))
            .filter(|(_, state)| {
                record_status(&state.record).is_some_and(RunStatus::is_final)
                    && record_ended_ms(&state.record)
                        .is_some_and(|ended_ms| ended_ms < ended_before_ms)
            })
            .filter_map(|(run, _)| RunId::new(run).ok())
            .take(limit)
            .collect();
        Ok(FinalRuns::of(found, limit))
    }

    async fn delete_run(&self, run: &RunId) -> Result<(), StoreError> {
        // One lock section: the run and everything it holds go together.
        let mut runs = self.lock();
        let Some(state) = runs.get(run.as_str()) else {
            return Ok(());
        };
        if !record_status(&state.record).is_some_and(RunStatus::is_final) {
            return Err(StoreError::Rejected("the run is not final".into()));
        }
        runs.remove(run.as_str());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn run() -> RunId {
        RunId::new("run_1").unwrap()
    }

    fn commit(version: u64, events: Vec<Value>) -> Commit {
        Commit {
            run: run(),
            owner: "a".into(),
            expected_version: version,
            now_ms: 0,
            record: json!({"v": version}),
            events,
            effects: Vec::new(),
            artifacts: Vec::new(),
            lease: LeaseChange::Hold { until_ms: 100 },
            force: false,
        }
    }

    fn event(seq: u64) -> Value {
        json!({"type": "custom", "run": "run_1", "seq": seq, "name": "x"})
    }

    #[tokio::test]
    async fn commits_are_atomic_compare_and_swap_and_ordered() {
        let store = MemoryStore::new();
        assert_eq!(store.create(commit(0, vec![event(1)])).await.unwrap(), 1);
        assert!(matches!(
            store.create(commit(0, vec![event(1)])).await,
            Err(StoreError::RunExists(_))
        ));
        assert_eq!(
            store
                .commit(commit(1, vec![event(2), event(3)]))
                .await
                .unwrap(),
            2
        );
        assert!(matches!(
            store.commit(commit(1, vec![event(4)])).await,
            Err(StoreError::VersionMismatch {
                expected: 1,
                actual: 2
            })
        ));
        assert!(matches!(
            store.commit(commit(2, vec![event(5)])).await,
            Err(StoreError::Rejected(_))
        ));
        let loaded = store.load(&run()).await.unwrap().unwrap();
        assert_eq!((loaded.version, loaded.seq), (2, 3));
        assert_eq!(store.events(&run(), 1, 1).await.unwrap(), vec![event(2)]);
        assert_eq!(
            store.events(&run(), 3, 10).await.unwrap(),
            Vec::<Value>::new()
        );
    }

    #[tokio::test]
    async fn an_effect_has_at_most_one_result() {
        let store = MemoryStore::new();
        store.create(commit(0, vec![event(1)])).await.unwrap();
        let effect = EffectRecord {
            effect: EffectId::new("run_1/0").unwrap(),
            revision: 0,
            action: "tool".into(),
            name: Some("t".into()),
            started: Some(CallId::new("call_1").unwrap()),
            result: Some(json!({"value": 1})),
        };
        let mut first = commit(1, Vec::new());
        first.effects.push(effect.clone());
        store.commit(first).await.unwrap();
        let mut second = commit(2, Vec::new());
        second.effects.push(EffectRecord {
            result: Some(json!({"value": 2})),
            ..effect.clone()
        });
        assert!(matches!(
            store.commit(second).await,
            Err(StoreError::Rejected(_))
        ));
        assert_eq!(
            store.effect(&run(), &effect.effect).await.unwrap(),
            Some(effect)
        );
    }

    #[tokio::test]
    async fn leases_keep_other_owners_out_until_they_expire() {
        let store = MemoryStore::new();
        store.create(commit(0, vec![event(1)])).await.unwrap();
        assert_eq!(
            store.acquire(&run(), "b", 50, 150).await,
            Err(StoreError::Owned)
        );
        let mut other = commit(1, Vec::new());
        other.owner = "b".into();
        other.now_ms = 50;
        assert_eq!(store.commit(other.clone()).await, Err(StoreError::Owned));
        other.force = true;
        other.lease = LeaseChange::Keep;
        assert_eq!(store.commit(other).await, Ok(2));
        assert_eq!(
            store.acquire(&run(), "b", 100, 200).await,
            Ok(2),
            "the lease of a expired at 100"
        );
        store.release(&run(), "a").await.unwrap();
        assert_eq!(
            store
                .load(&run())
                .await
                .unwrap()
                .unwrap()
                .lease
                .unwrap()
                .owner,
            "b"
        );
        store.release(&run(), "b").await.unwrap();
        assert_eq!(store.load(&run()).await.unwrap().unwrap().lease, None);
    }

    /// A store without an index of end times: every method but `final_runs` goes to a memory
    /// store, `final_runs` is the trait's default, and reads are counted.
    #[derive(Default)]
    struct Unindexed {
        inner: MemoryStore,
        loads: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl Store for Unindexed {
        async fn create(&self, commit: Commit) -> Result<u64, StoreError> {
            self.inner.create(commit).await
        }
        async fn load(&self, run: &RunId) -> Result<Option<StoredRun>, StoreError> {
            self.loads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.load(run).await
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
    }

    /// Review finding S8P2-ROBUST-07: the default `final_runs` read the head and the record of
    /// every run on every call when few runs qualified (here none of 200, all ended recently),
    /// whatever the limit. Now one page reads at most `limit` heads and `limit` records, pages
    /// that go on carry a cursor, and following it lists what an indexed store lists. Revert
    /// check: the old default reads 400 records for the first page.
    #[tokio::test]
    async fn the_default_final_runs_reads_a_bounded_number_of_runs_per_page() {
        let store = Unindexed::default();
        for index in 0..200u64 {
            let ended = if index == 150 { 5 } else { 1_000 + index };
            store
                .create(Commit {
                    run: RunId::new(format!("run_{index:03}")).unwrap(),
                    expected_version: 0,
                    record: json!({"status": "completed", "ended_ms": ended}),
                    lease: LeaseChange::Release,
                    events: Vec::new(),
                    ..commit(0, Vec::new())
                })
                .await
                .unwrap();
        }
        let loads = || store.loads.load(std::sync::atomic::Ordering::SeqCst);
        let first = store.final_runs(500, None, 10).await.unwrap();
        // A head (a load, by default) and a record per run looked at.
        assert!(loads() <= 20, "{} reads for a page of 10", loads());
        assert!(first.runs.is_empty());
        assert_eq!(first.next, Some(RunId::new("run_009").unwrap()));
        // Following the cursor finds the one run that qualifies, and the listing ends.
        let (mut found, mut after, mut pages) = (Vec::new(), None, 0);
        loop {
            let before = loads();
            let page = store.final_runs(500, after.as_ref(), 10).await.unwrap();
            assert!(loads() - before <= 20);
            pages += 1;
            found.extend(page.runs);
            match page.next {
                Some(next) => after = Some(next),
                None => break,
            }
        }
        assert_eq!(found, [RunId::new("run_150").unwrap()]);
        assert_eq!(pages, 20);
        // The indexed memory store answers the same, in one page.
        let indexed = store.inner.final_runs(500, None, 10).await.unwrap();
        assert_eq!(indexed, FinalRuns::new(found, None));
        assert_eq!(
            store.final_runs(500, None, 0).await.unwrap(),
            FinalRuns::default()
        );
    }
}
