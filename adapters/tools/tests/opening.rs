//! Who may put the content of a workspace in place, and what is left when that fails: claims of
//! a run's identifier, the lock of a workspace that is being opened, opens that fail, and the
//! directories of runs whose identifiers differ only in case.
//!
//! Another process is another provider over the same state directory: a lock is held by an open
//! file, so two providers exclude each other as two processes do.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reins_core::workspace::{OpenWorkspace, RevisionSource, Workspace, WorkspaceProvider};
use reins_protocol::common::{EffectClass, WorkspaceKind};
use reins_protocol::ident::{RevisionId, RunId, WorkspaceId};
use reins_protocol::{ErrorCode, ErrorObject};
use reins_tools::objects::FailAfter;
use reins_tools::workspace::PlatformRules;
use reins_tools::DirWorkspaces;
use tempfile::TempDir;
use tokio::time::timeout;

/// How long a test watches that nothing happens.
const PAUSE: Duration = Duration::from_millis(100);

/// How long a test waits for what must happen.
const PATIENCE: Duration = Duration::from_secs(60);

fn run(name: &str) -> RunId {
    RunId::new(name).unwrap()
}

fn ws(name: &str) -> WorkspaceId {
    WorkspaceId::new(name).unwrap()
}

struct Fixture {
    root: PathBuf,
    state: PathBuf,
    _dir: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("a.txt"), "one\n").unwrap();
        fs::write(root.join("src/lib.rs"), "fn main() {}\n").unwrap();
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

    fn request(&self, run_id: &str, id: &str) -> OpenWorkspace {
        OpenWorkspace::new(
            run(run_id),
            ws(id),
            DirWorkspaces::spec(
                WorkspaceKind::Disposable,
                &self.root,
                vec![EffectClass::FsRead, EffectClass::FsWrite],
            ),
        )
    }

    fn reopening(&self, run_id: &str, id: &str) -> OpenWorkspace {
        OpenWorkspace {
            reopen: true,
            ..self.request(run_id, id)
        }
    }

    fn request_from(&self, run_id: &str, source_run: &str, revision: &RevisionId) -> OpenWorkspace {
        OpenWorkspace {
            source: Some(RevisionSource::new(
                run(source_run),
                ws("ws_1"),
                revision.clone(),
            )),
            ..self.request(run_id, "ws_1")
        }
    }

    /// Hold the lock of workspace `id` of `run_id` as an open in another process does: until the
    /// returned file is dropped.
    fn hold_opening(&self, run_id: &str, id: &str) -> fs::File {
        let dir = self.state.join("runs").join(run_id).join("opening");
        fs::create_dir_all(&dir).unwrap();
        let file = fs::File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join(id))
            .unwrap();
        file.lock().unwrap();
        file
    }
}

/// The names in `dir`; none when there is no such directory.
fn names(dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

async fn text(workspace: &dyn Workspace, path: &str) -> Option<String> {
    let content = workspace.read(path).await.unwrap()?;
    Some(String::from_utf8(content).unwrap())
}

fn assert_worth_repeating(error: &ErrorObject) {
    assert_eq!(error.code, ErrorCode::Internal, "{error:?}");
    assert!(error.is_retryable(), "{error:?}");
}

// ----------------------------------------------------------------------------------------
// Claims
// ----------------------------------------------------------------------------------------

/// One claimant at a time has a run's identifier; the next has it once the first gave it up.
/// Releasing the run does not free it, and a claim leaves no file behind.
#[tokio::test]
async fn a_run_is_claimed_by_one_at_a_time() {
    let fixture = Fixture::new();
    let (one, two) = (fixture.provider(), fixture.provider());
    let run_1 = run("run_1");
    let held = one.claim(&run_1).await.unwrap();
    drop(two.claim(&run("run_2")).await.unwrap());
    let mut waiting = Box::pin(two.claim(&run_1));
    assert!(
        timeout(PAUSE, &mut waiting).await.is_err(),
        "two claimants have one run"
    );
    one.open(fixture.request("run_1", "ws_1")).await.unwrap();
    assert!(one.release_run(&run_1).await.unwrap());
    assert!(
        timeout(PAUSE, &mut waiting).await.is_err(),
        "releasing the run freed its claim"
    );
    drop(held);
    let next = timeout(PATIENCE, waiting).await.unwrap().unwrap();
    // One that stops waiting gets nothing later.
    assert!(timeout(PAUSE, one.claim(&run_1)).await.is_err());
    drop(next);
    let last = timeout(PATIENCE, two.claim(&run_1)).await.unwrap();
    drop(last.unwrap());
    assert_eq!(names(&fixture.state.join("claims")), [""; 0]);
}

/// Claims made and given up by many at once: never two at a time, although each claimant
/// removes the file the others are waiting for.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn claims_in_quick_succession_never_overlap() {
    let fixture = Fixture::new();
    let inside = Arc::new(Mutex::new(()));
    let claimants: Vec<_> = (0..4)
        .map(|_| {
            let (provider, inside) = (fixture.provider(), inside.clone());
            tokio::spawn(async move {
                for _ in 0..100 {
                    // On a slow machine the others may keep one waiting too long.
                    let claim = loop {
                        match provider.claim(&run("run_1")).await {
                            Ok(claim) => break claim,
                            Err(error) => assert_worth_repeating(&error),
                        }
                    };
                    let alone = inside.try_lock().is_ok_and(|alone| {
                        std::thread::yield_now();
                        drop(alone);
                        true
                    });
                    assert!(alone, "two claimants have one run");
                    drop(claim);
                    tokio::task::yield_now().await;
                }
            })
        })
        .collect();
    for claimant in claimants {
        claimant.await.unwrap();
    }
    assert_eq!(names(&fixture.state.join("claims")), [""; 0]);
}

/// A claim covers the runs of the fallback provider too: the workspaces of one run may be
/// either's. When only one of the two can be claimed, neither stays claimed.
#[tokio::test]
async fn a_claim_covers_the_fallback_provider() {
    let (fixture, other) = (Fixture::new(), Fixture::new());
    let fallback = other.provider();
    let provider = DirWorkspaces::builder(&fixture.state)
        .fallback(Arc::new(other.provider()))
        .build()
        .unwrap();
    let held = provider.claim(&run("run_1")).await.unwrap();
    assert!(
        timeout(PAUSE, fallback.claim(&run("run_1"))).await.is_err(),
        "the fallback's run is not claimed"
    );
    drop(held);
    let ours = fixture.provider().claim(&run("run_1")).await.unwrap();
    assert!(timeout(PAUSE, provider.claim(&run("run_1"))).await.is_err());
    drop(
        timeout(PATIENCE, fallback.claim(&run("run_1")))
            .await
            .unwrap()
            .unwrap(),
    );
    drop(ours);
}

/// The runs two engines share.
#[derive(Clone, Default)]
struct Store(Arc<Mutex<HashSet<RunId>>>);

impl Store {
    fn has(&self, run: &RunId) -> bool {
        self.0.lock().unwrap().contains(run)
    }
}

/// Start `run_1` as an engine does: claim it, look in the store, open its workspace, store it,
/// give the claim up. `opened` is called before the run is stored. `None` when the run exists.
async fn start(
    provider: &DirWorkspaces,
    store: &Store,
    request: OpenWorkspace,
    opened: impl std::future::Future<Output = ()>,
) -> Option<Arc<dyn Workspace>> {
    let run = request.run.clone();
    let _claim = provider.claim(&run).await.unwrap();
    if store.has(&run) {
        return None;
    }
    let workspace = provider.open(request).await.unwrap();
    opened.await;
    store.0.lock().unwrap().insert(run);
    Some(workspace)
}

/// Two processes over one store and one state directory are asked to start the same run, the
/// second while the first has opened the workspace but not stored the run yet. The second waits,
/// then finds the run and leaves its workspace alone.
#[tokio::test]
async fn a_run_started_through_two_processes_keeps_its_workspace() {
    let fixture = Fixture::new();
    let (one, two) = (fixture.provider(), fixture.provider());
    let store = Store::default();
    let mut second = Box::pin(start(
        &two,
        &store,
        fixture.request("run_1", "ws_1"),
        async {},
    ));
    let first = start(&one, &store, fixture.request("run_1", "ws_1"), async {
        assert!(
            timeout(PAUSE, &mut second).await.is_err(),
            "both started the run"
        );
    })
    .await
    .unwrap();
    first
        .write("mine.txt", Some(b"mine\n".to_vec()))
        .await
        .unwrap();
    let second = timeout(PATIENCE, second).await.unwrap();
    assert!(second.is_none(), "both started the run");
    assert_eq!(text(&*first, "mine.txt").await.unwrap(), "mine\n");
}

// ----------------------------------------------------------------------------------------
// Waiting for a lock
// ----------------------------------------------------------------------------------------

/// A claim, and the lock of a workspace that is being opened, held by a process that is slow or
/// stopped: every kind of open gives up after a few seconds with an error that says it is worth
/// repeating, and is repeated with success once the lock is free.
#[tokio::test]
async fn a_lock_that_stays_held_is_an_error_worth_repeating() {
    let fixture = Fixture::new();
    let provider = fixture.provider();
    let origin = provider
        .open(fixture.request("run_a", "ws_1"))
        .await
        .unwrap();
    let revision = origin.revision().await.unwrap();
    let claimed = fixture.provider().claim(&run("run_b")).await.unwrap();
    let held = [
        fixture.hold_opening("run_a", "ws_2"),
        fixture.hold_opening("run_c", "ws_1"),
        fixture.hold_opening("run_d", "ws_1"),
    ];
    let attempts = || async {
        tokio::join!(
            async { provider.claim(&run("run_b")).await.map(drop) },
            async { origin.fork(ws("ws_2")).await.map(drop) },
            async {
                let request = fixture.request("run_c", "ws_1");
                provider.open(request).await.map(drop)
            },
            async {
                let request = fixture.request_from("run_d", "run_a", &revision);
                provider.open(request).await.map(drop)
            },
        )
    };
    let refused = timeout(Duration::from_secs(20), attempts()).await;
    drop((claimed, held));
    let (claim, fork, plain, source) = refused.expect("an open waits for minutes");
    for refused in [claim, fork, plain, source] {
        assert_worth_repeating(&refused.unwrap_err());
    }
    let (claim, fork, plain, source) = timeout(PATIENCE, attempts()).await.unwrap();
    for repeated in [claim, fork, plain, source] {
        repeated.unwrap();
    }
}

/// Opens that wait for another one occupy no thread for blocking work, which that one needs to
/// finish.
#[test]
fn waiting_opens_leave_the_blocking_threads_to_the_one_they_wait_for() {
    let fixture = Fixture::new();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .max_blocking_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let opened = runtime.block_on(async {
        let origin = fixture.provider();
        let origin = origin.open(fixture.request("run_a", "ws_1")).await.unwrap();
        let revision = origin.revision().await.unwrap();
        let opens: Vec<_> = (0..8)
            .map(|_| {
                let provider = fixture.provider();
                let request = fixture.request_from("run_b", "run_a", &revision);
                tokio::spawn(async move { provider.open(request).await.map(drop) })
            })
            .collect();
        timeout(Duration::from_secs(20), async {
            for open in opens {
                open.await.unwrap().unwrap();
            }
        })
        .await
    });
    runtime.shutdown_background();
    assert!(opened.is_ok(), "the opens wait for each other");
}

// ----------------------------------------------------------------------------------------
// Opens that fail
// ----------------------------------------------------------------------------------------

/// An open that fails at any of its writes (a full disk) leaves nothing behind that no run would
/// ever release: a run's first workspace takes the run's directory with it, a fork and a
/// workspace opened from a revision only their own. The same open succeeds afterwards.
#[tokio::test]
async fn an_open_that_fails_leaves_nothing_behind() {
    let counting = FailAfter::counting();
    let fixture = Fixture::new();
    let provider = fixture.failing(&counting);
    provider
        .open(fixture.request("run_a", "ws_1"))
        .await
        .unwrap();
    let writes = counting.writes();
    assert_eq!(writes.last(), Some(&"meta"), "{writes:?}");
    for (index, point) in writes.iter().enumerate() {
        let fixture = Fixture::new();
        let provider = fixture.failing(&FailAfter::once(index));
        let request = || fixture.request("run_a", "ws_1");
        assert!(provider.open(request()).await.is_err(), "{point}");
        let left = names(&fixture.state.join("runs"));
        assert_eq!(left, [""; 0], "after a failure at write {index} ({point})");
        provider.collect_garbage().unwrap();
        for partition in names(&fixture.state.join("roots")) {
            let objects = fixture.state.join("roots").join(partition).join("objects");
            for shard in names(&objects) {
                assert_eq!(names(&objects.join(shard)), [""; 0], "{point}");
            }
        }
        provider.open(request()).await.unwrap();
    }

    let hook = FailAfter::counting();
    let fixture = Fixture::new();
    let provider = fixture.failing(&hook);
    let origin = provider
        .open(fixture.request("run_a", "ws_1"))
        .await
        .unwrap();
    let revision = origin.revision().await.unwrap();
    let before = hook.writes().len();
    origin.fork(ws("ws_2")).await.unwrap();
    let forked = hook.writes().len();
    let from_source = fixture.request_from("run_b", "run_a", &revision);
    provider.open(from_source.clone()).await.unwrap();
    let writes = hook.writes();
    for (index, point) in writes.iter().enumerate().skip(before) {
        let fixture = Fixture::new();
        let provider = fixture.failing(&FailAfter::once(index));
        let origin = provider
            .open(fixture.request("run_a", "ws_1"))
            .await
            .unwrap();
        let fork = origin.fork(ws("ws_2")).await;
        assert_eq!(fork.is_err(), index < forked, "{point}");
        if index < forked {
            let left = names(&fixture.state.join("runs/run_a/workspaces"));
            assert_eq!(left, ["ws_1"], "after a failure at write {index} ({point})");
            assert_eq!(text(&*origin, "a.txt").await.unwrap(), "one\n");
            origin.fork(ws("ws_2")).await.unwrap();
        } else {
            let source = || fixture.request_from("run_b", "run_a", &revision);
            assert!(provider.open(source()).await.is_err(), "{point}");
            let left = names(&fixture.state.join("runs/run_b/workspaces"));
            assert_eq!(left, [""; 0], "after a failure at write {index} ({point})");
            provider.open(source()).await.unwrap();
        }
    }
}

// ----------------------------------------------------------------------------------------
// Names
// ----------------------------------------------------------------------------------------

/// Two runs whose identifiers differ only in case, and two workspaces of a run, have
/// directories of their own also where the file system does not tell the case of letters apart
/// (NTFS and APFS by default).
#[tokio::test]
async fn identifiers_that_differ_in_case_have_directories_of_their_own() {
    let fixture = Fixture::new();
    let provider = fixture.provider();
    let folded = |dir: PathBuf| dir.to_str().unwrap().to_lowercase();
    assert_ne!(
        folded(provider.run_dir(&run("Fix-1"))),
        folded(provider.run_dir(&run("fix-1")))
    );
    let mut opened = Vec::new();
    for name in ["Fix-1", "fix-1"] {
        let first = provider.open(fixture.request(name, "ws_1")).await.unwrap();
        for id in ["A", "a"] {
            opened.push((format!("{name}/{id}"), first.fork(ws(id)).await.unwrap()));
        }
        opened.push((format!("{name}/ws_1"), first));
    }
    let mut paths = HashSet::new();
    for (name, workspace) in &opened {
        let content = format!("{name}\n").into_bytes();
        workspace.write("mine.txt", Some(content)).await.unwrap();
        assert!(paths.insert(folded(PathBuf::from(workspace.root().unwrap()))));
    }
    for (name, workspace) in &opened {
        let mine = text(&**workspace, "mine.txt").await.unwrap();
        assert_eq!(mine, format!("{name}\n"));
    }
}

/// A directory that holds a workspace of another run is never cleared, reused or reopened, even
/// when it is found under the name of the run that asks.
#[tokio::test]
async fn a_directory_of_another_run_is_refused() {
    let fixture = Fixture::new();
    let provider = fixture.provider();
    let theirs = provider
        .open(fixture.request("run_b", "ws_1"))
        .await
        .unwrap();
    let revision = theirs
        .write("mine.txt", Some(b"mine\n".to_vec()))
        .await
        .unwrap();
    drop(theirs);
    fs::rename(
        fixture.state.join("runs/run_b"),
        fixture.state.join("runs/run_a"),
    )
    .unwrap();
    let provider = fixture.provider();
    for request in [
        fixture.request("run_a", "ws_1"),
        fixture.reopening("run_a", "ws_1"),
        fixture.request_from("run_a", "run_a", &revision),
    ] {
        let refused = provider.open(request).await.map(drop).unwrap_err();
        assert_eq!(refused.code, ErrorCode::Internal, "{refused:?}");
        assert!(!refused.is_retryable(), "{refused:?}");
        assert!(refused.message.contains("run_b"), "{refused:?}");
    }
    assert!(provider.discard(&run("run_a"), &ws("ws_1")).await.is_err());
    let kept = fixture
        .state
        .join("runs/run_a/workspaces/ws_1/tree/mine.txt");
    assert_eq!(fs::read_to_string(kept).unwrap(), "mine\n");
}

// ----------------------------------------------------------------------------------------
// File modes
// ----------------------------------------------------------------------------------------

/// Where file modes come from the manifests, a workspace that this process keeps open computes
/// the revisions of the process that changes it: an open that finds it takes over the modes
/// stored since. What this process saw itself is not undone by an open.
#[tokio::test]
async fn an_open_takes_over_the_modes_another_process_stored() {
    let fixture = Fixture::new();
    let provider = || {
        DirWorkspaces::builder(&fixture.state)
            .platform(PlatformRules {
                manifest_modes: true,
                ..PlatformRules::native()
            })
            .build()
            .unwrap()
    };
    let (owner, looker) = (provider(), provider());
    let reopening = || fixture.reopening("run_1", "ws_1");
    let owned = owner.open(fixture.request("run_1", "ws_1")).await.unwrap();
    let watched = looker.open(reopening()).await.unwrap();
    let base = owned.revision().await.unwrap();
    assert_eq!(watched.revision().await.unwrap(), base);
    let new = "diff --git a/run.sh b/run.sh\nnew file mode 100755\n--- /dev/null\n+++ b/run.sh\n\
               @@ -0,0 +1 @@\n+echo\n";
    let changed = owned.apply_diff(new, &BTreeMap::new()).await.unwrap();
    let seen = looker.open(reopening()).await.unwrap();
    assert_eq!(seen.revision().await.unwrap(), changed);
    // The next change made there keeps the mode for every other process.
    let other = "diff --git a/b.sh b/b.sh\nnew file mode 100755\n--- /dev/null\n+++ b/b.sh\n\
                 @@ -0,0 +1 @@\n+echo\n";
    let changed = seen.apply_diff(other, &BTreeMap::new()).await.unwrap();
    let fresh = provider().open(reopening()).await.unwrap();
    assert_eq!(fresh.revision().await.unwrap(), changed);
    // A command replaces an executable file by a plain one of the same name: opened again here,
    // the workspace keeps the revision it had.
    let path = PathBuf::from(seen.root().unwrap()).join("b.sh");
    fs::remove_file(&path).unwrap();
    seen.revision().await.unwrap();
    fs::write(&path, "echo\n").unwrap();
    let replaced = seen.revision().await.unwrap();
    let again = looker.open(reopening()).await.unwrap();
    assert_eq!(again.revision().await.unwrap(), replaced);
}
