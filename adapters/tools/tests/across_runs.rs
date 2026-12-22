//! Revisions across runs (contracts entry 8), workspaces opened from another run's revision
//! (`RevisionSource`), and listing and reading at a revision (entries 5 and 9).

use std::collections::BTreeMap;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use reins_core::testing::workspace_suite::{self, Subject, SEED};
#[cfg(unix)]
use reins_core::workspace::{Diff, Listing, TreeKind};
use reins_core::workspace::{OpenWorkspace, RevisionSource, Workspace, WorkspaceProvider};
#[cfg(unix)]
use reins_protocol::common::{BaseHashes, EffectClasses};
use reins_protocol::common::{EffectClass, WorkspaceKind};
use reins_protocol::ident::{RevisionId, RunId, WorkspaceId};
use reins_protocol::{ErrorCode, ErrorObject};
use reins_tools::objects::FailAfter;
use reins_tools::{DirWorkspace, DirWorkspaces};
use tempfile::TempDir;

fn grants() -> Vec<EffectClass> {
    vec![EffectClass::FsRead, EffectClass::FsWrite]
}

fn run(name: &str) -> RunId {
    RunId::new(name).unwrap()
}

fn ws(name: &str) -> WorkspaceId {
    WorkspaceId::new(name).unwrap()
}

fn write_files(root: &Path, files: &[(&str, &str)]) {
    for (path, content) in files {
        let full = root.join(path);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(full, content).unwrap();
    }
}

/// A temporary directory with a repository `repo` (and more, on demand) and a state directory.
struct Fixture {
    dir: TempDir,
    root: PathBuf,
    state: PathBuf,
}

impl Fixture {
    fn new(files: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        fs::create_dir_all(&root).unwrap();
        write_files(&root, files);
        let state = dir.path().join("state");
        Self {
            root: fs::canonicalize(&root).unwrap(),
            state,
            dir,
        }
    }

    /// Another repository next to the first.
    fn other_root(&self, name: &str, files: &[(&str, &str)]) -> PathBuf {
        let root = self.dir.path().join(name);
        fs::create_dir_all(&root).unwrap();
        write_files(&root, files);
        fs::canonicalize(root).unwrap()
    }

    fn provider(&self) -> DirWorkspaces {
        DirWorkspaces::new(&self.state).unwrap()
    }

    fn failing(&self, hook: &FailAfter) -> DirWorkspaces {
        DirWorkspaces::builder(&self.state)
            .fail_after(hook.clone())
            .build()
            .unwrap()
    }
}

fn request(kind: WorkspaceKind, root: &Path, run_id: &str, id: &str) -> OpenWorkspace {
    OpenWorkspace::new(
        run(run_id),
        ws(id),
        DirWorkspaces::spec(kind, root, grants()),
    )
}

async fn open(
    provider: &DirWorkspaces,
    kind: WorkspaceKind,
    root: &Path,
    run_id: &str,
) -> Arc<DirWorkspace> {
    provider
        .open_dir(request(kind, root, run_id, "ws_1"))
        .await
        .unwrap()
}

fn source(run_id: &str, revision: &RevisionId) -> RevisionSource {
    RevisionSource::new(run(run_id), ws("ws_1"), revision.clone())
}

async fn open_from(
    provider: &DirWorkspaces,
    root: &Path,
    run_id: &str,
    from: RevisionSource,
) -> Result<Arc<dyn Workspace>, ErrorObject> {
    let mut request = request(WorkspaceKind::Disposable, root, run_id, "ws_1");
    request.source = Some(from);
    provider.open(request).await
}

fn data(error: &ErrorObject, name: &str) -> Option<String> {
    error
        .data_member(name)
        .and_then(|value| value.as_str())
        .map(str::to_owned)
}

/// Every file under `dir` with its bytes (links as their targets).
fn snapshot(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        let Ok(entries) = fs::read_dir(&next) else {
            continue;
        };
        for entry in entries {
            let path = entry.unwrap().path();
            let rel = path
                .strip_prefix(dir)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.file_type().is_symlink() {
                let target = fs::read_link(&path).unwrap();
                files.insert(rel, target.to_string_lossy().as_bytes().to_vec());
            } else if meta.is_dir() {
                stack.push(path);
            } else {
                files.insert(rel, fs::read(&path).unwrap());
            }
        }
    }
    files
}

const FILES: &[(&str, &str)] = &[("a.txt", "one\n"), ("src/lib.rs", "fn main() {}\n")];

// ----------------------------------------------------------------------------------------
// Entry 8: one store per state directory, partitioned by root
// ----------------------------------------------------------------------------------------

/// A revision of another run over the same root is reachable: diffs from it, reads and listings
/// at it. Revert check: with per-run stores the diff fails with `not_found`.
#[tokio::test]
async fn a_revision_of_another_run_of_the_same_root_can_be_diffed() {
    let fixture = Fixture::new(FILES);
    let provider = fixture.provider();
    let first = open(&provider, WorkspaceKind::Disposable, &fixture.root, "run_a").await;
    let theirs = first
        .write("a.txt", Some(b"one\ntwo\n".to_vec()))
        .await
        .unwrap();
    let second = open(&provider, WorkspaceKind::Local, &fixture.root, "run_b").await;
    assert_eq!(
        first.root_key(),
        second.root_key(),
        "one root, one partition"
    );
    let diff = second.diff(&theirs).await.unwrap();
    assert_eq!(diff.base_revision, theirs);
    assert_eq!(diff.revision, second.revision().await.unwrap());
    assert!(diff.text.contains("-two\n"), "{}", diff.text);
    assert_eq!(
        second.read_at(&theirs, "a.txt", 100).await.unwrap(),
        Some((b"one\ntwo\n".to_vec(), 8))
    );
    let listing = second.list_entries(Some(&theirs), "", 10).await.unwrap();
    let paths: Vec<&str> = listing
        .entries
        .iter()
        .map(|entry| entry.path.as_str())
        .collect();
    assert_eq!(paths, ["a.txt", "src/lib.rs"]);
    // Also from another process (a provider of its own over the same state directory).
    let later = fixture.provider();
    let reopened = later
        .open(OpenWorkspace {
            reopen: true,
            ..request(WorkspaceKind::Local, &fixture.root, "run_b", "ws_1")
        })
        .await
        .unwrap();
    assert!(reopened
        .diff(&theirs)
        .await
        .unwrap()
        .text
        .contains("-two\n"));
}

/// Confinement: a revision of a run over another root is not found, by any operation, even
/// though it exists in the state directory.
#[tokio::test]
async fn a_revision_of_another_root_is_not_found() {
    let fixture = Fixture::new(FILES);
    let elsewhere = fixture.other_root("secret", &[("key.txt", "secret\n")]);
    let provider = fixture.provider();
    let other = open(&provider, WorkspaceKind::Local, &elsewhere, "run_other").await;
    let secret = other.revision().await.unwrap();
    let mine = open(
        &provider,
        WorkspaceKind::Disposable,
        &fixture.root,
        "run_mine",
    )
    .await;
    assert_ne!(other.root_key(), mine.root_key());
    let refusals: Vec<ErrorObject> = vec![
        mine.diff(&secret).await.unwrap_err(),
        mine.read_at(&secret, "key.txt", 100).await.unwrap_err(),
        mine.list_entries(Some(&secret), "", 10).await.unwrap_err(),
    ];
    for error in refusals {
        assert_eq!(error.code, ErrorCode::NotFound, "{error:?}");
        assert_eq!(data(&error, "revision"), Some(secret.to_string()));
    }
    // Identifiers that are not revisions of this kind are never looked up.
    for odd in ["rev_1", "../x", &".".repeat(200)] {
        let error = mine.diff(&RevisionId::new(odd).unwrap()).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::NotFound, "{odd}");
    }
}

/// A state directory written before the partitions: objects and manifests in the run's own
/// directory, no `root` file, no `root_key` in the metadata. Its workspaces reopen, diff and
/// read their revisions, and another run can open one of them as a source.
#[tokio::test]
async fn legacy_per_run_objects_are_still_read() {
    let fixture = Fixture::new(FILES);
    let provider = fixture.provider();
    let workspace = open(&provider, WorkspaceKind::Disposable, &fixture.root, "run_1").await;
    let base = workspace.base_revision();
    let changed = workspace
        .write("a.txt", Some(b"changed\n".to_vec()))
        .await
        .unwrap();
    drop((workspace, provider));
    // Lay the state out the old way.
    let run_dir = fixture.state.join("runs/run_1");
    let roots = fixture.state.join("roots");
    let partition = fs::read_dir(&roots)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    fs::rename(partition.join("objects"), run_dir.join("objects")).unwrap();
    fs::remove_dir_all(&roots).unwrap();
    fs::remove_file(run_dir.join("root")).unwrap();
    let meta_path = run_dir.join("workspaces/ws_1/meta.json");
    let mut meta: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&meta_path).unwrap()).unwrap();
    meta.as_object_mut().unwrap().remove("root_key");
    meta.as_object_mut().unwrap().remove("source");
    fs::write(&meta_path, meta.to_string()).unwrap();

    let provider = fixture.provider();
    let reopened = provider
        .open_dir(OpenWorkspace {
            reopen: true,
            ..request(WorkspaceKind::Disposable, &fixture.root, "run_1", "ws_1")
        })
        .await
        .unwrap();
    assert_eq!(reopened.revision().await.unwrap(), changed);
    let diff = reopened.diff(&base).await.unwrap();
    assert!(diff.text.contains("-one\n+changed\n"), "{}", diff.text);
    assert_eq!(
        reopened.read_at(&base, "a.txt", 100).await.unwrap(),
        Some((b"one\n".to_vec(), 4))
    );
    // The derived partition is the root's, as for a workspace opened today.
    let today = open(&provider, WorkspaceKind::Local, &fixture.root, "run_2").await;
    assert_eq!(reopened.root_key(), today.root_key());
    // Opened from by another run: the objects join the partition; the old run is only read.
    let before = snapshot(&run_dir);
    let opened = open_from(&provider, &fixture.root, "run_3", source("run_1", &base))
        .await
        .unwrap();
    assert_eq!(opened.revision().await.unwrap(), base);
    assert_eq!(snapshot(&run_dir), before);
    provider.remove_run(&run("run_1")).unwrap();
    provider.collect_garbage().unwrap();
    assert_eq!(
        opened.read_at(&base, "a.txt", 100).await.unwrap(),
        Some((b"one\n".to_vec(), 4))
    );
}

/// Runs `operation` once with a counting seam, then once per write with every write from that
/// one on failing (a crash just before it), each time on a fresh state directory; `check` then
/// inspects the state through a provider without the seam. Returns the names of the writes.
async fn at_each_write<Op, OpFut, Check, CheckFut>(
    files: &[(&str, &str)],
    prepare: impl Fn(&Fixture),
    operation: Op,
    check: Check,
) -> Vec<&'static str>
where
    Op: Fn(Arc<Fixture>, DirWorkspaces) -> OpFut,
    OpFut: Future<Output = Result<(), ErrorObject>>,
    Check: Fn(Arc<Fixture>, usize) -> CheckFut,
    CheckFut: Future<Output = ()>,
{
    let counting = FailAfter::counting();
    let fixture = Arc::new(Fixture::new(files));
    prepare(&fixture);
    let before = counting.writes().len();
    operation(fixture.clone(), fixture.failing(&counting))
        .await
        .unwrap();
    let writes: Vec<&'static str> = counting.writes()[before..].to_vec();
    assert!(!writes.is_empty());
    for (index, point) in writes.iter().enumerate() {
        let fixture = Arc::new(Fixture::new(files));
        prepare(&fixture);
        let hook = FailAfter::from(index);
        let result = operation(fixture.clone(), fixture.failing(&hook)).await;
        assert!(
            result.is_err(),
            "the operation succeeded with write {index} ({point}) failing"
        );
        check(fixture, index).await;
    }
    writes
}

/// CW 3.5: a crash before each new write of a snapshot (objects, the shared manifest, the
/// marker, `<run>/root`, the metadata) leaves a state whose workspace, after a restart, reopens
/// or opens again, has a readable revision and a correct diff, also after garbage collection.
#[tokio::test]
async fn a_snapshot_interrupted_at_each_write_leaves_a_readable_state() {
    let operation = |fixture: Arc<Fixture>, provider: DirWorkspaces| async move {
        let workspace = provider
            .open_dir(request(
                WorkspaceKind::Disposable,
                &fixture.root,
                "run_1",
                "ws_1",
            ))
            .await?;
        workspace
            .write("a.txt", Some(b"one\nchanged\n".to_vec()))
            .await?;
        workspace.write("new.txt", Some(b"new\n".to_vec())).await?;
        Ok(())
    };
    let check = |fixture: Arc<Fixture>, index: usize| async move {
        let provider = fixture.provider();
        let opened = fixture
            .state
            .join("runs/run_1/workspaces/ws_1/meta.json")
            .is_file();
        let workspace = provider
            .open_dir(OpenWorkspace {
                reopen: opened,
                ..request(WorkspaceKind::Disposable, &fixture.root, "run_1", "ws_1")
            })
            .await
            .unwrap_or_else(|error| panic!("after a failure at write {index}: {error:?}"));
        let base = workspace.base_revision();
        for round in 0..2 {
            let revision = workspace.revision().await.unwrap();
            let diff = workspace.diff(&base).await.unwrap();
            assert_eq!(diff.revision, revision);
            let current = workspace.read("a.txt").await.unwrap().unwrap();
            assert_eq!(
                diff.text.contains("+changed"),
                current == b"one\nchanged\n",
                "write {index}, round {round}: {}",
                diff.text
            );
            assert_eq!(
                workspace.read_at(&base, "a.txt", 100).await.unwrap(),
                Some((b"one\n".to_vec(), 4)),
                "write {index}, round {round}"
            );
            provider.collect_garbage().unwrap();
        }
    };
    let writes = at_each_write(FILES, |_| {}, operation, check).await;
    for point in ["root", "object", "manifest", "marker", "meta"] {
        assert!(writes.contains(&point), "{point} in {writes:?}");
    }
}

// ----------------------------------------------------------------------------------------
// RevisionSource
// ----------------------------------------------------------------------------------------

/// A provider over a temporary root holding [`SEED`] and a temporary state directory.
struct SuiteProvider {
    inner: DirWorkspaces,
    _dir: TempDir,
}

#[async_trait]
impl WorkspaceProvider for SuiteProvider {
    async fn open(&self, request: OpenWorkspace) -> Result<Arc<dyn Workspace>, ErrorObject> {
        self.inner.open(request).await
    }

    async fn discard(&self, run: &RunId, id: &WorkspaceId) -> Result<(), ErrorObject> {
        self.inner.discard(run, id).await
    }

    async fn release_run(&self, run: &RunId) -> Result<bool, ErrorObject> {
        self.inner.release_run(run).await
    }
}

/// PL 4.1, R8.8: directory workspaces pass core's provider suite.
#[tokio::test]
async fn dir_workspaces_pass_the_workspace_suite() {
    workspace_suite::assert_conforms(|| async {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("seed");
        fs::create_dir_all(&root).unwrap();
        write_files(&root, SEED);
        let inner = DirWorkspaces::new(dir.path().join("state")).unwrap();
        let spec = DirWorkspaces::spec(
            WorkspaceKind::Disposable,
            &fs::canonicalize(&root).unwrap(),
            grants(),
        );
        Subject::new(Arc::new(SuiteProvider { inner, _dir: dir }), spec)
    })
    .await;
}

/// A source open never writes the source run's directory, and never reads the root of a
/// `local` source: its content comes from the object store.
#[tokio::test]
async fn a_source_open_reads_only_the_store() {
    let fixture = Fixture::new(FILES);
    let provider = fixture.provider();
    let origin = open(&provider, WorkspaceKind::Local, &fixture.root, "run_a").await;
    let produced = origin
        .write("a.txt", Some(b"produced\n".to_vec()))
        .await
        .unwrap();
    drop(origin);
    let source_dir = fixture.state.join("runs/run_a");
    let before = snapshot(&source_dir);
    // The root is gone: a source open must not need it.
    let moved = fixture.root.with_extension("moved");
    fs::rename(&fixture.root, &moved).unwrap();
    let opened = open_from(&provider, &moved, "run_b", source("run_a", &produced))
        .await
        .unwrap();
    assert_eq!(opened.revision().await.unwrap(), produced);
    assert_eq!(opened.base_revision(), produced);
    assert_eq!(opened.kind(), WorkspaceKind::Disposable);
    assert_eq!(
        opened.read("a.txt").await.unwrap().unwrap(),
        b"produced\n".to_vec()
    );
    assert_eq!(snapshot(&source_dir), before, "the source run is only read");
    let dir = opened
        .as_any()
        .and_then(|any| any.downcast_ref::<DirWorkspace>())
        .unwrap();
    assert_eq!(dir.source(), Some(&source("run_a", &produced)));
    assert!(dir
        .path()
        .starts_with(fs::canonicalize(&fixture.state).unwrap()));
}

/// Executable bits and links of the source revision are materialized as they were.
#[cfg(unix)]
#[tokio::test]
async fn a_source_open_keeps_modes_and_links() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new(FILES);
    let script = fixture.root.join("run.sh");
    fs::write(&script, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink("a.txt", fixture.root.join("link")).unwrap();
    let provider = fixture.provider();
    let origin = open(&provider, WorkspaceKind::Disposable, &fixture.root, "run_a").await;
    let revision = origin.revision().await.unwrap();
    let opened = open_from(
        &provider,
        &fixture.root,
        "run_b",
        source("run_a", &revision),
    )
    .await
    .unwrap();
    assert_eq!(opened.revision().await.unwrap(), revision);
    let listing = opened.list_entries(None, "", 10).await.unwrap();
    let kinds: Vec<(String, TreeKind)> = listing
        .entries
        .iter()
        .map(|entry| (entry.path.clone(), entry.kind))
        .collect();
    assert_eq!(
        kinds,
        [
            ("a.txt".to_owned(), TreeKind::File),
            ("link".to_owned(), TreeKind::Link),
            ("run.sh".to_owned(), TreeKind::Executable),
            ("src/lib.rs".to_owned(), TreeKind::File),
        ]
    );
}

/// Files the source counted although its ignore rules exclude them (tracked by git, or kept)
/// count in the opener too, so the opener starts at exactly the source revision.
#[tokio::test]
async fn a_source_open_counts_every_path_of_the_revision() {
    let fixture = Fixture::new(&[
        ("a.txt", "a\n"),
        (".gitignore", "*.log\n"),
        ("kept.log", "kept\n"),
    ]);
    let provider = fixture.provider();
    let mut opening = request(WorkspaceKind::Disposable, &fixture.root, "run_a", "ws_1");
    opening.spec.options = Some(
        serde_json::json!({"keep": ["kept.log"]})
            .as_object()
            .unwrap()
            .clone(),
    );
    let origin = provider.open_dir(opening).await.unwrap();
    let revision = origin.revision().await.unwrap();
    assert!(origin
        .list()
        .await
        .unwrap()
        .contains(&"kept.log".to_owned()));
    // The source's metadata is gone (its run was released): the opener keeps the paths itself.
    provider.remove_run(&run("run_a")).unwrap();
    let mut opener = request(WorkspaceKind::Disposable, &fixture.root, "run_b", "ws_1");
    opener.source = Some(source("run_a", &revision));
    // Not reachable any more: the source run used it, and nobody else does.
    assert_eq!(
        provider.open(opener.clone()).await.unwrap_err().code,
        ErrorCode::NotFound
    );
    // With the source run still there, but its metadata lost, the keep list is rebuilt.
    let origin = open(&provider, WorkspaceKind::Disposable, &fixture.root, "run_c").await;
    let mut kept = request(WorkspaceKind::Disposable, &fixture.root, "run_c", "ws_1");
    kept.spec.options = Some(
        serde_json::json!({"keep": ["kept.log"]})
            .as_object()
            .unwrap()
            .clone(),
    );
    let origin_kept = provider.open_dir(kept).await.unwrap();
    let revision = origin_kept.revision().await.unwrap();
    drop((origin, origin_kept));
    fs::remove_file(fixture.state.join("runs/run_c/workspaces/ws_1/meta.json")).unwrap();
    opener.source = Some(source("run_c", &revision));
    let opened = provider.open(opener).await.unwrap();
    assert_eq!(opened.revision().await.unwrap(), revision);
    assert!(opened
        .list()
        .await
        .unwrap()
        .contains(&"kept.log".to_owned()));
}

/// PL 4.1: a crash before each write of a source open (the opener's root and marker, the
/// materialized files, the rename, the metadata) leaves a state from which the open, repeated
/// after a restart, gives the source revision; nothing of the source run changes.
#[tokio::test]
async fn a_source_open_interrupted_at_each_write_reopens() {
    let prepare = |fixture: &Fixture| {
        let provider = fixture.provider();
        let root = fixture.root.clone();
        let runtime = tokio::runtime::Handle::current();
        // Prepared on a thread of its own: this closure is not async.
        std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    runtime.block_on(async {
                        let origin =
                            open(&provider, WorkspaceKind::Disposable, &root, "run_a").await;
                        origin
                            .write("a.txt", Some(b"source\n".to_vec()))
                            .await
                            .unwrap();
                    })
                })
                .join()
                .unwrap();
        });
    };
    let revision = |fixture: &Fixture| {
        let meta: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(fixture.state.join("runs/run_a/workspaces/ws_1/meta.json"))
                .unwrap(),
        )
        .unwrap();
        // The source's current revision: its last marker.
        let markers: Vec<String> = fs::read_dir(fixture.state.join("runs/run_a/revisions"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        let base = meta["base_revision"].as_str().unwrap().to_owned();
        let other: Vec<&String> = markers
            .iter()
            .filter(|name| **name != format!("{base}.json"))
            .collect();
        assert_eq!(other.len(), 1, "{markers:?}");
        RevisionId::new(other[0].trim_end_matches(".json")).unwrap()
    };
    let operation = move |fixture: Arc<Fixture>, provider: DirWorkspaces| async move {
        let produced = revision(&fixture);
        open_from(
            &provider,
            &fixture.root,
            "run_b",
            source("run_a", &produced),
        )
        .await
        .map(drop)
    };
    let check = move |fixture: Arc<Fixture>, index: usize| async move {
        let produced = revision(&fixture);
        let source_dir = fixture.state.join("runs/run_a");
        let before = snapshot(&source_dir);
        let provider = fixture.provider();
        let opened = open_from(
            &provider,
            &fixture.root,
            "run_b",
            source("run_a", &produced),
        )
        .await
        .unwrap_or_else(|error| panic!("after a failure at write {index}: {error:?}"));
        assert_eq!(opened.revision().await.unwrap(), produced, "write {index}");
        assert_eq!(opened.base_revision(), produced);
        assert_eq!(
            opened.read("a.txt").await.unwrap().unwrap(),
            b"source\n".to_vec()
        );
        assert_eq!(snapshot(&source_dir), before);
        // No temporary tree is left behind.
        let dir = fixture.state.join("runs/run_b/workspaces/ws_1");
        let names: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            names.iter().all(|name| !name.starts_with(".reins-tmp.")),
            "{names:?}"
        );
    };
    let writes = at_each_write(FILES, prepare, operation, check).await;
    let first_tree = writes.iter().position(|point| *point == "tree").unwrap();
    assert_eq!(
        &writes[..first_tree],
        ["root", "marker"],
        "the opener's root and marker come first: {writes:?}"
    );
    assert_eq!(writes.last(), Some(&"meta"), "the metadata comes last");
    assert!(writes.contains(&"tree_rename"));
}

/// PL 4.1 revert check: the source run is released and garbage is collected while the opener
/// materializes the revision; the opener's marker, written first, keeps the objects. Revert
/// check: without the marker the objects are deleted and the open fails.
#[tokio::test]
async fn gc_during_a_source_open_keeps_the_source_objects() {
    let fixture = Fixture::new(FILES);
    let provider = fixture.provider();
    let origin = open(&provider, WorkspaceKind::Disposable, &fixture.root, "run_a").await;
    let produced = origin
        .write("a.txt", Some(b"only in the source run\n".to_vec()))
        .await
        .unwrap();
    drop(origin);
    let hook = FailAfter::counting();
    let state = fixture.state.clone();
    let reports = Arc::new(Mutex::new(Vec::new()));
    let seen = reports.clone();
    hook.observe(move |_, point| {
        if point == "tree" && seen.lock().unwrap().is_empty() {
            let other = DirWorkspaces::new(&state).unwrap();
            other.remove_run(&run("run_a")).unwrap();
            seen.lock().unwrap().push(other.collect_garbage().unwrap());
        }
    });
    let opener = fixture.failing(&hook);
    let opened = open_from(&opener, &fixture.root, "run_b", source("run_a", &produced))
        .await
        .unwrap();
    let report = reports.lock().unwrap()[0];
    assert_eq!(report.busy, 0, "{report:?}");
    assert!(
        report.objects > 0,
        "the source's other objects went: {report:?}"
    );
    assert!(!fixture.state.join("runs/run_a").exists());
    assert_eq!(opened.revision().await.unwrap(), produced);
    assert_eq!(
        opened.read("a.txt").await.unwrap().unwrap(),
        b"only in the source run\n".to_vec()
    );
    opened.write("a.txt", None).await.unwrap();
    provider.collect_garbage().unwrap();
    assert!(opened
        .diff(&produced)
        .await
        .unwrap()
        .text
        .contains("-only in the source run"));
}

// ----------------------------------------------------------------------------------------
// Entries 5 and 9: listing and reading at a revision
// ----------------------------------------------------------------------------------------

/// A workspace that counts the reads of its inner workspace.
#[cfg(unix)]
struct Counting {
    inner: Arc<dyn Workspace>,
    reads: Mutex<usize>,
}

#[cfg(unix)]
#[async_trait]
impl Workspace for Counting {
    fn id(&self) -> &WorkspaceId {
        self.inner.id()
    }
    fn kind(&self) -> WorkspaceKind {
        self.inner.kind()
    }
    fn grants(&self) -> EffectClasses {
        self.inner.grants()
    }
    fn base_revision(&self) -> RevisionId {
        self.inner.base_revision()
    }
    async fn revision(&self) -> Result<RevisionId, ErrorObject> {
        self.inner.revision().await
    }
    async fn read(&self, path: &str) -> Result<Option<Vec<u8>>, ErrorObject> {
        *self.reads.lock().unwrap() += 1;
        self.inner.read(path).await
    }
    async fn read_limited(
        &self,
        path: &str,
        limit: u64,
    ) -> Result<Option<(Vec<u8>, u64)>, ErrorObject> {
        *self.reads.lock().unwrap() += 1;
        self.inner.read_limited(path, limit).await
    }
    async fn list(&self) -> Result<Vec<String>, ErrorObject> {
        self.inner.list().await
    }
    async fn list_entries(
        &self,
        at: Option<&RevisionId>,
        prefix: &str,
        limit: usize,
    ) -> Result<Listing, ErrorObject> {
        self.inner.list_entries(at, prefix, limit).await
    }
    async fn write(&self, path: &str, content: Option<Vec<u8>>) -> Result<RevisionId, ErrorObject> {
        self.inner.write(path, content).await
    }
    async fn apply_diff(
        &self,
        diff: &str,
        expected: &BaseHashes,
    ) -> Result<RevisionId, ErrorObject> {
        self.inner.apply_diff(diff, expected).await
    }
    async fn revert(&self, diff: &str, expected: &BaseHashes) -> Result<RevisionId, ErrorObject> {
        self.inner.revert(diff, expected).await
    }
    async fn diff(&self, from: &RevisionId) -> Result<Diff, ErrorObject> {
        self.inner.diff(from).await
    }
    async fn fork(&self, id: WorkspaceId) -> Result<Arc<dyn Workspace>, ErrorObject> {
        self.inner.fork(id).await
    }
}

/// CW 4.6: listing the current content reads no file: no read goes through the workspace, a
/// named pipe in the tree neither blocks nor appears, and a 64 GiB sparse file is listed with its
/// size at once (reading it would take minutes).
#[cfg(unix)]
#[tokio::test]
async fn list_entries_reads_no_file() {
    let fixture = Fixture::new(FILES);
    let status = std::process::Command::new("mkfifo")
        .arg(fixture.root.join("pipe"))
        .status()
        .unwrap();
    assert!(status.success());
    std::os::unix::fs::symlink("src/lib.rs", fixture.root.join("link")).unwrap();
    let provider = fixture.provider();
    let workspace = open(&provider, WorkspaceKind::Local, &fixture.root, "run_1").await;
    let big = fs::File::create(fixture.root.join("big.bin")).unwrap();
    big.set_len(64 << 30).unwrap();
    drop(big);
    let counting = Counting {
        inner: workspace,
        reads: Mutex::new(0),
    };
    let started = Instant::now();
    let listing = tokio::time::timeout(
        Duration::from_secs(20),
        counting.list_entries(None, "", 100),
    )
    .await
    .expect("listing blocked")
    .unwrap();
    assert!(started.elapsed() < Duration::from_secs(10));
    let entries: Vec<(&str, TreeKind, u64)> = listing
        .entries
        .iter()
        .map(|entry| (entry.path.as_str(), entry.kind, entry.size))
        .collect();
    assert_eq!(
        entries,
        [
            ("a.txt", TreeKind::File, 4),
            ("big.bin", TreeKind::File, 64 << 30),
            ("link", TreeKind::Link, 10),
            ("src/lib.rs", TreeKind::File, 13),
        ]
    );
    assert!(!listing.truncated);
    assert_eq!(*counting.reads.lock().unwrap(), 0);
}

/// CW 4.6: a file read at a past revision gives the content it had then, after it changed and
/// after it was deleted; listings at that revision show that content's entries.
#[tokio::test]
async fn read_at_past_revision_after_the_file_changed() {
    let fixture = Fixture::new(FILES);
    let provider = fixture.provider();
    let workspace = open(&provider, WorkspaceKind::Disposable, &fixture.root, "run_1").await;
    let base = workspace.base_revision();
    workspace
        .write("a.txt", Some(b"two\n".to_vec()))
        .await
        .unwrap();
    let middle = workspace.revision().await.unwrap();
    workspace.write("a.txt", None).await.unwrap();
    workspace
        .write("src/lib.rs", Some(b"x".repeat(5000)))
        .await
        .unwrap();
    for (revision, expected) in [(&base, Some("one\n")), (&middle, Some("two\n"))] {
        assert_eq!(
            workspace.read_at(revision, "a.txt", 100).await.unwrap(),
            expected.map(|text| (text.as_bytes().to_vec(), text.len() as u64))
        );
    }
    assert_eq!(workspace.read("a.txt").await.unwrap(), None);
    // A limit cuts the content, not the size.
    let current = workspace.revision().await.unwrap();
    assert_eq!(
        workspace.read_at(&current, "src/lib.rs", 10).await.unwrap(),
        Some((b"x".repeat(10), 5000))
    );
    assert_eq!(
        workspace.read_at(&current, "a.txt", 10).await.unwrap(),
        None
    );
    let at_base = workspace.list_entries(Some(&base), "", 10).await.unwrap();
    let sizes: Vec<(&str, u64)> = at_base
        .entries
        .iter()
        .map(|entry| (entry.path.as_str(), entry.size))
        .collect();
    assert_eq!(sizes, [("a.txt", 4), ("src/lib.rs", 13)]);
    // Paths are checked as for every read.
    for bad in ["../a.txt", "/etc/passwd", ".git/config"] {
        assert_eq!(
            workspace.read_at(&base, bad, 10).await.unwrap_err().code,
            ErrorCode::ValidationFailed,
            "{bad}"
        );
    }
}

/// CW 4.6: a listing of a large tree stops at its limit and says so, at the current content and
/// at a revision, within a time bound. The files share one content, so the open stores one
/// object.
#[tokio::test]
async fn listing_100k_files_stops_at_limit() {
    const COUNT: usize = 100_000;
    let fixture = Fixture::new(&[]);
    for dir in 0..100 {
        let path = fixture.root.join(format!("d{dir:03}"));
        fs::create_dir_all(&path).unwrap();
        for file in 0..COUNT / 100 {
            fs::write(path.join(format!("f{file:04}.txt")), "x").unwrap();
        }
    }
    let provider = fixture.provider();
    let workspace = open(&provider, WorkspaceKind::Local, &fixture.root, "run_1").await;
    let revision = workspace.revision().await.unwrap();
    for at in [None, Some(&revision)] {
        let started = Instant::now();
        let listing = workspace.list_entries(at, "", 1_000).await.unwrap();
        let elapsed = started.elapsed();
        assert_eq!(listing.entries.len(), 1_000);
        assert!(listing.truncated);
        assert_eq!(listing.entries[0].path, "d000/f0000.txt");
        assert_eq!(listing.entries[999].path, "d000/f0999.txt");
        assert!(elapsed < Duration::from_secs(30), "{elapsed:?}");
        let all = workspace
            .list_entries(at, "", reins_core::workspace::MAX_LIST_ENTRIES)
            .await
            .unwrap();
        assert_eq!(all.entries.len(), COUNT);
        assert!(!all.truncated);
        let under = workspace.list_entries(at, "d099", 20_000).await.unwrap();
        assert_eq!(under.entries.len(), COUNT / 100);
    }
}

/// Several opens of one workspace from a revision at the same moment (the engine reads the
/// partial result of a child run while it activates the child; an engine that lost its lease is
/// still opening when the next one starts): one of them puts the content in place and the others
/// find it there. None fails, and none puts the source's content back over what an earlier one
/// has written since. With one provider, and with several as in several processes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn opens_of_one_workspace_at_once_share_its_content() {
    let files: Vec<(String, String)> = (0..12)
        .map(|index| (format!("src/{index}.txt"), format!("file {index}\n")))
        .collect();
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(path, content)| (path.as_str(), content.as_str()))
        .collect();
    let fixture = Fixture::new(&files);
    let first = fixture.provider();
    let base = open(&first, WorkspaceKind::Local, &fixture.root, "run_a")
        .await
        .revision()
        .await
        .unwrap();
    for processes in [1, 6] {
        let providers: Vec<DirWorkspaces> = (0..processes).map(|_| fixture.provider()).collect();
        for round in 0..12 {
            let name = format!("run_{processes}_{round}");
            let barrier = Arc::new(tokio::sync::Barrier::new(6));
            let opens: Vec<_> = (0..6)
                .map(|index| {
                    let provider = providers[index % processes].clone();
                    let (root, name) = (fixture.root.clone(), name.clone());
                    let (base, barrier) = (base.clone(), barrier.clone());
                    tokio::spawn(async move {
                        barrier.wait().await;
                        // Some come a little later, while the first is at work.
                        tokio::time::sleep(Duration::from_micros(300 * index as u64)).await;
                        let opened = open_from(&provider, &root, &name, source("run_a", &base))
                            .await
                            .map_err(|error| error.to_string())?;
                        opened
                            .write(&format!("new/{index}.txt"), Some(b"written\n".to_vec()))
                            .await
                            .map_err(|error| error.to_string())
                    })
                })
                .collect();
            for (index, opened) in opens.into_iter().enumerate() {
                let written = opened.await.unwrap();
                assert!(written.is_ok(), "{name}, open {index}: {written:?}");
            }
            let left = open_from(&providers[0], &fixture.root, &name, source("run_a", &base))
                .await
                .unwrap()
                .list()
                .await
                .unwrap();
            let written = left.iter().filter(|path| path.starts_with("new/")).count();
            assert_eq!((left.len(), written), (18, 6), "{name}: {left:?}");
        }
    }
}
