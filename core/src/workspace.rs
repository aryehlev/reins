//! Workspaces: what tools read, search, patch and check (specification sections 5.5 and 10.10).
//!
//! A [`Workspace`] has an identifier, a kind, grants and, at every moment, a *revision*: an
//! opaque identifier of its content. Within a run, equal revision identifiers denote identical
//! content, across all workspaces of the run, and whenever content changes the revision
//! changes. Diffs are applied or reverted only after the base hash of every file they touch was
//! checked; a mismatch is `stale_revision` and nothing changes.
//!
//! Revision identifiers are content digests ([`tree_revision`]): equal content has an equal
//! identifier in every run, every process and every provider that names revisions this way
//! (memory and directory workspaces do), so hosts and tools can compare revisions across runs
//! (section 10.10, revision 1.4).
//!
//! A [`WorkspaceProvider`] opens the workspace a host attaches to a task (`task.workspace`), and
//! reopens it, and the workspaces forked from it, when a run is resumed in another process. It
//! can open a workspace from a revision of another run ([`RevisionSource`]), discard a fork
//! ([`WorkspaceProvider::discard`], leaving a [`DiscardedWorkspace`] behind) and release every
//! workspace of a final run ([`WorkspaceProvider::release_run`]).
//!
//! This module implements both for content held in memory ([`MemoryWorkspace`],
//! [`MemoryWorkspaces`]), with the implementation-defined kind `x_memory`. Local and disposable
//! directories are implemented by the adapters crate.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Bound;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use reins_protocol::common::{BaseHashes, EffectClasses, FileChange, WorkspaceKind, WorkspaceSpec};
use reins_protocol::ident::{Digest, RevisionId, RunId, WorkspaceId};
use reins_protocol::{ErrorCode, ErrorObject};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use crate::diff::{self, Files};
use crate::error::errors;
use crate::hash;
use crate::time::BoxFuture;

/// The implementation-defined workspace kind of [`MemoryWorkspace`].
pub const MEMORY_KIND: &str = "x_memory";

/// The most entries one [`Workspace::list_entries`] returns; a `limit` must be within
/// 1..=`MAX_LIST_ENTRIES`.
pub const MAX_LIST_ENTRIES: usize = 100_000;

/// The kind of an entry of a workspace's content.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TreeKind {
    /// A regular file.
    File,
    /// A regular file that may be executed.
    Executable,
    /// A symbolic link; its content is the link's target.
    Link,
}

impl TreeKind {
    /// The code of the kind in the revision digest: `f`, `x` or `l`.
    pub fn code(self) -> &'static str {
        match self {
            TreeKind::File => "f",
            TreeKind::Executable => "x",
            TreeKind::Link => "l",
        }
    }

    /// The kind with the code `code`.
    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "f" => Some(TreeKind::File),
            "x" => Some(TreeKind::Executable),
            "l" => Some(TreeKind::Link),
            _ => None,
        }
    }

    /// The name of the kind in tool outputs: `file`, `executable` or `link`.
    pub fn as_str(self) -> &'static str {
        match self {
            TreeKind::File => "file",
            TreeKind::Executable => "executable",
            TreeKind::Link => "link",
        }
    }
}

/// The kind of an entry of a [`Listing`]: the kinds of [`TreeKind`].
pub type EntryKind = TreeKind;

/// The revision identifier of a content: `rev_` followed by the lowercase hexadecimal SHA-256 of
/// `reins-tree-1\0`, then, for every entry in byte order of its path, the length of the path as
/// 8 big-endian bytes, the path, the kind's [`code`](TreeKind::code) and the lowercase
/// hexadecimal SHA-256 of the entry's content (of the target, for a link).
///
/// `entries` are `(path, kind, hex)` with distinct paths, in any order. Every provider that
/// names revisions this way gives equal content an equal identifier, in every run and process.
pub fn tree_revision<'a>(
    entries: impl IntoIterator<Item = (&'a str, TreeKind, &'a str)>,
) -> RevisionId {
    let mut entries: Vec<(&str, TreeKind, &str)> = entries.into_iter().collect();
    entries.sort_by(|left, right| left.0.as_bytes().cmp(right.0.as_bytes()));
    let mut hasher = Sha256::new();
    hasher.update(b"reins-tree-1\0");
    for (path, kind, hex) in entries {
        hasher.update((path.len() as u64).to_be_bytes());
        hasher.update(path.as_bytes());
        hasher.update(kind.code().as_bytes());
        hasher.update(hex.as_bytes());
    }
    let mut text = String::with_capacity(68);
    text.push_str("rev_");
    for byte in hasher.finalize() {
        text.push(char::from_digit(u32::from(byte >> 4), 16).unwrap_or('0'));
        text.push(char::from_digit(u32::from(byte & 0x0f), 16).unwrap_or('0'));
    }
    RevisionId::new(text).expect("a revision digest is a valid identifier")
}

/// The revision of files held in memory: every file is of kind `f`.
fn files_revision(files: &Files) -> RevisionId {
    let hexes: Vec<String> = files
        .values()
        .map(|content| hash::sha256_hex(content))
        .collect();
    tree_revision(
        files
            .keys()
            .zip(&hexes)
            .map(|(path, hex)| (path.as_str(), TreeKind::File, hex.as_str())),
    )
}

/// One entry of a [`Listing`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct EntryInfo {
    /// The workspace-relative path.
    pub path: String,
    /// What it is.
    pub kind: EntryKind,
    /// The size of its content in bytes (of the target, for a link).
    pub size: u64,
}

impl EntryInfo {
    /// An entry.
    pub fn new(path: impl Into<String>, kind: EntryKind, size: u64) -> Self {
        Self {
            path: path.into(),
            kind,
            size,
        }
    }
}

/// What [`Workspace::list_entries`] returns.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Listing {
    /// The entries, in byte order of path.
    pub entries: Vec<EntryInfo>,
    /// True when more entries matched than the limit allowed.
    pub truncated: bool,
}

impl Listing {
    /// A listing.
    pub fn new(entries: Vec<EntryInfo>, truncated: bool) -> Self {
        Self { entries, truncated }
    }
}

/// Check the arguments of a listing: `limit` within 1..=[`MAX_LIST_ENTRIES`], and a `prefix`
/// that stays inside the workspace (relative, no `.` or `..` segment, no empty segment, no
/// backslash or NUL). Returns the prefix without a trailing `/`; `""` lists everything. Fails
/// with `validation_failed`, stage `input`.
pub fn listing_prefix(prefix: &str, limit: usize) -> Result<&str, ErrorObject> {
    if limit == 0 || limit > MAX_LIST_ENTRIES {
        return Err(errors::validation_failed(
            "input",
            format!("a listing returns 1 to {MAX_LIST_ENTRIES} entries, not {limit}"),
        )
        .with_data("limit", MAX_LIST_ENTRIES as u64)
        .with_data("size", limit as u64));
    }
    let trimmed = prefix.strip_suffix('/').unwrap_or(prefix);
    if trimmed.is_empty() {
        return if prefix.is_empty() {
            Ok("")
        } else {
            Err(outside(prefix))
        };
    }
    let confined = !trimmed.starts_with('/')
        && !trimmed.contains(['\\', '\0'])
        && trimmed
            .split('/')
            .all(|segment| !matches!(segment, "" | "." | ".."));
    if confined {
        Ok(trimmed)
    } else {
        Err(outside(prefix))
    }
}

fn outside(prefix: &str) -> ErrorObject {
    errors::validation_failed(
        "input",
        format!("the prefix {prefix:?} is not a path inside the workspace"),
    )
}

/// Whether `path` is under `prefix` (as [`listing_prefix`] returns it): the prefix itself, or a
/// path that continues it after a `/`. `src` matches `src/a` and not `srcx/a`; `""` matches
/// every path.
pub fn in_prefix(path: &str, prefix: &str) -> bool {
    prefix.is_empty()
        || path
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

fn revision_not_found(revision: &RevisionId) -> ErrorObject {
    errors::not_found("revision", "revision", revision.as_str())
}

/// A diff between two revisions of a workspace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diff {
    /// The revision the diff starts from.
    pub base_revision: RevisionId,
    /// The revision it leads to.
    pub revision: RevisionId,
    /// The unified diff; empty when the revisions are equal.
    pub text: String,
    /// The files it touches.
    pub files: Vec<FileChange>,
}

impl std::fmt::Debug for dyn Workspace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Workspace")
            .field("id", self.id())
            .field("kind", &self.kind())
            .finish_non_exhaustive()
    }
}

/// Asks whether a fork may still be made ([`Workspace::fork_confirmed`]); its error is that of the
/// fork, which is then not made.
pub type ConfirmFork = Arc<dyn Fn() -> BoxFuture<Result<(), ErrorObject>> + Send + Sync>;

/// A workspace a run's tools operate on.
#[async_trait]
pub trait Workspace: Send + Sync {
    /// The identifier of the handle, scoped to the run.
    fn id(&self) -> &WorkspaceId;

    /// The kind: `local`, `disposable` or an `x_...` kind.
    fn kind(&self) -> WorkspaceKind;

    /// The absolute path of the working directory, when there is one.
    fn root(&self) -> Option<String> {
        None
    }

    /// The side-effect classes permitted on this workspace.
    fn grants(&self) -> EffectClasses;

    /// The revision the workspace started from: its content when it was opened, or the revision
    /// of its parent when it was forked. Diffs of a result lead from here.
    fn base_revision(&self) -> RevisionId;

    /// The current revision.
    async fn revision(&self) -> Result<RevisionId, ErrorObject>;

    /// The content of a file, `None` when it does not exist.
    async fn read(&self, path: &str) -> Result<Option<Vec<u8>>, ErrorObject>;

    /// At most `limit` bytes from the start of a file, with the size of the whole file; `None`
    /// when it does not exist. Tools use it to stay within a memory bound on large files. The
    /// default reads the whole file and cuts it; workspaces over real storage should read only
    /// what is asked for.
    async fn read_limited(
        &self,
        path: &str,
        limit: u64,
    ) -> Result<Option<(Vec<u8>, u64)>, ErrorObject> {
        Ok(self.read(path).await?.map(|mut content| {
            let size = content.len() as u64;
            content.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
            (content, size)
        }))
    }

    /// Every file, as workspace-relative paths in sorted order.
    async fn list(&self) -> Result<Vec<String>, ErrorObject>;

    /// The entries under `prefix` (`""`: all; a prefix matches at a `/` boundary, so `src` does
    /// not match `srcx/a`), in byte order of path, at most `limit` (1..=[`MAX_LIST_ENTRIES`]),
    /// with `truncated` set when more matched. `at` names a revision to list (`None`: the
    /// current content). A `limit` out of bounds or a prefix outside the workspace is
    /// `validation_failed` (stage `input`); a revision the workspace cannot reach is `not_found`
    /// with `data.revision`.
    ///
    /// The default lists the current content through [`list`](Self::list) and learns the size
    /// of only the listed entries through [`read_limited`](Self::read_limited); every entry is
    /// reported as a [`TreeKind::File`]. It can list another revision only when it is the
    /// current one.
    async fn list_entries(
        &self,
        at: Option<&RevisionId>,
        prefix: &str,
        limit: usize,
    ) -> Result<Listing, ErrorObject> {
        let prefix = listing_prefix(prefix, limit)?;
        if let Some(at) = at {
            if *at != self.revision().await? {
                return Err(revision_not_found(at));
            }
        }
        let mut listing = Listing::default();
        for path in self.list().await? {
            if !in_prefix(&path, prefix) {
                continue;
            }
            if listing.entries.len() == limit {
                listing.truncated = true;
                break;
            }
            // A file that went away since it was listed is not listed.
            if let Some((_, size)) = self.read_limited(&path, 0).await? {
                listing
                    .entries
                    .push(EntryInfo::new(path, TreeKind::File, size));
            }
        }
        Ok(listing)
    }

    /// At most `limit` bytes from the start of the file `path` as it was at `revision`, with its
    /// whole size; `None` when it did not exist there. A revision the workspace cannot reach is
    /// `not_found` with `data.revision`. The default reads the current content when `revision`
    /// is the current revision, and fails otherwise.
    async fn read_at(
        &self,
        revision: &RevisionId,
        path: &str,
        limit: usize,
    ) -> Result<Option<(Vec<u8>, u64)>, ErrorObject> {
        if *revision != self.revision().await? {
            return Err(revision_not_found(revision));
        }
        self.read_limited(path, u64::try_from(limit).unwrap_or(u64::MAX))
            .await
    }

    /// The digest of a file, `None` when it does not exist.
    async fn hash(&self, path: &str) -> Result<Option<Digest>, ErrorObject> {
        Ok(self.read(path).await?.map(|content| hash::digest(&content)))
    }

    /// Replace (`Some`) or delete (`None`) one file. Returns the new revision.
    async fn write(&self, path: &str, content: Option<Vec<u8>>) -> Result<RevisionId, ErrorObject>;

    /// Apply a unified diff after checking that every file in `expected` has the recorded
    /// digest (`None`: must not exist). Fails with `stale_revision` (and changes nothing) on a
    /// mismatch, with `validation_failed` when the diff does not apply.
    async fn apply_diff(
        &self,
        diff: &str,
        expected: &BaseHashes,
    ) -> Result<RevisionId, ErrorObject>;

    /// Undo a diff that was applied, after checking `expected` (the digests the diff produced).
    async fn revert(&self, diff: &str, expected: &BaseHashes) -> Result<RevisionId, ErrorObject>;

    /// The diff from an earlier revision of this workspace (or of its family) to the current one.
    async fn diff(&self, from: &RevisionId) -> Result<Diff, ErrorObject>;

    /// A new workspace with identifier `id` that starts from the current revision. Concurrent
    /// edits never share a working directory.
    async fn fork(&self, id: WorkspaceId) -> Result<Arc<dyn Workspace>, ErrorObject>;

    /// [`fork`](Self::fork) for a caller that can lose the right to make it, as an engine does
    /// that is stopped for longer than its lease lasts: `confirm` is asked before anything is
    /// made. A workspace that is shared between processes, and whose fork replaces what it finds
    /// under `id`, asks again right before it does, when nobody else can place anything there.
    async fn fork_confirmed(
        &self,
        id: WorkspaceId,
        confirm: &ConfirmFork,
    ) -> Result<Arc<dyn Workspace>, ErrorObject> {
        confirm().await?;
        self.fork(id).await
    }

    /// The concrete workspace, for tools written for one implementation that need more than
    /// this trait (`as_any()?.downcast_ref::<MyWorkspace>()`). `None` (the default) means the
    /// implementation does not offer it; such tools must then work through this trait alone.
    fn as_any(&self) -> Option<&(dyn std::any::Any + Send + Sync)> {
        None
    }
}

/// A revision of another run that a workspace is opened from (see [`OpenWorkspace::source`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct RevisionSource {
    /// The run that produced the revision.
    pub run: RunId,
    /// Its workspace that had the revision.
    pub workspace: WorkspaceId,
    /// The revision.
    pub revision: RevisionId,
}

impl RevisionSource {
    /// The revision `revision` of the workspace `workspace` of the run `run`.
    pub fn new(run: RunId, workspace: WorkspaceId, revision: RevisionId) -> Self {
        Self {
            run,
            workspace,
            revision,
        }
    }
}

/// What the engine asks a provider to open.
#[derive(Clone, Debug, PartialEq)]
pub struct OpenWorkspace {
    /// The run.
    pub run: RunId,
    /// The identifier the workspace gets in the run.
    pub id: WorkspaceId,
    /// The specification the host attached to the task. For a fork, and when a fork is opened
    /// again on resume, this is still the specification of the task's workspace, not one of the
    /// fork's own: a provider that needs per-workspace settings (the directory of a fork, say)
    /// keeps them itself, keyed by run and workspace identifier.
    pub spec: WorkspaceSpec,
    /// For a fork: the workspace it was forked from.
    pub parent: Option<WorkspaceId>,
    /// True when the run is being resumed: the workspace existed before and must be found
    /// again, not created.
    pub reopen: bool,
    /// Open the workspace from a revision of another run instead of from `spec`'s content. The
    /// workspace belongs to the opening run: its content, its base revision and its first
    /// revision are the source's. The open is idempotent: when the opening run already has the
    /// workspace, it is opened with its own current content. A revision the provider cannot find
    /// fails with `not_found` (`data.revision`, `data.run`). The source run is only read.
    pub source: Option<RevisionSource>,
}

impl OpenWorkspace {
    /// Open the workspace `id` of `run` from `spec`: not a fork, not a reopen, no source.
    pub fn new(run: RunId, id: WorkspaceId, spec: WorkspaceSpec) -> Self {
        Self {
            run,
            id,
            spec,
            parent: None,
            reopen: false,
            source: None,
        }
    }
}

/// Opens workspaces from task specifications.
#[async_trait]
pub trait WorkspaceProvider: Send + Sync {
    /// Open a workspace. Fail with `isolation_unavailable` when the kind is not available here,
    /// and with `validation_failed` (stage `config`) when the specification cannot be opened.
    /// A workspace that was discarded opens as a [`DiscardedWorkspace`].
    async fn open(&self, request: OpenWorkspace) -> Result<Arc<dyn Workspace>, ErrorObject>;

    /// Discard the workspace `id` of `run` (section 10.10, revision 1.4) in two steps: first a
    /// durable tombstone, so that the workspace opens as a [`DiscardedWorkspace`] from then on,
    /// then the removal of its content. Discarding a discarded workspace finishes the removal and
    /// succeeds. The default fails with `tool_failed`: the provider cannot discard workspaces.
    async fn discard(&self, _run: &RunId, _id: &WorkspaceId) -> Result<(), ErrorObject> {
        Err(ErrorObject::new(
            ErrorCode::ToolFailed,
            "this provider cannot discard workspaces",
        ))
    }

    /// Release every workspace of a run that has ended, when its retention period is over
    /// (section 10.3, revision 1.4). The engine also calls it, under the [claim](Self::claim) of
    /// the run, when a `start` failed after its workspace was opened and the store has no such
    /// run. It never changes the run's result, events or artifacts, and releasing a released run
    /// succeeds. `Ok(true)` when the provider held something of the run and let it go, `Ok(false)`
    /// when there was nothing to release (a repeat, or a run without workspaces here), so that a
    /// sweeper counts and reports only real work. A provider may refuse with a `retryable` error
    /// while an open that was given up is still at work on the run. The default keeps everything
    /// and returns `Ok(false)`.
    async fn release_run(&self, _run: &RunId) -> Result<bool, ErrorObject> {
        Ok(false)
    }

    /// Claim the identifier of a run that is about to be created, until the claim is dropped.
    /// The engine claims it right before it opens the run's workspace, looks under the claim
    /// whether the store has the run by now, and holds the claim until the run is stored or what
    /// the failed creation left was [released](Self::release_run). A provider whose workspaces
    /// outlive the process, and are shared by several processes over one store, lets one claimant
    /// at a time have it: two processes that are asked to start the same run then never open its
    /// workspaces both, and what an [`open`](Self::open) finds under the claim was left by a
    /// start that did not finish. A claim that stays held elsewhere fails with a retryable
    /// `internal` after a short wait. The default claims nothing.
    async fn claim(&self, _run: &RunId) -> Result<RunClaim, ErrorObject> {
        Ok(RunClaim::default())
    }
}

/// The claim of a run's identifier ([`WorkspaceProvider::claim`]), given up when dropped.
#[derive(Default)]
pub struct RunClaim(Option<Box<dyn std::any::Any + Send + Sync>>);

impl RunClaim {
    /// A claim that lasts as long as `held` is not dropped, such as a locked file.
    pub fn new(held: impl std::any::Any + Send + Sync) -> Self {
        Self(Some(Box::new(held)))
    }
}

impl std::fmt::Debug for RunClaim {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("RunClaim").field(&self.0.is_some()).finish()
    }
}

/// What is left of a discarded workspace: its identifier, kind, grants, base revision and last
/// revision. Every operation on its content fails with `not_found` and `data.workspace`.
/// Providers return it when a discarded workspace is opened, so that a recovery never fails
/// because of a discard that was interrupted; the engine refuses actions that name it.
pub struct DiscardedWorkspace {
    id: WorkspaceId,
    kind: WorkspaceKind,
    grants: EffectClasses,
    base_revision: RevisionId,
    revision: RevisionId,
}

impl DiscardedWorkspace {
    /// What is left of the workspace `id` of kind `kind`, which started from `base_revision`
    /// and had `revision` when it was discarded. It has no grants.
    pub fn new(
        id: WorkspaceId,
        kind: WorkspaceKind,
        base_revision: RevisionId,
        revision: RevisionId,
    ) -> Self {
        Self {
            id,
            kind,
            grants: EffectClasses::new(),
            base_revision,
            revision,
        }
    }

    /// The grants the workspace had, so that a call that finishes the discard after a restart
    /// gets the handle it had before.
    pub fn with_grants(mut self, grants: EffectClasses) -> Self {
        self.grants = grants;
        self
    }

    /// Whether `workspace` is what is left of a discarded workspace.
    pub fn is_discarded(workspace: &dyn Workspace) -> bool {
        workspace
            .as_any()
            .is_some_and(|any| any.downcast_ref::<DiscardedWorkspace>().is_some())
    }

    fn gone(&self) -> ErrorObject {
        ErrorObject::new(
            ErrorCode::NotFound,
            format!("the workspace {} was discarded", self.id),
        )
        .with_data("workspace", self.id.as_str())
    }
}

#[async_trait]
impl Workspace for DiscardedWorkspace {
    fn id(&self) -> &WorkspaceId {
        &self.id
    }

    fn kind(&self) -> WorkspaceKind {
        self.kind.clone()
    }

    fn grants(&self) -> EffectClasses {
        self.grants.clone()
    }

    fn base_revision(&self) -> RevisionId {
        self.base_revision.clone()
    }

    /// The revision the workspace had when it was discarded.
    async fn revision(&self) -> Result<RevisionId, ErrorObject> {
        Ok(self.revision.clone())
    }

    async fn read(&self, _path: &str) -> Result<Option<Vec<u8>>, ErrorObject> {
        Err(self.gone())
    }

    async fn read_limited(
        &self,
        _path: &str,
        _limit: u64,
    ) -> Result<Option<(Vec<u8>, u64)>, ErrorObject> {
        Err(self.gone())
    }

    async fn list(&self) -> Result<Vec<String>, ErrorObject> {
        Err(self.gone())
    }

    async fn list_entries(
        &self,
        _at: Option<&RevisionId>,
        _prefix: &str,
        _limit: usize,
    ) -> Result<Listing, ErrorObject> {
        Err(self.gone())
    }

    async fn read_at(
        &self,
        _revision: &RevisionId,
        _path: &str,
        _limit: usize,
    ) -> Result<Option<(Vec<u8>, u64)>, ErrorObject> {
        Err(self.gone())
    }

    async fn hash(&self, _path: &str) -> Result<Option<Digest>, ErrorObject> {
        Err(self.gone())
    }

    async fn write(
        &self,
        _path: &str,
        _content: Option<Vec<u8>>,
    ) -> Result<RevisionId, ErrorObject> {
        Err(self.gone())
    }

    async fn apply_diff(
        &self,
        _diff: &str,
        _expected: &BaseHashes,
    ) -> Result<RevisionId, ErrorObject> {
        Err(self.gone())
    }

    async fn revert(&self, _diff: &str, _expected: &BaseHashes) -> Result<RevisionId, ErrorObject> {
        Err(self.gone())
    }

    async fn diff(&self, _from: &RevisionId) -> Result<Diff, ErrorObject> {
        Err(self.gone())
    }

    async fn fork(&self, _id: WorkspaceId) -> Result<Arc<dyn Workspace>, ErrorObject> {
        Err(self.gone())
    }

    fn as_any(&self) -> Option<&(dyn std::any::Any + Send + Sync)> {
        Some(self)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The content of one revision, and the runs that use it.
struct Snapshot {
    files: Files,
    runs: BTreeSet<RunId>,
}

/// Every revision a provider (or a lone [`MemoryWorkspace`]) has seen, by identifier, so that
/// diffs and reads at any revision can be produced, in any run of the provider.
#[derive(Default)]
struct Revisions {
    snapshots: HashMap<RevisionId, Snapshot>,
}

impl Revisions {
    /// Keep `files` as the content of `revision`, used by `run`.
    fn keep(&mut self, revision: &RevisionId, files: &Files, run: Option<&RunId>) {
        let snapshot = self
            .snapshots
            .entry(revision.clone())
            .or_insert_with(|| Snapshot {
                files: files.clone(),
                runs: BTreeSet::new(),
            });
        if let Some(run) = run {
            if !snapshot.runs.contains(run) {
                snapshot.runs.insert(run.clone());
            }
        }
    }

    /// `run` uses no revision any more: forget the snapshots no other run uses.
    /// Forget that `run` uses any snapshot; whether it used one.
    fn release(&mut self, run: &RunId) -> bool {
        let mut used = false;
        self.snapshots.retain(|_, snapshot| {
            used |= snapshot.runs.remove(run);
            !snapshot.runs.is_empty()
        });
        used
    }
}

type SharedRevisions = Arc<Mutex<Revisions>>;

/// The workspaces of one run of a provider (or a lone workspace and its forks), and the
/// revisions they name. The members are held strongly so that a fork can be found again after
/// the engine that created it is gone, as a directory would be; [`MemoryWorkspaces::remove_run`]
/// releases them.
struct Family {
    run: Option<RunId>,
    revisions: SharedRevisions,
    members: Mutex<HashMap<WorkspaceId, Arc<MemoryWorkspace>>>,
}

impl Family {
    fn new(run: Option<RunId>, revisions: SharedRevisions) -> Self {
        Self {
            run,
            revisions,
            members: Mutex::default(),
        }
    }

    fn name(&self, files: &Files) -> RevisionId {
        let revision = files_revision(files);
        lock(&self.revisions).keep(&revision, files, self.run.as_ref());
        revision
    }

    fn with_snapshot<R>(&self, revision: &RevisionId, read: impl FnOnce(&Files) -> R) -> Option<R> {
        lock(&self.revisions)
            .snapshots
            .get(revision)
            .map(|snapshot| read(&snapshot.files))
    }
}

struct State {
    files: Files,
    revision: RevisionId,
}

/// A workspace held in memory.
///
/// Its revisions are [`tree_revision`]s of its files, every file of kind `f`, so equal content
/// has an equal revision in every workspace, run and provider. Content is bytes; diffs require
/// UTF-8 text.
pub struct MemoryWorkspace {
    id: WorkspaceId,
    grants: EffectClasses,
    base_revision: RevisionId,
    family: Arc<Family>,
    state: Mutex<State>,
}

impl MemoryWorkspace {
    /// A workspace with `files` (path to UTF-8 text) and `grants`, outside any provider.
    pub fn new(id: WorkspaceId, files: &[(&str, &str)], grants: EffectClasses) -> Arc<Self> {
        let files = files
            .iter()
            .map(|(path, content)| ((*path).to_owned(), content.as_bytes().to_vec()))
            .collect();
        let family = Arc::new(Family::new(None, SharedRevisions::default()));
        Self::with_files(id, files, grants, family)
    }

    fn with_files(
        id: WorkspaceId,
        files: Files,
        grants: EffectClasses,
        family: Arc<Family>,
    ) -> Arc<Self> {
        let revision = family.name(&files);
        let workspace = Arc::new(Self {
            id: id.clone(),
            grants,
            base_revision: revision.clone(),
            family: family.clone(),
            state: Mutex::new(State { files, revision }),
        });
        lock(&family.members).insert(id, workspace.clone());
        workspace
    }

    /// The current content of every file.
    pub fn files(&self) -> Files {
        lock(&self.state).files.clone()
    }

    /// Read the content of `revision`: the snapshot, or the current content when it is the
    /// current revision.
    fn at<R>(
        &self,
        revision: &RevisionId,
        read: impl FnOnce(&Files) -> R,
    ) -> Result<R, ErrorObject> {
        {
            let state = lock(&self.state);
            if state.revision == *revision {
                return Ok(read(&state.files));
            }
        }
        self.family
            .with_snapshot(revision, read)
            .ok_or_else(|| revision_not_found(revision))
    }

    fn replace(&self, files: Files) -> RevisionId {
        let revision = self.family.name(&files);
        let mut state = lock(&self.state);
        state.files = files;
        state.revision = revision.clone();
        revision
    }

    fn check(
        files: &Files,
        expected: &BaseHashes,
        revision: &RevisionId,
    ) -> Result<(), ErrorObject> {
        let stale: Vec<&String> = expected
            .iter()
            .filter(|(path, digest)| {
                files.get(*path).map(|content| hash::digest(content)) != **digest
            })
            .map(|(path, _)| path)
            .collect();
        if stale.is_empty() {
            return Ok(());
        }
        Err(ErrorObject::new(
            ErrorCode::StaleRevision,
            "the workspace changed since the diff was based on it",
        )
        .with_data("actual", revision.as_str())
        .with_data(
            "paths",
            stale
                .into_iter()
                .cloned()
                .map(Value::from)
                .collect::<Vec<_>>(),
        ))
    }

    fn patch(&self, text: &str, expected: &BaseHashes) -> Result<RevisionId, ErrorObject> {
        let (files, revision) = {
            let state = lock(&self.state);
            (state.files.clone(), state.revision.clone())
        };
        Self::check(&files, expected, &revision)?;
        let patched = diff::apply(&files, text)
            .map_err(|reason| errors::validation_failed("input", reason))?;
        Ok(self.replace(patched))
    }
}

/// The entries of `files` under `prefix`, at most `limit`.
fn list_files(files: &Files, prefix: &str, limit: usize) -> Listing {
    let mut listing = Listing::default();
    let range = files.range::<str, _>((Bound::Included(prefix), Bound::Unbounded));
    for (path, content) in range {
        if !path.starts_with(prefix) {
            break;
        }
        if !in_prefix(path, prefix) {
            continue;
        }
        if listing.entries.len() == limit {
            listing.truncated = true;
            break;
        }
        listing.entries.push(EntryInfo::new(
            path.clone(),
            TreeKind::File,
            content.len() as u64,
        ));
    }
    listing
}

#[async_trait]
impl Workspace for MemoryWorkspace {
    fn id(&self) -> &WorkspaceId {
        &self.id
    }

    fn kind(&self) -> WorkspaceKind {
        WorkspaceKind::Other(MEMORY_KIND.to_owned())
    }

    fn grants(&self) -> EffectClasses {
        self.grants.clone()
    }

    fn base_revision(&self) -> RevisionId {
        self.base_revision.clone()
    }

    async fn revision(&self) -> Result<RevisionId, ErrorObject> {
        Ok(lock(&self.state).revision.clone())
    }

    async fn read(&self, path: &str) -> Result<Option<Vec<u8>>, ErrorObject> {
        Ok(lock(&self.state).files.get(path).cloned())
    }

    async fn list(&self) -> Result<Vec<String>, ErrorObject> {
        Ok(lock(&self.state).files.keys().cloned().collect())
    }

    async fn list_entries(
        &self,
        at: Option<&RevisionId>,
        prefix: &str,
        limit: usize,
    ) -> Result<Listing, ErrorObject> {
        let prefix = listing_prefix(prefix, limit)?;
        match at {
            None => Ok(list_files(&lock(&self.state).files, prefix, limit)),
            Some(revision) => self.at(revision, |files| list_files(files, prefix, limit)),
        }
    }

    async fn read_at(
        &self,
        revision: &RevisionId,
        path: &str,
        limit: usize,
    ) -> Result<Option<(Vec<u8>, u64)>, ErrorObject> {
        self.at(revision, |files| {
            files.get(path).map(|content| {
                let head = &content[..content.len().min(limit)];
                (head.to_vec(), content.len() as u64)
            })
        })
    }

    async fn write(&self, path: &str, content: Option<Vec<u8>>) -> Result<RevisionId, ErrorObject> {
        let mut files = lock(&self.state).files.clone();
        match content {
            Some(content) => files.insert(path.to_owned(), content),
            None => files.remove(path),
        };
        Ok(self.replace(files))
    }

    async fn apply_diff(
        &self,
        text: &str,
        expected: &BaseHashes,
    ) -> Result<RevisionId, ErrorObject> {
        self.patch(text, expected)
    }

    async fn revert(&self, text: &str, expected: &BaseHashes) -> Result<RevisionId, ErrorObject> {
        let reversed =
            diff::reverse(text).map_err(|reason| errors::validation_failed("input", reason))?;
        self.patch(&reversed, expected)
    }

    async fn diff(&self, from: &RevisionId) -> Result<Diff, ErrorObject> {
        let base = self.at(from, Files::clone)?;
        let (files, revision) = {
            let state = lock(&self.state);
            (state.files.clone(), state.revision.clone())
        };
        let (text, changes) = diff::diff_files(&base, &files)
            .map_err(|reason| errors::validation_failed("output", reason))?;
        Ok(Diff {
            base_revision: from.clone(),
            revision,
            text,
            files: changes,
        })
    }

    fn as_any(&self) -> Option<&(dyn std::any::Any + Send + Sync)> {
        Some(self)
    }

    async fn fork(&self, id: WorkspaceId) -> Result<Arc<dyn Workspace>, ErrorObject> {
        // An identifier is used again only when the fork that had it was never recorded (its
        // call was interrupted before its result was stored): the new fork replaces it.
        let files = self.files();
        Ok(Self::with_files(
            id,
            files,
            self.grants.clone(),
            self.family.clone(),
        ))
    }
}

/// A provider of [`MemoryWorkspace`]s for task specifications of kind `x_memory`.
///
/// `options.files` holds the initial content as an object from path to UTF-8 text; `grants`
/// are taken from the specification (absent: none). The provider keeps every workspace it
/// opened, and every fork of them, by run and identifier, and the content of every revision
/// they had, for every run of the provider: a workspace can be diffed from, listed and read at a
/// revision of another run, and opened from one ([`RevisionSource`]). A revision is kept while
/// a run that used it is kept. Share one provider between engines to model a file system that
/// survives a process restart.
#[derive(Default)]
pub struct MemoryWorkspaces {
    runs: Mutex<HashMap<RunId, RunWorkspaces>>,
    revisions: SharedRevisions,
    interrupt: AtomicBool,
}

struct RunWorkspaces {
    family: Arc<Family>,
    roots: BTreeMap<WorkspaceId, Arc<MemoryWorkspace>>,
    tombstones: BTreeMap<WorkspaceId, Tombstone>,
}

/// What a discard leaves of a workspace.
struct Tombstone {
    grants: EffectClasses,
    base_revision: RevisionId,
    revision: RevisionId,
}

impl Tombstone {
    fn workspace(&self, id: &WorkspaceId) -> Arc<dyn Workspace> {
        Arc::new(
            DiscardedWorkspace::new(
                id.clone(),
                WorkspaceKind::Other(MEMORY_KIND.to_owned()),
                self.base_revision.clone(),
                self.revision.clone(),
            )
            .with_grants(self.grants.clone()),
        )
    }
}

impl RunWorkspaces {
    fn member(&self, id: &WorkspaceId) -> Option<Arc<MemoryWorkspace>> {
        self.roots
            .get(id)
            .cloned()
            .or_else(|| lock(&self.family.members).get(id).cloned())
    }
}

impl MemoryWorkspaces {
    /// A provider with no workspaces.
    pub fn new() -> Self {
        Self::default()
    }

    /// A workspace of a run, when it exists. For tests that change content behind the
    /// engine's back.
    pub fn get(&self, run: &RunId, id: &WorkspaceId) -> Option<Arc<MemoryWorkspace>> {
        lock(&self.runs).get(run)?.member(id)
    }

    /// Whether the workspace `id` of `run` was discarded (its tombstone exists).
    pub fn discarded(&self, run: &RunId, id: &WorkspaceId) -> bool {
        lock(&self.runs)
            .get(run)
            .is_some_and(|entry| entry.tombstones.contains_key(id))
    }

    /// Forget every workspace of a run, and every revision no other run uses.
    pub fn remove_run(&self, run: &RunId) -> bool {
        let removed = lock(&self.runs).remove(run);
        let had = removed.is_some();
        if let Some(entry) = removed {
            lock(&entry.family.members).clear();
        }
        lock(&self.revisions).release(run) || had
    }

    /// Make the next [`discard`](WorkspaceProvider::discard) stop after its tombstone, as if
    /// the process died between the two steps: it leaves the workspace's content in place and
    /// fails with `internal`. For crash tests.
    pub fn interrupt_next_discard(&self) {
        self.interrupt.store(true, Ordering::SeqCst);
    }

    /// A specification for a memory workspace with `files` and `grants`.
    pub fn spec(files: &[(&str, &str)], grants: EffectClasses) -> WorkspaceSpec {
        let files: serde_json::Map<String, Value> = files
            .iter()
            .map(|(path, content)| ((*path).to_owned(), Value::from(*content)))
            .collect();
        let mut options = serde_json::Map::new();
        options.insert("files".to_owned(), Value::Object(files));
        WorkspaceSpec {
            kind: WorkspaceKind::Other(MEMORY_KIND.to_owned()),
            root: None,
            grants: Some(grants),
            options: Some(options),
        }
    }

    /// The files of a specification.
    fn spec_files(spec: &WorkspaceSpec) -> Result<Files, ErrorObject> {
        let mut files = Files::new();
        let Some(listed) = spec
            .options
            .as_ref()
            .and_then(|options| options.get("files"))
        else {
            return Ok(files);
        };
        let listed = listed.as_object().ok_or_else(|| {
            errors::validation_failed(
                "config",
                "options.files of a memory workspace is not an object",
            )
        })?;
        for (path, content) in listed {
            let content = content.as_str().ok_or_else(|| {
                errors::validation_failed("config", format!("options.files.{path} is not text"))
            })?;
            files.insert(path.clone(), content.as_bytes().to_vec());
        }
        Ok(files)
    }

    /// The content of the source of an open by `opener`: the revision must be used by the
    /// source run, or already by the opener (which opened from it before).
    fn source_files(&self, source: &RevisionSource, opener: &RunId) -> Result<Files, ErrorObject> {
        let revisions = lock(&self.revisions);
        revisions
            .snapshots
            .get(&source.revision)
            .filter(|snapshot| {
                snapshot.runs.contains(&source.run) || snapshot.runs.contains(opener)
            })
            .map(|snapshot| snapshot.files.clone())
            .ok_or_else(|| {
                ErrorObject::new(
                    ErrorCode::NotFound,
                    format!(
                        "there is no revision {} of the run {} here",
                        source.revision, source.run
                    ),
                )
                .with_data("revision", source.revision.as_str())
                .with_data("run", source.run.as_str())
            })
    }
}

#[async_trait]
impl WorkspaceProvider for MemoryWorkspaces {
    async fn open(&self, request: OpenWorkspace) -> Result<Arc<dyn Workspace>, ErrorObject> {
        if request.spec.kind != WorkspaceKind::Other(MEMORY_KIND.to_owned()) {
            return Err(crate::error::errors::workspace_unavailable(format!(
                "workspaces of kind {} are not available in this engine",
                request.spec.kind
            )));
        }
        {
            let runs = lock(&self.runs);
            if let Some(entry) = runs.get(&request.run) {
                if let Some(tombstone) = entry.tombstones.get(&request.id) {
                    return Ok(tombstone.workspace(&request.id));
                }
                if let Some(existing) = entry.member(&request.id) {
                    return Ok(existing);
                }
            }
        }
        let files = match &request.source {
            // Materialized again when the opener lost it: the open is idempotent.
            Some(source) => self.source_files(source, &request.run)?,
            None if request.reopen || request.parent.is_some() => {
                return Err(errors::validation_failed(
                    "config",
                    format!(
                        "workspace {} of run {} no longer exists",
                        request.id, request.run
                    ),
                ));
            }
            None => Self::spec_files(&request.spec)?,
        };
        let mut runs = lock(&self.runs);
        let entry = runs
            .entry(request.run.clone())
            .or_insert_with(|| RunWorkspaces {
                family: Arc::new(Family::new(
                    Some(request.run.clone()),
                    self.revisions.clone(),
                )),
                roots: BTreeMap::new(),
                tombstones: BTreeMap::new(),
            });
        if let Some(existing) = entry.member(&request.id) {
            // Another open of the same workspace got here first.
            return Ok(existing);
        }
        let workspace = MemoryWorkspace::with_files(
            request.id.clone(),
            files,
            request.spec.grants.clone().unwrap_or_default(),
            entry.family.clone(),
        );
        entry.roots.insert(request.id, workspace.clone());
        Ok(workspace)
    }

    async fn discard(&self, run: &RunId, id: &WorkspaceId) -> Result<(), ErrorObject> {
        let mut runs = lock(&self.runs);
        let entry = runs
            .get_mut(run)
            .ok_or_else(|| errors::not_found("workspace", "workspace", id.as_str()))?;
        if !entry.tombstones.contains_key(id) {
            let workspace = entry
                .member(id)
                .ok_or_else(|| errors::not_found("workspace", "workspace", id.as_str()))?;
            let revision = lock(&workspace.state).revision.clone();
            // 1. The tombstone.
            entry.tombstones.insert(
                id.clone(),
                Tombstone {
                    grants: workspace.grants.clone(),
                    base_revision: workspace.base_revision.clone(),
                    revision,
                },
            );
            if self.interrupt.swap(false, Ordering::SeqCst) {
                return Err(errors::internal(format!(
                    "the discard of {id} was interrupted after its tombstone"
                )));
            }
        }
        // 2. The content.
        entry.roots.remove(id);
        lock(&entry.family.members).remove(id);
        Ok(())
    }

    async fn release_run(&self, run: &RunId) -> Result<bool, ErrorObject> {
        Ok(self.remove_run(run))
    }
}

#[cfg(test)]
mod tests {
    use reins_protocol::common::EffectClass;

    use super::*;
    use crate::testing::revision_of_files;

    const PATCH: &str = "--- a/shout.py\n+++ b/shout.py\n@@ -1,2 +1,4 @@\n def shout(text):\n+    if not text:\n+        return \"\"\n     return text.upper() + \"!\"\n";
    const SHOUT: &str = "def shout(text):\n    return text.upper() + \"!\"\n";
    const PATCHED: &str =
        "def shout(text):\n    if not text:\n        return \"\"\n    return text.upper() + \"!\"\n";

    fn run(name: &str) -> RunId {
        name.parse().unwrap()
    }

    fn ws(name: &str) -> WorkspaceId {
        name.parse().unwrap()
    }

    #[tokio::test]
    async fn revisions_name_contents_and_diffs_check_base_hashes() {
        let workspace = MemoryWorkspace::new(
            "ws_1".parse().unwrap(),
            &[("shout.py", SHOUT)],
            vec![EffectClass::FsRead],
        );
        let first = revision_of_files(&[("shout.py", SHOUT)]);
        assert_eq!(workspace.revision().await.unwrap(), first);
        // The default read_limited cuts the content and reports the whole size.
        let (head, size) = workspace
            .read_limited("shout.py", 3)
            .await
            .unwrap()
            .unwrap();
        assert_eq!((head.as_slice(), size), (&b"def"[..], 47));
        assert_eq!(workspace.read_limited("nope.py", 3).await.unwrap(), None);
        // Tools written for one implementation reach it through as_any.
        let shared: Arc<dyn Workspace> = workspace.clone();
        let concrete = shared
            .as_any()
            .and_then(|any| any.downcast_ref::<MemoryWorkspace>())
            .unwrap();
        assert!(concrete.files().contains_key("shout.py"));
        let base = workspace.hash("shout.py").await.unwrap();
        let mut expected = BaseHashes::new();
        expected.insert("shout.py".to_owned(), base.clone());
        let after = workspace.apply_diff(PATCH, &expected).await.unwrap();
        assert_eq!(after, revision_of_files(&[("shout.py", PATCHED)]));
        let stale = workspace.apply_diff(PATCH, &expected).await.unwrap_err();
        assert_eq!(stale.code, ErrorCode::StaleRevision);
        assert_eq!(
            workspace.revision().await.unwrap(),
            after,
            "a stale diff changes nothing"
        );
        let diff = workspace.diff(&first).await.unwrap();
        assert_eq!(diff.text, PATCH);
        let mut produced = BaseHashes::new();
        produced.insert(
            "shout.py".to_owned(),
            workspace.hash("shout.py").await.unwrap(),
        );
        assert_eq!(
            workspace.revert(PATCH, &produced).await.unwrap(),
            first,
            "equal content, equal revision"
        );
        let fork = workspace.fork("ws_2".parse().unwrap()).await.unwrap();
        assert_eq!(fork.base_revision(), first);
        let forked = fork.write("new.txt", Some(b"x".to_vec())).await.unwrap();
        assert_eq!(
            forked,
            revision_of_files(&[("new.txt", "x"), ("shout.py", SHOUT)])
        );
        assert_ne!(forked, after);
        assert_eq!(workspace.revision().await.unwrap(), first);
    }

    #[tokio::test]
    async fn the_provider_reopens_what_it_opened() {
        let provider = MemoryWorkspaces::new();
        let spec = MemoryWorkspaces::spec(&[("a.txt", "a\n")], vec![EffectClass::FsRead]);
        let request = OpenWorkspace::new(run("r"), ws("ws_1"), spec);
        let opened = provider.open(request.clone()).await.unwrap();
        opened.write("a.txt", Some(b"b\n".to_vec())).await.unwrap();
        let again = provider
            .open(OpenWorkspace {
                reopen: true,
                ..request.clone()
            })
            .await
            .unwrap();
        assert_eq!(again.read("a.txt").await.unwrap().unwrap(), b"b\n");
        let fork = again.fork("ws_2".parse().unwrap()).await.unwrap();
        let found = provider
            .open(OpenWorkspace {
                id: ws("ws_2"),
                parent: Some(ws("ws_1")),
                reopen: true,
                ..request.clone()
            })
            .await
            .unwrap();
        assert_eq!(found.id(), fork.id());
        let missing = provider
            .open(OpenWorkspace {
                run: run("other"),
                reopen: true,
                ..request.clone()
            })
            .await
            .unwrap_err();
        assert_eq!(missing.code, ErrorCode::ValidationFailed);
        let local = WorkspaceSpec {
            kind: WorkspaceKind::Local,
            root: Some("/tmp".into()),
            grants: None,
            options: None,
        };
        let unavailable = provider
            .open(OpenWorkspace {
                spec: local,
                ..request
            })
            .await
            .unwrap_err();
        assert_eq!(unavailable.code, ErrorCode::IsolationUnavailable);
    }

    /// The digest as section 10.10 of the README and reins-tools define it, computed here
    /// independently of [`tree_revision`].
    fn by_hand(entries: &[(&str, &str, &[u8])]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(b"reins-tree-1\0");
        for (path, code, content) in entries {
            hasher.update((path.len() as u64).to_be_bytes());
            hasher.update(path.as_bytes());
            hasher.update(code.as_bytes());
            hasher.update(crate::hash::sha256_hex(content).as_bytes());
        }
        let hex: String = hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        format!("rev_{hex}")
    }

    #[tokio::test]
    async fn equal_content_has_equal_revisions_across_runs_and_providers() {
        let files = [("src/lib.rs", "fn f() {}\n"), ("README.md", "# r\n")];
        // Two providers (two processes), two runs each, and a lone workspace.
        let mut seen = Vec::new();
        for _ in 0..2 {
            let provider = MemoryWorkspaces::new();
            for name in ["run_a", "run_b"] {
                let spec = MemoryWorkspaces::spec(&files, Vec::new());
                let opened = provider
                    .open(OpenWorkspace::new(run(name), ws("ws_1"), spec))
                    .await
                    .unwrap();
                seen.push(opened.revision().await.unwrap());
            }
        }
        let lone = MemoryWorkspace::new(ws("ws_9"), &files, Vec::new());
        seen.push(lone.revision().await.unwrap());
        // A directory workspace names the same content (regular files, kind `f`) the same way.
        let manifest = [
            (
                "README.md",
                TreeKind::File,
                crate::hash::sha256_hex(b"# r\n"),
            ),
            (
                "src/lib.rs",
                TreeKind::File,
                crate::hash::sha256_hex(b"fn f() {}\n"),
            ),
        ];
        let directory = tree_revision(
            manifest
                .iter()
                .map(|(path, kind, hex)| (*path, *kind, hex.as_str())),
        );
        let expected = by_hand(&[
            ("README.md", "f", b"# r\n"),
            ("src/lib.rs", "f", b"fn f() {}\n"),
        ]);
        assert_eq!(directory.as_str(), expected);
        for revision in &seen {
            assert_eq!(revision, &directory);
        }
        // The order of the entries does not matter; kinds and paths do.
        let reversed = tree_revision(
            manifest
                .iter()
                .rev()
                .map(|(path, kind, hex)| (*path, *kind, hex.as_str())),
        );
        assert_eq!(reversed, directory);
        let executable = tree_revision(
            manifest
                .iter()
                .map(|(path, _, hex)| (*path, TreeKind::Executable, hex.as_str())),
        );
        assert_ne!(executable, directory);
        // Paths sort by bytes: "a-b" < "a/b" < "a0" (b'-' < b'/' < b'0').
        let hex = crate::hash::sha256_hex(b"x");
        let sorted = tree_revision([
            ("a0", TreeKind::File, hex.as_str()),
            ("a/b", TreeKind::Link, hex.as_str()),
            ("a-b", TreeKind::File, hex.as_str()),
        ]);
        assert_eq!(
            sorted.as_str(),
            by_hand(&[("a-b", "f", b"x"), ("a/b", "l", b"x"), ("a0", "f", b"x")])
        );
        // The empty tree.
        assert_eq!(
            tree_revision(std::iter::empty()).as_str(),
            by_hand(&[]),
            "no entries"
        );
        for kind in [TreeKind::File, TreeKind::Executable, TreeKind::Link] {
            assert_eq!(TreeKind::from_code(kind.code()), Some(kind));
        }
        assert_eq!(TreeKind::from_code("d"), None);
    }

    #[tokio::test]
    async fn different_content_never_shares_a_revision_across_runs() {
        let provider = MemoryWorkspaces::new();
        let first = provider
            .open(OpenWorkspace::new(
                run("run_a"),
                ws("ws_1"),
                MemoryWorkspaces::spec(&[("a.txt", "one\n")], Vec::new()),
            ))
            .await
            .unwrap();
        let second = provider
            .open(OpenWorkspace::new(
                run("run_b"),
                ws("ws_1"),
                MemoryWorkspaces::spec(&[("a.txt", "two\n")], Vec::new()),
            ))
            .await
            .unwrap();
        let (one, two) = (
            first.revision().await.unwrap(),
            second.revision().await.unwrap(),
        );
        assert_ne!(one, two, "the first content of two runs");
        // Each run can read the other's revision, and it is the other's content.
        let read = second.read_at(&one, "a.txt", 100).await.unwrap().unwrap();
        assert_eq!(read.0, b"one\n");
        let diff = second.diff(&one).await.unwrap();
        assert!(diff.text.contains("-one\n+two\n"), "{}", diff.text);
    }

    #[tokio::test]
    async fn listing_at_a_past_revision_shows_that_content() {
        let workspace = MemoryWorkspace::new(
            ws("ws_1"),
            &[("a.txt", "aaa"), ("b/c.txt", "c")],
            Vec::new(),
        );
        let past = workspace.revision().await.unwrap();
        workspace
            .write("a.txt", Some(b"changed".to_vec()))
            .await
            .unwrap();
        workspace.write("b/c.txt", None).await.unwrap();
        workspace
            .write("d.txt", Some(b"dd".to_vec()))
            .await
            .unwrap();
        let listing = workspace.list_entries(Some(&past), "", 10).await.unwrap();
        assert_eq!(
            listing,
            Listing::new(
                vec![
                    EntryInfo::new("a.txt", TreeKind::File, 3),
                    EntryInfo::new("b/c.txt", TreeKind::File, 1),
                ],
                false
            )
        );
        let now = workspace.list_entries(None, "", 10).await.unwrap();
        assert_eq!(
            now.entries,
            vec![
                EntryInfo::new("a.txt", TreeKind::File, 7),
                EntryInfo::new("d.txt", TreeKind::File, 2),
            ]
        );
        assert_eq!(
            workspace.read_at(&past, "a.txt", 100).await.unwrap(),
            Some((b"aaa".to_vec(), 3))
        );
        assert_eq!(
            workspace.read_at(&past, "a.txt", 1).await.unwrap(),
            Some((b"a".to_vec(), 3))
        );
        assert_eq!(workspace.read_at(&past, "d.txt", 100).await.unwrap(), None);
        let unknown: RevisionId = format!("rev_{}", "0".repeat(64)).parse().unwrap();
        let error = workspace
            .list_entries(Some(&unknown), "", 10)
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::NotFound);
        assert_eq!(error.data.unwrap()["revision"], unknown.as_str());
    }

    #[tokio::test]
    async fn listing_is_bounded_and_flags_truncation() {
        let names: Vec<String> = (0..5).map(|n| format!("f{n}.txt")).collect();
        let files: Vec<(&str, &str)> = names.iter().map(|name| (name.as_str(), "x")).collect();
        let workspace = MemoryWorkspace::new(ws("ws_1"), &files, Vec::new());
        let cut = workspace.list_entries(None, "", 3).await.unwrap();
        assert_eq!(cut.entries.len(), 3);
        assert!(cut.truncated);
        assert_eq!(cut.entries[2].path, "f2.txt");
        let exact = workspace.list_entries(None, "", 5).await.unwrap();
        assert!(!exact.truncated);
        for limit in [0, MAX_LIST_ENTRIES + 1] {
            let error = workspace.list_entries(None, "", limit).await.unwrap_err();
            assert_eq!(error.code, ErrorCode::ValidationFailed, "{limit}");
            let data = error.data.unwrap();
            assert_eq!(data["stage"], "input");
            assert_eq!(data["limit"], MAX_LIST_ENTRIES as u64);
        }
        // The largest listing is allowed.
        let all = workspace
            .list_entries(None, "", MAX_LIST_ENTRIES)
            .await
            .unwrap();
        assert_eq!(all.entries.len(), 5);
    }

    #[tokio::test]
    async fn prefix_matches_at_segment_boundaries() {
        let workspace = MemoryWorkspace::new(
            ws("ws_1"),
            &[
                ("src", "a file named src"),
                ("src/a.rs", "a"),
                ("src/b/c.rs", "c"),
                ("src-old/d.rs", "d"),
                ("srcx/e.rs", "e"),
                ("z.rs", "z"),
            ],
            Vec::new(),
        );
        let paths = |listing: Listing| -> Vec<String> {
            listing
                .entries
                .into_iter()
                .map(|entry| entry.path)
                .collect()
        };
        for prefix in ["src", "src/"] {
            assert_eq!(
                paths(workspace.list_entries(None, prefix, 10).await.unwrap()),
                ["src", "src/a.rs", "src/b/c.rs"],
                "{prefix:?}"
            );
        }
        assert_eq!(
            paths(workspace.list_entries(None, "src/b", 10).await.unwrap()),
            ["src/b/c.rs"]
        );
        assert_eq!(
            paths(workspace.list_entries(None, "sr", 10).await.unwrap()),
            Vec::<String>::new(),
            "a prefix is a whole segment"
        );
        assert_eq!(
            paths(workspace.list_entries(None, "", 10).await.unwrap()).len(),
            6
        );
        for bad in [
            "..",
            "../x",
            "/src",
            "src/../..",
            "a//b",
            "./src",
            "a\\b",
            "/",
            "a\0b",
        ] {
            let error = workspace.list_entries(None, bad, 10).await.unwrap_err();
            assert_eq!(error.code, ErrorCode::ValidationFailed, "{bad:?}");
        }
        assert!(in_prefix("src/a", "src"));
        assert!(!in_prefix("srcx/a", "src"));
        assert!(in_prefix("anything", ""));
    }

    /// A workspace that implements only what the trait requires, to exercise the defaults.
    struct Minimal(Arc<MemoryWorkspace>);

    #[async_trait]
    impl Workspace for Minimal {
        fn id(&self) -> &WorkspaceId {
            self.0.id()
        }
        fn kind(&self) -> WorkspaceKind {
            self.0.kind()
        }
        fn grants(&self) -> EffectClasses {
            self.0.grants()
        }
        fn base_revision(&self) -> RevisionId {
            self.0.base_revision()
        }
        async fn revision(&self) -> Result<RevisionId, ErrorObject> {
            self.0.revision().await
        }
        async fn read(&self, path: &str) -> Result<Option<Vec<u8>>, ErrorObject> {
            self.0.read(path).await
        }
        async fn list(&self) -> Result<Vec<String>, ErrorObject> {
            self.0.list().await
        }
        async fn write(
            &self,
            path: &str,
            content: Option<Vec<u8>>,
        ) -> Result<RevisionId, ErrorObject> {
            self.0.write(path, content).await
        }
        async fn apply_diff(
            &self,
            diff: &str,
            expected: &BaseHashes,
        ) -> Result<RevisionId, ErrorObject> {
            self.0.apply_diff(diff, expected).await
        }
        async fn revert(
            &self,
            diff: &str,
            expected: &BaseHashes,
        ) -> Result<RevisionId, ErrorObject> {
            self.0.revert(diff, expected).await
        }
        async fn diff(&self, from: &RevisionId) -> Result<Diff, ErrorObject> {
            self.0.diff(from).await
        }
        async fn fork(&self, id: WorkspaceId) -> Result<Arc<dyn Workspace>, ErrorObject> {
            self.0.fork(id).await
        }
    }

    #[tokio::test]
    async fn the_default_listing_and_reading_use_the_current_content_only() {
        let inner = MemoryWorkspace::new(
            ws("ws_1"),
            &[("a.txt", "aaa"), ("src/b.rs", "b"), ("srcx/c.rs", "c")],
            Vec::new(),
        );
        let minimal = Minimal(inner.clone());
        let current = minimal.revision().await.unwrap();
        let listing = minimal.list_entries(None, "src", 10).await.unwrap();
        assert_eq!(
            listing,
            Listing::new(vec![EntryInfo::new("src/b.rs", TreeKind::File, 1)], false)
        );
        let at = minimal.list_entries(Some(&current), "", 2).await.unwrap();
        assert_eq!(at.entries.len(), 2);
        assert!(at.truncated);
        assert_eq!(
            minimal.read_at(&current, "a.txt", 2).await.unwrap(),
            Some((b"aa".to_vec(), 3))
        );
        minimal.write("a.txt", Some(b"new".to_vec())).await.unwrap();
        // The default reaches no other revision.
        let error = minimal.read_at(&current, "a.txt", 2).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::NotFound);
        assert_eq!(error.data.unwrap()["revision"], current.as_str());
        let error = minimal
            .list_entries(Some(&current), "", 2)
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::NotFound);
        assert_eq!(
            minimal
                .list_entries(None, "../x", 2)
                .await
                .unwrap_err()
                .code,
            ErrorCode::ValidationFailed
        );
    }

    #[tokio::test]
    async fn memory_workspaces_pass_the_workspace_suite() {
        crate::testing::workspace_suite::assert_conforms(|| async {
            crate::testing::workspace_suite::Subject::new(
                Arc::new(MemoryWorkspaces::new()),
                MemoryWorkspaces::spec(crate::testing::workspace_suite::SEED, Vec::new()),
            )
        })
        .await;
    }

    #[tokio::test]
    async fn a_released_run_keeps_only_the_revisions_another_run_uses() {
        let provider = MemoryWorkspaces::new();
        let spec = MemoryWorkspaces::spec(&[("a.txt", "a\n")], Vec::new());
        let source = provider
            .open(OpenWorkspace::new(run("run_a"), ws("ws_1"), spec.clone()))
            .await
            .unwrap();
        let shared = source.revision().await.unwrap();
        let private = source.write("a.txt", Some(b"b\n".to_vec())).await.unwrap();
        let mut request = OpenWorkspace::new(run("run_b"), ws("ws_1"), spec.clone());
        request.source = Some(RevisionSource::new(
            run("run_a"),
            ws("ws_1"),
            shared.clone(),
        ));
        let opener = provider.open(request).await.unwrap();
        assert!(provider.release_run(&run("run_a")).await.unwrap());
        // A repeat has nothing to release.
        assert!(!provider.release_run(&run("run_a")).await.unwrap());
        assert!(provider.get(&run("run_a"), &ws("ws_1")).is_none());
        // The revision the opener uses stays; the source's own later revision is gone.
        assert!(opener
            .read_at(&shared, "a.txt", 10)
            .await
            .unwrap()
            .is_some());
        let gone = opener.read_at(&private, "a.txt", 10).await.unwrap_err();
        assert_eq!(gone.code, ErrorCode::NotFound);
        provider.remove_run(&run("run_b"));
        assert!(
            lock(&provider.revisions).snapshots.is_empty(),
            "no run uses any revision"
        );
    }

    #[tokio::test]
    async fn a_discarded_workspace_opens_as_what_is_left_of_it() {
        let provider = MemoryWorkspaces::new();
        let spec = MemoryWorkspaces::spec(&[("a.txt", "a\n")], vec![EffectClass::FsWrite]);
        let r = run("run_d");
        let root = provider
            .open(OpenWorkspace::new(r.clone(), ws("ws_1"), spec.clone()))
            .await
            .unwrap();
        let fork = root.fork(ws("ws_2")).await.unwrap();
        let revision = fork.write("b.txt", Some(b"b".to_vec())).await.unwrap();
        provider.discard(&r, &ws("ws_2")).await.unwrap();
        assert!(provider.discarded(&r, &ws("ws_2")));
        assert!(
            provider.get(&r, &ws("ws_2")).is_none(),
            "its content is gone"
        );
        // Idempotent.
        provider.discard(&r, &ws("ws_2")).await.unwrap();
        let mut request = OpenWorkspace::new(r.clone(), ws("ws_2"), spec.clone());
        request.parent = Some(ws("ws_1"));
        request.reopen = true;
        let left = provider.open(request).await.unwrap();
        assert!(DiscardedWorkspace::is_discarded(left.as_ref()));
        assert_eq!(left.id(), &ws("ws_2"));
        assert_eq!(left.base_revision(), root.base_revision());
        assert_eq!(left.revision().await.unwrap(), revision);
        assert_eq!(left.grants(), vec![EffectClass::FsWrite]);
        let error = left.read("a.txt").await.unwrap_err();
        assert_eq!(error.code, ErrorCode::NotFound);
        assert_eq!(error.data.unwrap()["workspace"], "ws_2");
        assert!(left.fork(ws("ws_3")).await.is_err());
        assert!(left.list_entries(None, "", 1).await.is_err());
        assert!(!DiscardedWorkspace::is_discarded(root.as_ref()));
        // The others are untouched; an unknown workspace cannot be discarded.
        assert_eq!(root.read("a.txt").await.unwrap().unwrap(), b"a\n");
        let unknown = provider.discard(&r, &ws("ws_7")).await.unwrap_err();
        assert_eq!(unknown.code, ErrorCode::NotFound);
        let unknown = provider
            .discard(&run("nobody"), &ws("ws_1"))
            .await
            .unwrap_err();
        assert_eq!(unknown.code, ErrorCode::NotFound);
    }

    #[tokio::test]
    async fn an_interrupted_discard_leaves_a_tombstone_and_finishes_when_repeated() {
        let provider = MemoryWorkspaces::new();
        let spec = MemoryWorkspaces::spec(&[("a.txt", "a\n")], Vec::new());
        let r = run("run_i");
        let root = provider
            .open(OpenWorkspace::new(r.clone(), ws("ws_1"), spec.clone()))
            .await
            .unwrap();
        root.fork(ws("ws_2")).await.unwrap();
        provider.interrupt_next_discard();
        let error = provider.discard(&r, &ws("ws_2")).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::Internal);
        // The tombstone is written, the content is still there: it opens as discarded.
        assert!(provider.discarded(&r, &ws("ws_2")));
        assert!(provider.get(&r, &ws("ws_2")).is_some());
        let mut request = OpenWorkspace::new(r.clone(), ws("ws_2"), spec);
        request.reopen = true;
        request.parent = Some(ws("ws_1"));
        let left = provider.open(request).await.unwrap();
        assert!(DiscardedWorkspace::is_discarded(left.as_ref()));
        provider.discard(&r, &ws("ws_2")).await.unwrap();
        assert!(provider.get(&r, &ws("ws_2")).is_none());
    }

    #[tokio::test]
    async fn a_provider_without_discards_refuses_them() {
        struct Plain;
        #[async_trait]
        impl WorkspaceProvider for Plain {
            async fn open(
                &self,
                _request: OpenWorkspace,
            ) -> Result<Arc<dyn Workspace>, ErrorObject> {
                Err(errors::internal("unused"))
            }
        }
        let error = Plain.discard(&run("r"), &ws("ws_2")).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::ToolFailed);
        assert!(!Plain.release_run(&run("r")).await.unwrap());
    }
}
