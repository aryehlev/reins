//! Workspaces: what tools read, search, patch and check (specification sections 5.5 and 10.10).
//!
//! A [`Workspace`] has an identifier, a kind, grants and, at every moment, a *revision*: an
//! opaque identifier of its content. Within a run, equal revision identifiers denote identical
//! content, across all workspaces of the run, and whenever content changes the revision
//! changes. Diffs are applied or reverted only after the base hash of every file they touch was
//! checked; a mismatch is `stale_revision` and nothing changes.
//!
//! A [`WorkspaceProvider`] opens the workspace a host attaches to a task (`task.workspace`), and
//! reopens it, and the workspaces forked from it, when a run is resumed in another process.
//!
//! This module implements both for content held in memory ([`MemoryWorkspace`],
//! [`MemoryWorkspaces`]), with the implementation-defined kind `x_memory`. Local and disposable
//! directories are implemented by the adapters crate.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use reins_protocol::common::{BaseHashes, EffectClasses, FileChange, WorkspaceKind, WorkspaceSpec};
use reins_protocol::ident::{Digest, RevisionId, RunId, WorkspaceId};
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::Value;

use crate::diff::{self, Files};
use crate::error::errors;
use crate::hash;

/// The implementation-defined workspace kind of [`MemoryWorkspace`].
pub const MEMORY_KIND: &str = "x_memory";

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

    /// The concrete workspace, for tools written for one implementation that need more than
    /// this trait (`as_any()?.downcast_ref::<MyWorkspace>()`). `None` (the default) means the
    /// implementation does not offer it; such tools must then work through this trait alone.
    fn as_any(&self) -> Option<&(dyn std::any::Any + Send + Sync)> {
        None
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
}

/// Opens workspaces from task specifications.
#[async_trait]
pub trait WorkspaceProvider: Send + Sync {
    /// Open a workspace. Fail with `isolation_unavailable` when the kind is not available here,
    /// and with `validation_failed` (stage `config`) when the specification cannot be opened.
    async fn open(&self, request: OpenWorkspace) -> Result<Arc<dyn Workspace>, ErrorObject>;
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Revisions of one run's memory workspaces: content digest to revision identifier, and the
/// content of every revision seen, so that diffs between any two can be produced.
/// The members are held strongly so that a fork can be found again after the engine that
/// created it is gone, as a directory would be; [`MemoryWorkspaces::remove_run`] releases them.
#[derive(Default)]
struct Family {
    revisions: Mutex<Revisions>,
    members: Mutex<HashMap<WorkspaceId, Arc<MemoryWorkspace>>>,
}

#[derive(Default)]
struct Revisions {
    by_digest: HashMap<String, RevisionId>,
    snapshots: HashMap<RevisionId, Files>,
}

impl Family {
    fn name(&self, files: &Files) -> RevisionId {
        let mut bytes = Vec::new();
        for (path, content) in files {
            bytes.extend_from_slice(&(path.len() as u64).to_be_bytes());
            bytes.extend_from_slice(path.as_bytes());
            bytes.extend_from_slice(&(content.len() as u64).to_be_bytes());
            bytes.extend_from_slice(content);
        }
        let digest = hash::sha256_hex(&bytes);
        let mut revisions = lock(&self.revisions);
        if let Some(revision) = revisions.by_digest.get(&digest) {
            return revision.clone();
        }
        let number = revisions.by_digest.len() + 1;
        let revision = RevisionId::new(format!("rev_{number}")).expect("valid identifier");
        revisions.by_digest.insert(digest, revision.clone());
        revisions.snapshots.insert(revision.clone(), files.clone());
        revision
    }

    fn snapshot(&self, revision: &RevisionId) -> Option<Files> {
        lock(&self.revisions).snapshots.get(revision).cloned()
    }
}

struct State {
    files: Files,
    revision: RevisionId,
}

/// A workspace held in memory.
///
/// Revisions are named `rev_1`, `rev_2`, ... in the order in which distinct contents first
/// appear in the workspace and its forks; returning to an earlier content returns to its
/// revision. Content is bytes; diffs require UTF-8 text.
pub struct MemoryWorkspace {
    id: WorkspaceId,
    grants: EffectClasses,
    base_revision: RevisionId,
    family: Arc<Family>,
    state: Mutex<State>,
}

impl MemoryWorkspace {
    /// A workspace with `files` (path to UTF-8 text) and `grants`.
    pub fn new(id: WorkspaceId, files: &[(&str, &str)], grants: EffectClasses) -> Arc<Self> {
        let files = files
            .iter()
            .map(|(path, content)| ((*path).to_owned(), content.as_bytes().to_vec()))
            .collect();
        Self::with_files(id, files, grants, Arc::new(Family::default()))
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
        let base = self
            .family
            .snapshot(from)
            .ok_or_else(|| errors::not_found("revision", "revision", from.as_str()))?;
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
/// opened, and every fork of them, by run and identifier. Share one provider between engines
/// to model a file system that survives a process restart.
#[derive(Default)]
pub struct MemoryWorkspaces {
    runs: Mutex<HashMap<RunId, RunWorkspaces>>,
}

struct RunWorkspaces {
    family: Arc<Family>,
    roots: BTreeMap<WorkspaceId, Arc<MemoryWorkspace>>,
}

impl MemoryWorkspaces {
    /// A provider with no workspaces.
    pub fn new() -> Self {
        Self::default()
    }

    /// A workspace of a run, when it exists. For tests that change content behind the
    /// engine's back.
    pub fn get(&self, run: &RunId, id: &WorkspaceId) -> Option<Arc<MemoryWorkspace>> {
        let runs = lock(&self.runs);
        let entry = runs.get(run)?;
        entry
            .roots
            .get(id)
            .cloned()
            .or_else(|| lock(&entry.family.members).get(id).cloned())
    }

    /// Forget every workspace of a run.
    pub fn remove_run(&self, run: &RunId) {
        if let Some(entry) = lock(&self.runs).remove(run) {
            lock(&entry.family.members).clear();
        }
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
}

#[async_trait]
impl WorkspaceProvider for MemoryWorkspaces {
    async fn open(&self, request: OpenWorkspace) -> Result<Arc<dyn Workspace>, ErrorObject> {
        if request.spec.kind != WorkspaceKind::Other(MEMORY_KIND.to_owned()) {
            return Err(ErrorObject::new(
                ErrorCode::IsolationUnavailable,
                format!(
                    "workspaces of kind {} are not available in this engine",
                    request.spec.kind
                ),
            ));
        }
        if let Some(existing) = self.get(&request.run, &request.id) {
            return Ok(existing);
        }
        if request.reopen || request.parent.is_some() {
            return Err(errors::validation_failed(
                "config",
                format!(
                    "workspace {} of run {} no longer exists",
                    request.id, request.run
                ),
            ));
        }
        let mut files = Files::new();
        if let Some(listed) = request
            .spec
            .options
            .as_ref()
            .and_then(|options| options.get("files"))
        {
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
        }
        let mut runs = lock(&self.runs);
        let entry = runs
            .entry(request.run.clone())
            .or_insert_with(|| RunWorkspaces {
                family: Arc::new(Family::default()),
                roots: BTreeMap::new(),
            });
        let workspace = MemoryWorkspace::with_files(
            request.id.clone(),
            files,
            request.spec.grants.clone().unwrap_or_default(),
            entry.family.clone(),
        );
        entry.roots.insert(request.id, workspace.clone());
        Ok(workspace)
    }
}

#[cfg(test)]
mod tests {
    use reins_protocol::common::EffectClass;

    use super::*;

    const PATCH: &str = "--- a/shout.py\n+++ b/shout.py\n@@ -1,2 +1,4 @@\n def shout(text):\n+    if not text:\n+        return \"\"\n     return text.upper() + \"!\"\n";

    #[tokio::test]
    async fn revisions_name_contents_and_diffs_check_base_hashes() {
        let workspace = MemoryWorkspace::new(
            "ws_1".parse().unwrap(),
            &[(
                "shout.py",
                "def shout(text):\n    return text.upper() + \"!\"\n",
            )],
            vec![EffectClass::FsRead],
        );
        assert_eq!(workspace.revision().await.unwrap(), "rev_1");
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
        assert_eq!(after, "rev_2");
        let stale = workspace.apply_diff(PATCH, &expected).await.unwrap_err();
        assert_eq!(stale.code, ErrorCode::StaleRevision);
        assert_eq!(
            workspace.revision().await.unwrap(),
            "rev_2",
            "a stale diff changes nothing"
        );
        let diff = workspace.diff(&"rev_1".parse().unwrap()).await.unwrap();
        assert_eq!(diff.text, PATCH);
        let mut produced = BaseHashes::new();
        produced.insert(
            "shout.py".to_owned(),
            workspace.hash("shout.py").await.unwrap(),
        );
        assert_eq!(
            workspace.revert(PATCH, &produced).await.unwrap(),
            "rev_1",
            "equal content, equal revision"
        );
        let fork = workspace.fork("ws_2".parse().unwrap()).await.unwrap();
        assert_eq!(fork.base_revision(), "rev_1");
        fork.write("new.txt", Some(b"x".to_vec())).await.unwrap();
        assert_eq!(fork.revision().await.unwrap(), "rev_3");
        assert_eq!(workspace.revision().await.unwrap(), "rev_1");
    }

    #[tokio::test]
    async fn the_provider_reopens_what_it_opened() {
        let provider = MemoryWorkspaces::new();
        let spec = MemoryWorkspaces::spec(&[("a.txt", "a\n")], vec![EffectClass::FsRead]);
        let request = OpenWorkspace {
            run: "r".parse().unwrap(),
            id: "ws_1".parse().unwrap(),
            spec,
            parent: None,
            reopen: false,
        };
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
                id: "ws_2".parse().unwrap(),
                parent: Some("ws_1".parse().unwrap()),
                reopen: true,
                ..request.clone()
            })
            .await
            .unwrap();
        assert_eq!(found.id(), fork.id());
        let missing = provider
            .open(OpenWorkspace {
                run: "other".parse().unwrap(),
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
}
