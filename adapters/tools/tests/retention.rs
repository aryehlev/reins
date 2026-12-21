//! Retention of a state directory (contracts P7): discarding workspaces, releasing runs through
//! the trash, and garbage collection of the shared object store under its lock.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use reins_core::workspace::{DiscardedWorkspace, OpenWorkspace, Workspace, WorkspaceProvider};
use reins_protocol::common::{EffectClass, WorkspaceKind};
use reins_protocol::ident::{RunId, WorkspaceId};
use reins_protocol::{ErrorCode, ErrorObject};
use reins_tools::objects::FailAfter;
use reins_tools::{DirWorkspace, DirWorkspaces, GcReport};
use tempfile::TempDir;

fn run(name: &str) -> RunId {
    RunId::new(name).unwrap()
}

fn ws(name: &str) -> WorkspaceId {
    WorkspaceId::new(name).unwrap()
}

struct Fixture {
    _dir: TempDir,
    root: PathBuf,
    state: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        fs::create_dir_all(root.join("dir")).unwrap();
        fs::write(root.join("a.txt"), "one\n").unwrap();
        fs::write(root.join("dir/b.txt"), "bee\n").unwrap();
        Self {
            root: fs::canonicalize(&root).unwrap(),
            state: dir.path().join("state"),
            _dir: dir,
        }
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

    fn request(&self, kind: WorkspaceKind, run_id: &str, id: &str) -> OpenWorkspace {
        OpenWorkspace::new(
            run(run_id),
            ws(id),
            DirWorkspaces::spec(
                kind,
                &self.root,
                vec![EffectClass::FsRead, EffectClass::FsWrite],
            ),
        )
    }

    async fn open(
        &self,
        provider: &DirWorkspaces,
        kind: WorkspaceKind,
        run_id: &str,
    ) -> Arc<DirWorkspace> {
        provider
            .open_dir(self.request(kind, run_id, "ws_1"))
            .await
            .unwrap()
    }

    /// Reopen a workspace through a provider of its own (another process, after a restart).
    async fn reopen(&self, run_id: &str, id: &str) -> Result<Arc<dyn Workspace>, ErrorObject> {
        let mut request = self.request(WorkspaceKind::Disposable, run_id, id);
        request.reopen = true;
        if id != "ws_1" {
            request.parent = Some(ws("ws_1"));
        }
        self.provider().open(request).await
    }

    fn run_dir(&self, run_id: &str) -> PathBuf {
        self.state.join("runs").join(run_id)
    }

    fn trash(&self) -> Vec<PathBuf> {
        match fs::read_dir(self.state.join("trash")) {
            Ok(entries) => entries.map(|entry| entry.unwrap().path()).collect(),
            Err(_) => Vec::new(),
        }
    }

    /// The files of the object store (its partitions), with their bytes, by their path in
    /// their partition (a partition's key depends on where the fixture is).
    fn store(&self) -> BTreeMap<String, Vec<u8>> {
        files(&self.state.join("roots"))
            .into_iter()
            .filter(|(path, _)| !path.ends_with("/lock"))
            .map(|(path, bytes)| {
                let (_, rest) = path.split_once('/').unwrap();
                (rest.to_owned(), bytes)
            })
            .collect()
    }
}

/// Every file under `dir` with its bytes (a link as its target).
fn files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut found = BTreeMap::new();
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
                .replace('\\', "/");
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.file_type().is_symlink() {
                let target = fs::read_link(&path).unwrap();
                found.insert(rel, target.to_string_lossy().as_bytes().to_vec());
            } else if meta.is_dir() {
                stack.push(path);
            } else {
                found.insert(rel, fs::read(&path).unwrap());
            }
        }
    }
    found
}

fn assert_gone(error: &ErrorObject, id: &str) {
    assert_eq!(error.code, ErrorCode::NotFound, "{error:?}");
    assert_eq!(
        error.data_member("workspace").and_then(|v| v.as_str()),
        Some(id)
    );
}

// ----------------------------------------------------------------------------------------
// Discard
// ----------------------------------------------------------------------------------------

/// A discard leaves a durable tombstone: a repeat succeeds, the copy is deleted, and every
/// later open (here by another provider, as after a restart) returns what is left of the
/// workspace, whose operations fail with `not_found` and `data.workspace`.
#[tokio::test]
async fn discard_is_idempotent_and_tombstones_survive_reopen() {
    let fixture = Fixture::new();
    let provider = fixture.provider();
    let first = fixture
        .open(&provider, WorkspaceKind::Disposable, "run_1")
        .await;
    let fork = first.fork(ws("ws_2")).await.unwrap();
    let changed = fork.write("a.txt", Some(b"fork\n".to_vec())).await.unwrap();
    let tree = fixture.run_dir("run_1").join("workspaces/ws_2/tree");
    assert!(tree.join("a.txt").is_file());

    provider.discard(&run("run_1"), &ws("ws_2")).await.unwrap();
    provider.discard(&run("run_1"), &ws("ws_2")).await.unwrap();
    assert!(!tree.exists(), "the copy is deleted");
    assert_gone(&fork.read("a.txt").await.unwrap_err(), "ws_2");
    assert_eq!(fork.revision().await.unwrap(), changed);

    let reopened = fixture.reopen("run_1", "ws_2").await.unwrap();
    assert!(DiscardedWorkspace::is_discarded(reopened.as_ref()));
    assert_eq!(reopened.revision().await.unwrap(), changed);
    assert_eq!(reopened.base_revision(), first.revision().await.unwrap());
    assert_gone(&reopened.list().await.unwrap_err(), "ws_2");
    assert_gone(&reopened.write("x", None).await.unwrap_err(), "ws_2");
    fixture
        .provider()
        .discard(&run("run_1"), &ws("ws_2"))
        .await
        .unwrap();

    // The revision it had stays reachable from the run's other workspaces.
    assert!(first.diff(&changed).await.unwrap().text.contains("-fork"));
    // The default workspace is untouched.
    assert_eq!(first.read("a.txt").await.unwrap().unwrap(), b"one\n");
    let unknown = provider
        .discard(&run("run_1"), &ws("ws_unknown"))
        .await
        .unwrap_err();
    assert_eq!(unknown.code, ErrorCode::NotFound);
}

/// A discarded local workspace keeps its directory: only the tombstone is written.
#[tokio::test]
async fn discarding_a_local_workspace_never_touches_its_root() {
    let fixture = Fixture::new();
    let provider = fixture.provider();
    let before = files(&fixture.root);
    fixture.open(&provider, WorkspaceKind::Local, "run_1").await;
    provider.discard(&run("run_1"), &ws("ws_1")).await.unwrap();
    assert_eq!(files(&fixture.root), before);
    let reopened = fixture
        .provider()
        .open(OpenWorkspace {
            reopen: true,
            ..fixture.request(WorkspaceKind::Local, "run_1", "ws_1")
        })
        .await
        .unwrap();
    assert!(DiscardedWorkspace::is_discarded(reopened.as_ref()));
}

/// A crash before each write of a discard (the snapshot of the revision it had, the tombstone,
/// the removal of the copy): the workspace stays usable or is discarded, and a repeated discard
/// finishes the job.
#[tokio::test]
async fn a_discard_interrupted_at_each_write_finishes_when_repeated() {
    async fn prepare(fixture: &Fixture) {
        let provider = fixture.provider();
        let first = fixture
            .open(&provider, WorkspaceKind::Disposable, "run_1")
            .await;
        let fork = first.fork(ws("ws_2")).await.unwrap();
        fork.write("a.txt", Some(b"fork\n".to_vec())).await.unwrap();
        // Changed behind the workspace's back: the discard snapshots it.
        fs::write(
            fixture
                .run_dir("run_1")
                .join("workspaces/ws_2/tree/new.txt"),
            "new\n",
        )
        .unwrap();
    }
    let counting = FailAfter::counting();
    let fixture = Fixture::new();
    prepare(&fixture).await;
    fixture
        .failing(&counting)
        .discard(&run("run_1"), &ws("ws_2"))
        .await
        .unwrap();
    let writes = counting.writes();
    assert!(writes.contains(&"tombstone"), "{writes:?}");
    assert_eq!(writes.last(), Some(&"remove_tree"), "{writes:?}");
    let tombstone = writes
        .iter()
        .position(|point| *point == "tombstone")
        .unwrap();
    assert!(
        writes[..tombstone].contains(&"marker"),
        "the revision it had is stored first: {writes:?}"
    );
    for (index, point) in writes.iter().enumerate() {
        let fixture = Fixture::new();
        prepare(&fixture).await;
        let failed = fixture
            .failing(&FailAfter::from(index))
            .discard(&run("run_1"), &ws("ws_2"))
            .await;
        assert!(failed.is_err(), "write {index} ({point}) failing");
        let reopened = fixture.reopen("run_1", "ws_2").await.unwrap();
        if index <= tombstone {
            assert!(!DiscardedWorkspace::is_discarded(reopened.as_ref()));
            assert_eq!(reopened.read("new.txt").await.unwrap().unwrap(), b"new\n");
        } else {
            assert!(DiscardedWorkspace::is_discarded(reopened.as_ref()));
        }
        fixture
            .provider()
            .discard(&run("run_1"), &ws("ws_2"))
            .await
            .unwrap();
        let after = fixture.reopen("run_1", "ws_2").await.unwrap();
        assert!(
            DiscardedWorkspace::is_discarded(after.as_ref()),
            "write {index}"
        );
        assert!(!fixture
            .run_dir("run_1")
            .join("workspaces/ws_2/tree")
            .exists());
        // The revision it had is readable from the run's default workspace.
        let first = fixture.reopen("run_1", "ws_1").await.unwrap();
        let had = after.revision().await.unwrap();
        assert_eq!(
            first.read_at(&had, "a.txt", 100).await.unwrap(),
            Some((b"fork\n".to_vec(), 5)),
            "write {index}"
        );
    }
}

// ----------------------------------------------------------------------------------------
// Release
// ----------------------------------------------------------------------------------------

/// Releasing a run renames its directory into the trash and removes it; the other runs of the
/// root keep their revisions, also after a collection.
#[tokio::test]
async fn release_run_moves_to_trash_then_deletes() {
    let fixture = Fixture::new();
    let provider = fixture.provider();
    let gone = fixture
        .open(&provider, WorkspaceKind::Disposable, "run_a")
        .await;
    let theirs = gone
        .write("a.txt", Some(b"only in run_a\n".to_vec()))
        .await
        .unwrap();
    let kept = fixture
        .open(&provider, WorkspaceKind::Disposable, "run_b")
        .await;
    let ours = kept
        .write("a.txt", Some(b"only in run_b\n".to_vec()))
        .await
        .unwrap();
    assert!(kept.diff(&theirs).await.is_ok());

    assert!(provider.release_run(&run("run_a")).await.unwrap());
    assert!(!fixture.run_dir("run_a").exists());
    assert!(fixture.trash().is_empty(), "{:?}", fixture.trash());
    // Releasing a released run succeeds, and says there was nothing left to release
    // (review finding S8P2-ROBUST-05: a sweeper counted repeats as releases).
    assert!(!provider.release_run(&run("run_a")).await.unwrap());
    assert!(!provider.release_run(&run("never_opened")).await.unwrap());

    let report = provider.collect_garbage().unwrap();
    assert_eq!(report.partitions, 1, "{report:?}");
    assert!(report.objects >= 1 && report.manifests >= 1, "{report:?}");
    let unreachable = kept.diff(&theirs).await.unwrap_err();
    assert_eq!(unreachable.code, ErrorCode::NotFound);
    assert_eq!(
        kept.read_at(&ours, "a.txt", 100).await.unwrap(),
        Some((b"only in run_b\n".to_vec(), 14))
    );
    let base = kept.base_revision();
    assert!(kept
        .diff(&base)
        .await
        .unwrap()
        .text
        .contains("+only in run_b"));
    let reopened = fixture.reopen("run_a", "ws_1").await;
    assert!(reopened.is_err(), "a released run has no workspaces");
}

/// A run's directory created ahead of its first workspace (`DirWorkspaces::run_dir`: the
/// runtime creates it before it starts a sandboxed worker, which may write only there), or left
/// empty by a crash right after: the provider uses it as it is, a collection ignores it, and a
/// release removes it.
#[tokio::test]
async fn a_run_directory_created_ahead_is_used_as_it_is() {
    let fixture = Fixture::new();
    let provider = fixture.provider();
    let dir = provider.run_dir(&run("run_a"));
    fs::create_dir_all(&dir).unwrap();
    // Compared canonical: the temporary directory is a link on macOS.
    assert_eq!(
        fs::canonicalize(&dir).unwrap(),
        fs::canonicalize(fixture.run_dir("run_a")).unwrap()
    );
    // An empty one of a run that never opened a workspace.
    fs::create_dir_all(provider.run_dir(&run("never_opened"))).unwrap();
    provider.collect_garbage().unwrap();
    assert!(dir.is_dir());

    let workspace = fixture
        .open(&provider, WorkspaceKind::Disposable, "run_a")
        .await;
    let written = workspace
        .write("a.txt", Some(b"in run_a\n".to_vec()))
        .await
        .unwrap();
    provider.collect_garbage().unwrap();
    assert_eq!(
        workspace.read_at(&written, "a.txt", 100).await.unwrap(),
        Some((b"in run_a\n".to_vec(), 9))
    );
    let reopened = fixture.reopen("run_a", "ws_1").await.unwrap();
    assert_eq!(
        reopened.read("a.txt").await.unwrap(),
        Some(b"in run_a\n".to_vec())
    );
    assert!(provider.release_run(&run("run_a")).await.unwrap());
    assert!(provider.release_run(&run("never_opened")).await.unwrap());
    assert!(!dir.exists() && !fixture.run_dir("never_opened").exists());
}

/// A removal a crash interrupted is finished when a provider starts, and by a collection.
#[test]
fn a_trash_left_by_a_crash_is_emptied_at_start() {
    let fixture = Fixture::new();
    let left = fixture
        .state
        .join("trash/0123-left/workspaces/ws_1/tree/dir");
    fs::create_dir_all(&left).unwrap();
    fs::write(left.join("file"), "x").unwrap();
    fixture.provider();
    assert!(fixture.trash().is_empty(), "{:?}", fixture.trash());

    let provider = fixture.provider();
    fs::create_dir_all(&left).unwrap();
    fs::write(fixture.state.join("trash/a-file"), "x").unwrap();
    let report = provider.collect_garbage().unwrap();
    assert_eq!(report.trash, 2, "{report:?}");
    assert!(fixture.trash().is_empty());
}

/// A release deletes only what is under the state directory: the root of a local workspace,
/// and what a disposable copy's links point to, stay.
#[tokio::test]
async fn release_run_never_touches_a_local_root() {
    let fixture = Fixture::new();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(fixture.root.join("dir"), fixture.root.join("into")).unwrap();
        std::os::unix::fs::symlink(fixture.root.join("a.txt"), fixture.root.join("file-link"))
            .unwrap();
    }
    let before = files(&fixture.root);
    let provider = fixture.provider();
    let local = fixture.open(&provider, WorkspaceKind::Local, "run_l").await;
    local.write("c.txt", Some(b"c\n".to_vec())).await.unwrap();
    let copy = fixture
        .open(&provider, WorkspaceKind::Disposable, "run_d")
        .await;
    assert!(copy.path().join("a.txt").is_file());
    #[cfg(unix)]
    assert!(fs::symlink_metadata(copy.path().join("into"))
        .unwrap()
        .file_type()
        .is_symlink());
    provider.release_run(&run("run_l")).await.unwrap();
    provider.release_run(&run("run_d")).await.unwrap();
    assert!(!fixture.run_dir("run_l").exists() && !fixture.run_dir("run_d").exists());
    let mut expected = before;
    expected.insert("c.txt".into(), b"c\n".to_vec());
    assert_eq!(files(&fixture.root), expected);
    provider.collect_garbage().unwrap();
    assert_eq!(files(&fixture.root), expected);
}

/// A crash before each write of a release (the rename into the trash, the removal) leaves the
/// run whole or in the trash; a repeated release or the next start finishes it.
#[tokio::test]
async fn a_release_interrupted_at_each_write_finishes_later() {
    let counting = FailAfter::counting();
    let fixture = Fixture::new();
    fixture
        .open(&fixture.provider(), WorkspaceKind::Disposable, "run_1")
        .await;
    fixture
        .failing(&counting)
        .remove_run(&run("run_1"))
        .unwrap();
    assert_eq!(counting.writes(), ["trash", "trash_remove"]);
    for index in 0..2 {
        let fixture = Fixture::new();
        fixture
            .open(&fixture.provider(), WorkspaceKind::Disposable, "run_1")
            .await;
        let provider = fixture.failing(&FailAfter::from(index));
        assert!(provider.remove_run(&run("run_1")).is_err());
        if index == 0 {
            assert!(fixture.run_dir("run_1").is_dir());
            assert!(fixture.reopen("run_1", "ws_1").await.is_ok());
            fixture.provider().remove_run(&run("run_1")).unwrap();
        } else {
            assert!(!fixture.run_dir("run_1").exists());
            assert_eq!(fixture.trash().len(), 1);
            fixture.provider();
        }
        assert!(!fixture.run_dir("run_1").exists());
        assert!(fixture.trash().is_empty(), "write {index}");
    }
}

// ----------------------------------------------------------------------------------------
// Garbage collection
// ----------------------------------------------------------------------------------------

/// A collection deletes the manifests and objects no marker names and the temporary files of
/// interrupted writes, and keeps every revision of every live run.
#[tokio::test]
async fn gc_keeps_referenced_and_removes_orphans() {
    let fixture = Fixture::new();
    let provider = fixture.provider();
    let first = fixture
        .open(&provider, WorkspaceKind::Disposable, "run_1")
        .await;
    let base = first.base_revision();
    let mut revisions = vec![base.clone()];
    for step in 0..3 {
        revisions.push(
            first
                .write("a.txt", Some(format!("step {step}\n").into_bytes()))
                .await
                .unwrap(),
        );
    }
    let partition = fixture.state.join("roots").join(first.root_key());
    let orphan = partition.join("objects/ff/".to_owned() + &"f".repeat(62));
    fs::create_dir_all(orphan.parent().unwrap()).unwrap();
    fs::write(&orphan, "orphan").unwrap();
    let temporary = partition.join("objects/ff/.reins-tmp.interrupted");
    fs::write(&temporary, "half").unwrap();
    let manifest = partition.join("revisions/rev_orphan.json");
    fs::write(&manifest, "{}").unwrap();
    let store = fixture.store();

    let report = provider.collect_garbage().unwrap();
    assert_eq!(
        (
            report.partitions,
            report.busy,
            report.objects,
            report.manifests,
            report.temporaries
        ),
        (1, 0, 1, 1, 1),
        "{report:?}"
    );
    assert!(!orphan.exists() && !temporary.exists() && !manifest.exists());
    let mut expected = store;
    for removed in [&orphan, &temporary, &manifest] {
        let rel = removed.strip_prefix(&partition).unwrap();
        assert!(expected
            .remove(&rel.to_string_lossy().replace('\\', "/"))
            .is_some());
    }
    assert_eq!(fixture.store(), expected, "nothing else went");
    for revision in &revisions {
        first.diff(revision).await.unwrap();
    }
    // Again: nothing to do.
    let again = provider.collect_garbage().unwrap();
    assert_eq!((again.objects, again.manifests), (0, 0), "{again:?}");
    let reopened = fixture.reopen("run_1", "ws_1").await.unwrap();
    assert_eq!(reopened.read("a.txt").await.unwrap().unwrap(), b"step 2\n");
    assert_eq!(
        reopened.read_at(&base, "a.txt", 100).await.unwrap(),
        Some((b"one\n".to_vec(), 4))
    );
}

/// A partition whose lock another process holds is skipped and counted busy.
#[tokio::test]
async fn gc_skips_a_partition_in_use() {
    let fixture = Fixture::new();
    let provider = fixture.provider();
    let first = fixture
        .open(&provider, WorkspaceKind::Disposable, "run_1")
        .await;
    let partition = fixture.state.join("roots").join(first.root_key());
    let orphan = partition.join("objects/ff/".to_owned() + &"f".repeat(62));
    fs::create_dir_all(orphan.parent().unwrap()).unwrap();
    fs::write(&orphan, "orphan").unwrap();
    let holder = fs::File::open(partition.join("lock")).unwrap();
    holder.lock_shared().unwrap();
    let report = provider.collect_garbage().unwrap();
    assert_eq!((report.partitions, report.busy), (0, 1), "{report:?}");
    assert!(orphan.exists());
    drop(holder);
    let report = provider.collect_garbage().unwrap();
    assert_eq!((report.partitions, report.objects), (1, 1), "{report:?}");
}

/// A collection that runs while a snapshot has stored its objects but not yet its marker finds
/// the partition busy and deletes nothing of it. Revert check: without the shared lock of the
/// scan, the collection deletes the fresh objects and the revision cannot be read.
#[tokio::test]
async fn gc_never_deletes_an_object_of_a_snapshot_in_progress() {
    let fixture = Fixture::new();
    let first = fixture
        .open(&fixture.provider(), WorkspaceKind::Disposable, "run_1")
        .await;
    drop(first);
    let hook = FailAfter::counting();
    let state = fixture.state.clone();
    let reports: Arc<Mutex<Vec<GcReport>>> = Arc::default();
    let armed = Arc::new(AtomicBool::new(false));
    let (seen, set) = (reports.clone(), armed.clone());
    hook.observe(move |_, point| {
        if point == "manifest" && set.load(Ordering::SeqCst) && seen.lock().unwrap().is_empty() {
            let other = DirWorkspaces::new(&state).unwrap();
            seen.lock().unwrap().push(other.collect_garbage().unwrap());
        }
    });
    let provider = fixture.failing(&hook);
    let workspace = provider
        .open_dir(OpenWorkspace {
            reopen: true,
            ..fixture.request(WorkspaceKind::Disposable, "run_1", "ws_1")
        })
        .await
        .unwrap();
    // Only the snapshot of the write below, which stores a new object.
    armed.store(true, Ordering::SeqCst);
    let fresh = workspace
        .write("fresh.txt", Some(b"never stored before\n".to_vec()))
        .await
        .unwrap();
    let report = reports.lock().unwrap()[0];
    assert!(hook.writes().contains(&"object"), "{:?}", hook.writes());
    assert_eq!(report.busy, 1, "{report:?}");
    assert_eq!(report.objects, 0, "{report:?}");
    fixture.provider().collect_garbage().unwrap();
    let reader = fixture.reopen("run_1", "ws_1").await.unwrap();
    assert_eq!(
        reader.read_at(&fresh, "fresh.txt", 100).await.unwrap(),
        Some((b"never stored before\n".to_vec(), 20))
    );
}

/// A crash before each deletion of a collection leaves orphans only, which the next collection
/// deletes; the result is that of an uninterrupted collection.
#[tokio::test]
async fn gc_interrupted_at_each_deletion_deletes_the_rest() {
    async fn prepare(fixture: &Fixture) -> Arc<DirWorkspace> {
        let provider = fixture.provider();
        let gone = fixture
            .open(&provider, WorkspaceKind::Disposable, "run_a")
            .await;
        for step in 0..2 {
            gone.write("a.txt", Some(format!("a {step}\n").into_bytes()))
                .await
                .unwrap();
        }
        let kept = fixture
            .open(&provider, WorkspaceKind::Disposable, "run_b")
            .await;
        kept.write("b.txt", Some(b"b\n".to_vec())).await.unwrap();
        provider.remove_run(&run("run_a")).unwrap();
        kept
    }
    let counting = FailAfter::counting();
    let fixture = Fixture::new();
    prepare(&fixture).await;
    fixture.failing(&counting).collect_garbage().unwrap();
    let writes = counting.writes();
    assert!(
        writes.contains(&"gc_manifest") && writes.contains(&"gc_object"),
        "{writes:?}"
    );
    let expected = fixture.store();
    for index in 0..writes.len() {
        let fixture = Fixture::new();
        let kept = prepare(&fixture).await;
        assert!(fixture
            .failing(&FailAfter::from(index))
            .collect_garbage()
            .is_err());
        let base = kept.base_revision();
        assert!(
            kept.diff(&base).await.unwrap().text.contains("+b"),
            "write {index}"
        );
        fixture.provider().collect_garbage().unwrap();
        assert_eq!(fixture.store(), expected, "write {index}");
        assert!(kept.diff(&base).await.unwrap().text.contains("+b"));
    }
}

/// Two runs over two roots, so that the store has two partitions, each with an orphan object
/// (so that the collection of each has something to delete).
async fn two_partitions(fixture: &Fixture) -> [(Arc<DirWorkspace>, PathBuf); 2] {
    let other = fixture._dir.path().join("repo2");
    fs::create_dir_all(&other).unwrap();
    fs::write(other.join("c.txt"), "sea\n").unwrap();
    let other = fs::canonicalize(&other).unwrap();
    let provider = fixture.provider();
    let first = fixture
        .open(&provider, WorkspaceKind::Disposable, "run_a")
        .await;
    let second = provider
        .open_dir(OpenWorkspace::new(
            run("run_b"),
            ws("ws_1"),
            DirWorkspaces::spec(
                WorkspaceKind::Disposable,
                &other,
                vec![EffectClass::FsRead, EffectClass::FsWrite],
            ),
        ))
        .await
        .unwrap();
    assert_ne!(first.root_key(), second.root_key());
    [first, second].map(|workspace| {
        let partition = fixture.state.join("roots").join(workspace.root_key());
        let orphan = partition.join("objects/ff/".to_owned() + &"f".repeat(62));
        fs::create_dir_all(orphan.parent().unwrap()).unwrap();
        fs::write(&orphan, "orphan").unwrap();
        (workspace, partition)
    })
}

/// Whether another process holds the lock of `partition` exclusively.
fn held(partition: &Path) -> bool {
    let file = match fs::File::open(partition.join("lock")) {
        // On Windows an exclusive lock refuses other handles (a sharing or lock violation).
        Err(error) if cfg!(windows) && matches!(error.raw_os_error(), Some(32 | 33)) => {
            return true;
        }
        file => file.unwrap(),
    };
    match file.try_lock_shared() {
        Ok(()) => false,
        Err(fs::TryLockError::WouldBlock) => true,
        Err(fs::TryLockError::Error(error)) => panic!("{error}"),
    }
}

/// Review finding S8P2-ROBUST-02: a collection locked every partition before it read every
/// marker of every run, and held them all while it swept, so a snapshot of any run waited for
/// the whole collection. Now the markers are read with no lock held, and a partition is locked
/// only while it is swept: while one partition is swept, the other one is free. Revert check:
/// with all partitions locked first, both are held at the first deletion.
#[tokio::test]
async fn gc_locks_one_partition_at_a_time() {
    let fixture = Fixture::new();
    let pair = two_partitions(&fixture).await;
    let partitions: Vec<PathBuf> = pair
        .iter()
        .map(|(_, partition)| partition.clone())
        .collect();
    let hook = FailAfter::counting();
    let seen: Arc<Mutex<Vec<usize>>> = Arc::default();
    let record = seen.clone();
    hook.observe(move |_, point| {
        if point.starts_with("gc_") {
            let count = partitions
                .iter()
                .filter(|partition| held(partition))
                .count();
            record.lock().unwrap().push(count);
        }
    });
    let report = fixture.failing(&hook).collect_garbage().unwrap();
    assert_eq!((report.partitions, report.objects), (2, 2), "{report:?}");
    let seen = seen.lock().unwrap().clone();
    assert!(!seen.is_empty());
    assert!(
        seen.iter().all(|count| *count == 1),
        "held at each deletion: {seen:?}"
    );
    // And no lock is left behind.
    assert!(pair.iter().all(|(_, partition)| !held(partition)));
}

/// A snapshot of one partition taken while another partition is swept (so after the markers
/// were read) stores objects and a marker the first reading did not see; the collection reads
/// the new marker when it locks that partition, and deletes nothing the snapshot stored.
/// Revert check: without the second reading under the lock, the fresh object and manifest are
/// deleted and the revision cannot be read.
#[tokio::test]
async fn gc_keeps_what_a_snapshot_stored_after_the_markers_were_read() {
    let fixture = Fixture::new();
    // Workspaces of a provider without the seam: the snapshot below is another process's.
    let workspaces: Vec<(Arc<DirWorkspace>, PathBuf)> = two_partitions(&fixture).await.into();
    let fresh: Arc<Mutex<Option<(usize, reins_protocol::ident::RevisionId)>>> = Arc::default();
    let hook = FailAfter::counting();
    let (slot, targets) = (fresh.clone(), workspaces.clone());
    hook.observe(move |_, point| {
        if !point.starts_with("gc_") || slot.lock().unwrap().is_some() {
            return;
        }
        // The partition not being swept now.
        let index = targets
            .iter()
            .position(|(_, partition)| !held(partition))
            .expect("one partition is free");
        let workspace = targets[index].0.clone();
        let revision = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(workspace.write("fresh.txt", Some(b"stored during gc\n".to_vec())))
                .unwrap()
        })
        .join()
        .unwrap();
        *slot.lock().unwrap() = Some((index, revision));
    });
    let provider = fixture.failing(&hook);
    let report = std::thread::spawn(move || provider.collect_garbage().unwrap())
        .join()
        .unwrap();
    assert_eq!((report.partitions, report.busy), (2, 0), "{report:?}");
    let (index, revision) = fresh.lock().unwrap().clone().expect("a snapshot ran");
    let reader = &workspaces[index].0;
    assert_eq!(
        reader.read_at(&revision, "fresh.txt", 100).await.unwrap(),
        Some((b"stored during gc\n".to_vec(), 17))
    );
    assert!(reader.diff(&revision).await.is_ok());
    // The orphans of both partitions went.
    assert_eq!(report.objects, 2, "{report:?}");
}

/// Review finding S8P2-ROBUST-02: a sweeper collected every minute even when nothing was
/// released. `collect_garbage_if_pending` collects only when this provider may have garbage:
/// once after it starts, after a release, and again after a collection that found a partition
/// busy. Revert check: collecting unconditionally deletes the orphan below at the second call.
#[tokio::test]
async fn gc_runs_only_when_something_may_be_garbage() {
    let fixture = Fixture::new();
    let provider = fixture.provider();
    let workspace = fixture
        .open(&provider, WorkspaceKind::Disposable, "run_a")
        .await;
    workspace
        .write("a.txt", Some(b"changed\n".to_vec()))
        .await
        .unwrap();
    // From the start: what a crash or another process left.
    assert!(provider.collect_garbage_if_pending().unwrap().is_some());
    // Nothing released since: nothing is read.
    let partition = fixture.state.join("roots").join(workspace.root_key());
    let orphan = partition.join("objects/ff/".to_owned() + &"f".repeat(62));
    fs::create_dir_all(orphan.parent().unwrap()).unwrap();
    fs::write(&orphan, "orphan").unwrap();
    assert_eq!(provider.collect_garbage_if_pending().unwrap(), None);
    assert!(orphan.exists());
    // A busy partition keeps the collection pending.
    let other = fixture
        .open(&provider, WorkspaceKind::Disposable, "run_b")
        .await;
    assert!(provider.remove_run(&run("run_b")).unwrap());
    drop(other);
    let holder = fs::File::open(partition.join("lock")).unwrap();
    holder.lock_shared().unwrap();
    let busy = provider.collect_garbage_if_pending().unwrap().unwrap();
    assert_eq!(busy.busy, 1, "{busy:?}");
    drop(holder);
    let report = provider.collect_garbage_if_pending().unwrap().unwrap();
    assert_eq!((report.partitions, report.busy), (1, 0), "{report:?}");
    assert!(report.objects >= 1, "{report:?}");
    assert!(!orphan.exists());
    assert_eq!(provider.collect_garbage_if_pending().unwrap(), None);
    // A repeated release has nothing to release, and leaves nothing pending.
    assert!(!provider.remove_run(&run("run_b")).unwrap());
    assert_eq!(provider.collect_garbage_if_pending().unwrap(), None);
    // The run's revisions are still readable.
    assert!(workspace.diff(&workspace.base_revision()).await.is_ok());
}
