//! Who may put the content of a workspace in place, and what is left when that fails: claims of
//! a run's identifier, the lock of a workspace that is being opened, opens that fail or are given
//! up, forks of a process that lost the run, and the directories of runs whose identifiers differ
//! only in case.
//!
//! Another process is another provider over the same state directory: a lock is held by an open
//! file, so two providers exclude each other as two processes do.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use reins_core::controller::{DecideCall, Decision, FnController};
use reins_core::engine::Engine;
use reins_core::store::MemoryStore;
use reins_core::time::{Clock, ManualClock};
use reins_core::tool::{FnTool, ToolCall, ToolOutput};
use reins_core::workspace::{
    ConfirmFork, OpenWorkspace, RevisionSource, Workspace, WorkspaceProvider,
};
use reins_protocol::capability::CapabilitySet;
use reins_protocol::common::{EffectClass, WorkspaceKind};
use reins_protocol::ident::{RevisionId, RunId, WorkspaceId};
use reins_protocol::{ErrorCode, ErrorObject};
use reins_tools::objects::FailAfter;
use reins_tools::workspace::PlatformRules;
use reins_tools::DirWorkspaces;
use serde_json::json;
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

/// Where a thread of a provider waits until the test lets it go on, or the test ends.
#[derive(Clone, Default)]
struct Stop {
    state: Arc<(Mutex<Stopped>, Condvar)>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Stopped {
    /// No thread is to wait, or none any more.
    #[default]
    No,
    /// The next one that comes by is to wait.
    Next,
    /// One waits.
    Now,
}

impl Stop {
    /// Stop the next thread that comes by.
    fn arm(&self) {
        *self.state.0.lock().unwrap() = Stopped::Next;
    }

    fn pass(&self) {
        let (state, changed) = &*self.state;
        let mut state = state.lock().unwrap();
        if *state == Stopped::Next {
            *state = Stopped::Now;
            while *state == Stopped::Now {
                state = changed.wait(state).unwrap();
            }
        }
    }

    async fn reached(&self) {
        let waits = || *self.state.0.lock().unwrap() == Stopped::Now;
        until("a thread comes by", waits).await;
    }

    fn release(&self) -> impl Drop {
        struct Released(Stop);
        impl Drop for Released {
            fn drop(&mut self) {
                self.0.go_on();
            }
        }
        Released(self.clone())
    }

    fn go_on(&self) {
        *self.state.0.lock().unwrap() = Stopped::No;
        self.state.1.notify_all();
    }

    /// Writes that wait here when they are those of a snapshot (`object`).
    fn hook(&self) -> FailAfter {
        self.hook_at("object")
    }

    fn hook_at(&self, wanted: &'static str) -> FailAfter {
        let (hook, stop) = (FailAfter::counting(), self.clone());
        hook.observe(move |_, point| {
            if point == wanted {
                stop.pass();
            }
        });
        hook
    }
}

/// Wait until `condition` holds.
async fn until(what: &str, mut condition: impl FnMut() -> bool) {
    let waiting = async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let waited = timeout(PATIENCE, waiting).await;
    waited.unwrap_or_else(|_| panic!("it did not happen: {what}"));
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

/// A first open that nobody waits for any more keeps no content: perhaps nobody ever opens the
/// workspace again, and a use marker would keep the whole snapshot from every collection. Only the
/// run's directory with the lock file stays, for whoever does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_first_open_that_is_given_up_keeps_no_content() {
    let fixture = Fixture::new();
    let stop = Stop::default();
    let _released = stop.release();
    let provider = fixture.failing(&stop.hook());
    provider.collect_garbage().unwrap();
    assert!(provider.collect_garbage_if_pending().unwrap().is_none());
    stop.arm();
    let opening = tokio::spawn({
        let (provider, request) = (provider.clone(), fixture.request("run_1", "ws_1"));
        async move { provider.open(request).await.map(drop) }
    });
    stop.reached().await;
    opening.abort();
    assert!(opening.await.unwrap_err().is_cancelled());
    stop.go_on();
    let run_dir = fixture.state.join("runs/run_1");
    until("what was placed is removed", || {
        names(&run_dir) == ["opening"]
    })
    .await;
    until("a collection is due", || {
        // Until the lock is given back, right after the content went.
        let report = provider.collect_garbage_if_pending().unwrap();
        report.is_some_and(|report| report.manifests == 1 && report.objects > 0)
    })
    .await;
    let workspace = provider.open(fixture.request("run_1", "ws_1"));
    assert_eq!(
        text(&*workspace.await.unwrap(), "a.txt").await.unwrap(),
        "one\n"
    );
}

/// A run is not released while an open of it that nobody waits for is still at work: what that
/// writes afterwards would come back, and its use marker would keep the content for good.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_is_released_once_an_open_that_was_given_up_has_ended() {
    let fixture = Fixture::new();
    let stop = Stop::default();
    let _released = stop.release();
    let provider = fixture.failing(&stop.hook());
    stop.arm();
    let opening = tokio::spawn({
        let (provider, request) = (provider.clone(), fixture.request("run_1", "ws_1"));
        async move { provider.open(request).await.map(drop) }
    });
    stop.reached().await;
    opening.abort();
    assert!(opening.await.unwrap_err().is_cancelled());
    let run_1 = run("run_1");
    assert_worth_repeating(&provider.release_run(&run_1).await.unwrap_err());
    let other = fixture.provider();
    assert_worth_repeating(&other.release_run(&run_1).await.unwrap_err());
    let runs = fixture.state.join("runs");
    assert_eq!(names(&runs), ["run_1"]);
    stop.go_on();
    let releasing = async {
        while other.release_run(&run_1).await.is_err() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    timeout(PATIENCE, releasing).await.expect("it is released");
    let none: [&str; 0] = [];
    assert_eq!(names(&runs), none);
    let report = other.collect_garbage().unwrap();
    assert!(report.objects > 0, "nothing keeps its content: {report:?}");
    // Nothing of it comes back: the lock was let go last.
    drop(provider);
    assert_eq!(names(&runs), none);
}

/// What a run was asked for, and nobody waits for, may end after the release of the run. It brings
/// nothing back, whether it holds the lock of an open (from a revision, from its first write on)
/// or not (a snapshot, also that of a fork): a use marker would keep the content for good.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn work_that_nobody_waits_for_brings_no_released_run_back() {
    let none: [&str; 0] = [];
    for (work, point) in [
        ("snapshot", "object"),
        ("fork", "object"),
        ("source", "root"),
        ("source", "marker"),
    ] {
        let fixture = Fixture::new();
        let stop = Stop::default();
        let _released = stop.release();
        let hook = stop.hook_at(point);
        let provider = fixture.failing(&hook);
        let mut local = fixture.request("run_1", "ws_1");
        local.spec.kind = WorkspaceKind::Local;
        let working = if work == "source" {
            let origin = fixture.provider();
            let origin = origin.open(fixture.request("run_0", "ws_1")).await.unwrap();
            let revision = origin.revision().await.unwrap();
            let request = fixture.request_from("run_1", "run_0", &revision);
            let provider = provider.clone();
            stop.arm();
            tokio::spawn(async move { provider.open(request).await.map(drop) })
        } else {
            let workspace = provider.open(local).await.unwrap();
            fs::write(fixture.root.join("new.txt"), "new\n").unwrap();
            stop.arm();
            tokio::spawn(async move {
                match work {
                    "fork" => workspace.fork(ws("ws_2")).await.map(drop),
                    _ => workspace.revision().await.map(drop),
                }
            })
        };
        stop.reached().await;
        working.abort();
        assert!(working.await.unwrap_err().is_cancelled());
        if work == "source" {
            assert_worth_repeating(&provider.release_run(&run("run_1")).await.unwrap_err());
            stop.go_on();
        }
        let releasing = async {
            while provider.release_run(&run("run_1")).await.is_err() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        timeout(PATIENCE, releasing).await.expect("it is released");
        stop.go_on();
        // The hook, and with it the provider's state, goes with the last that is at work.
        drop(provider);
        let held = Arc::downgrade(&stop.state);
        drop((hook, _released, stop));
        until("the work ended", || held.strong_count() == 0).await;
        let mut left = names(&fixture.state.join("runs"));
        left.retain(|run| run != "run_0");
        assert_eq!(left, none, "{work} at {point}");
    }
}

/// A sandboxed worker may write in the directory of its run. What it leaves where the lock files
/// are does not keep the run from being released, and the release touches nothing elsewhere.
#[tokio::test]
async fn a_run_is_released_whatever_is_beside_its_lock_files() {
    let none: [&str; 0] = [];
    type Leave = fn(&Path, &Path);
    let mut cases: Vec<(&str, Leave)> = vec![
        ("a directory", |opening, _| {
            fs::create_dir_all(opening.join("x/y")).unwrap();
        }),
        ("a file in place of the directory", |opening, _| {
            fs::remove_dir_all(opening).unwrap();
            fs::write(opening, "x").unwrap();
        }),
    ];
    #[cfg(unix)]
    cases.extend([
        (
            "a link",
            (|opening, outside| {
                std::os::unix::fs::symlink(outside.join("made"), opening.join("x")).unwrap();
            }) as Leave,
        ),
        ("a link in place of the directory", |opening, outside| {
            fs::remove_dir_all(opening).unwrap();
            std::os::unix::fs::symlink(outside, opening).unwrap();
        }),
    ]);
    for (what, leave) in cases {
        let fixture = Fixture::new();
        let provider = fixture.provider();
        let request = fixture.request("run_1", "ws_1");
        provider.open(request).await.unwrap();
        // A lock somebody holds, which is not one of the run's.
        let outside = fixture.state.join("elsewhere");
        fs::create_dir_all(&outside).unwrap();
        let held = fs::File::create(outside.join("held")).unwrap();
        held.lock().unwrap();
        leave(&fixture.state.join("runs/run_1/opening"), &outside);
        let released = provider.release_run(&run("run_1")).await;
        assert!(released.unwrap(), "{what}");
        assert_eq!(names(&fixture.state.join("runs")), none, "{what}");
        assert_eq!(names(&outside), ["held"], "{what}");
    }
}

/// The directory of a run is removed by hand while an open that nobody waits for is still at
/// work, and the run is started again: the end of the open leaves the new workspace alone. (On
/// Windows a directory with an open file does not move.)
#[cfg(not(windows))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_open_that_is_given_up_leaves_what_follows_its_run_alone() {
    let fixture = Fixture::new();
    let stop = Stop::default();
    let _released = stop.release();
    let hook = stop.hook();
    let provider = fixture.failing(&hook);
    stop.arm();
    let opening = tokio::spawn({
        let (provider, request) = (provider.clone(), fixture.request("run_1", "ws_1"));
        async move { provider.open(request).await.map(drop) }
    });
    stop.reached().await;
    opening.abort();
    assert!(opening.await.unwrap_err().is_cancelled());
    let run_dir = fixture.state.join("runs").join("run_1");
    fs::rename(run_dir, fixture.state.join("away")).unwrap();
    let next = fixture.provider();
    let workspace = next.open(fixture.request("run_1", "ws_1")).await.unwrap();
    let mine = Some(b"mine\n".to_vec());
    workspace.write("mine.txt", mine).await.unwrap();
    // The hook, and with it the provider's state, goes with the last holder of the open.
    drop(provider);
    let held = Arc::downgrade(&stop.state);
    drop((hook, _released));
    stop.go_on();
    drop(stop);
    until("the first open ended", || held.strong_count() == 0).await;
    assert_eq!(text(&*workspace, "mine.txt").await.unwrap(), "mine\n");
}

// ----------------------------------------------------------------------------------------
// Forks of a process that lost the run
// ----------------------------------------------------------------------------------------

/// A fork takes a snapshot first, which may take long. Whether it may still be made is asked again
/// after that, right before what is there is replaced.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fork_asks_again_before_it_replaces_what_it_finds() {
    let fixture = Fixture::new();
    let stop = Stop::default();
    let _released = stop.release();
    let (old, new) = (fixture.failing(&stop.hook()), fixture.provider());
    let source = old.open(fixture.request("run_1", "ws_1")).await.unwrap();
    let tree = PathBuf::from(source.root().unwrap());
    fs::write(tree.join("late.txt"), "late\n").unwrap();
    let lost = Arc::new(AtomicBool::new(false));
    let confirm: ConfirmFork = {
        let lost = lost.clone();
        Arc::new(move || {
            let lost = lost.load(Ordering::SeqCst);
            Box::pin(async move {
                match lost {
                    true => Err(ErrorObject::new(ErrorCode::Conflict, "another one has it")),
                    false => Ok(()),
                }
            })
        })
    };
    stop.arm();
    let late = tokio::spawn({
        let source = source.clone();
        async move { source.fork_confirmed(ws("ws_2"), &confirm).await.map(drop) }
    });
    stop.reached().await;

    let reopened = new.open(fixture.reopening("run_1", "ws_1")).await.unwrap();
    let fork = reopened.fork(ws("ws_2")).await.unwrap();
    let work = Some(b"work\n".to_vec());
    fork.write("work.txt", work).await.unwrap();
    lost.store(true, Ordering::SeqCst);
    stop.go_on();
    let refused = late.await.unwrap().unwrap_err();
    assert_eq!(refused.code, ErrorCode::Conflict, "{refused:?}");
    assert_eq!(text(&*fork, "work.txt").await.unwrap(), "work\n");
}

/// The same with two engines: the first one is stopped in the snapshot of a fork, for longer than
/// its lease lasts, and the second one makes the call again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_engine_that_is_stopped_in_a_fork_leaves_that_of_the_next_one_alone() {
    let fixture = Fixture::new();
    let store = Arc::new(MemoryStore::new());
    let stop = Stop::default();
    let _released = stop.release();
    // Writes something, forks, and says in the fork who made it.
    let engine = |provider: DirWorkspaces, clock: Arc<ManualClock>, who: &'static str| {
        let stop = stop.clone();
        let declaration = serde_json::from_value(json!({
            "name": "fork", "description": "Forks.", "idempotent": true,
            "input_schema": {"type": "object"}, "effects": ["fs.read", "fs.write"]
        }));
        let tool = FnTool::new(declaration.unwrap(), move |call: ToolCall, _, _| {
            let stop = stop.clone();
            async move {
                let source = call.workspace.unwrap();
                let note = Path::new(&source.root().unwrap()).join("note.txt");
                fs::write(note, who).unwrap();
                if who == "first" {
                    stop.arm();
                }
                let fork = call.forks.unwrap().fork(source.id()).await?;
                fork.write("who.txt", Some(who.into())).await?;
                Ok(ToolOutput::new(json!(who)))
            }
        });
        let controller = FnController::new(|call: DecideCall| {
            let called = call.state.contains_key("called");
            let action = match called {
                false => json!({"type": "tool", "name": "fork", "args": {}}),
                true => json!({"type": "finish", "output": "done"}),
            };
            let state = json!({"called": true}).as_object().unwrap().clone();
            Ok(Decision::new(
                state,
                serde_json::from_value(action).unwrap(),
            ))
        });
        // It looks at the store so rarely that only the fork itself can find out.
        let engine = Engine::builder()
            .store(store.clone())
            .workspaces(Arc::new(provider))
            .controller(
                "c",
                Arc::new(controller.with_capabilities(CapabilitySet::all())),
            )
            .tool(Arc::new(tool))
            .watch_ms(3_600_000)
            .clock(clock);
        engine.build().unwrap()
    };
    let clock = Arc::new(ManualClock::at_example_time());
    let later = Arc::new(ManualClock::new(clock.now_ms() + 3_600_000));
    let first = engine(fixture.failing(&stop.hook()), clock, "first");
    let params = json!({
        "run": "run_1",
        "task": {"input": {}, "workspace": {"kind": "disposable", "root": fixture.root,
                                           "grants": ["fs.read", "fs.write"]}},
        "config": {"version": 1, "controller": {"kind": "builtin", "name": "c"}, "tools": ["fork"],
                   "policy": {"default": "allow"}, "grants": ["fs.read", "fs.write"]}
    });
    let started = first.start(serde_json::from_value(params).unwrap()).await;
    let run = started.unwrap().run;
    stop.reached().await;

    let second = engine(fixture.provider(), later, "second");
    second.resume(&run).await.unwrap();
    let result = second.result(&run, Some(30_000)).await.unwrap();
    assert_eq!(result.output, Some(json!("done")), "{result:?}");
    let who = fixture
        .state
        .join("runs/run_1/workspaces/ws_2/tree/who.txt");
    assert_eq!(fs::read_to_string(&who).unwrap(), "second");
    stop.go_on();
    // The first engine ends when nothing of the call is at work any more.
    first.shutdown().await;
    tokio::time::sleep(PAUSE).await;
    assert_eq!(fs::read_to_string(&who).unwrap(), "second");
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
