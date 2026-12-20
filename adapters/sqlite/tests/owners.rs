//! Owner locks (revision 1.4, section 10.3): the lease of an owner whose process has ended is
//! taken over at once, and the lease of a live owner, or of one whose state cannot be proven, is
//! honoured until it expires.
//!
//! The tests that need a second process start a copy of this test binary running only the test
//! `child` (as `multiprocess.rs` does), with `REINS_OWNERS_TEST_ROLE` telling it what to do.
//! Without that variable `child` does nothing. Lease times are explicit numbers, never the clock,
//! so every outcome is decided by the lock alone.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use reins_core::store::{Commit, LeaseChange, Store, StoreError};
use reins_protocol::ident::RunId;
use reins_sqlite::SqliteStore;
use serde_json::json;
use tempfile::TempDir;

const ROLE: &str = "REINS_OWNERS_TEST_ROLE";
const FILE: &str = "REINS_OWNERS_TEST_FILE";
const OWNER: &str = "REINS_OWNERS_TEST_OWNER";
const MARKER: &str = "@reins-owners ";
const PATIENCE: Duration = Duration::from_secs(120);

/// Every lease below runs until this time: far beyond every `now` the tests pass.
const UNTIL: u64 = 1_000_000;

fn run_id(text: &str) -> RunId {
    RunId::new(text).unwrap()
}

fn commit(run: &RunId, owner: &str, expected: u64, now_ms: u64, lease: LeaseChange) -> Commit {
    Commit {
        run: run.clone(),
        owner: owner.into(),
        expected_version: expected,
        now_ms,
        record: json!({"status": "running", "by": owner}),
        events: Vec::new(),
        effects: Vec::new(),
        artifacts: Vec::new(),
        lease,
        force: false,
    }
}

/// A run without a lease.
async fn unleased(store: &SqliteStore, name: &str) -> RunId {
    let run = run_id(name);
    store
        .create(commit(&run, "engine_host", 0, 0, LeaseChange::Keep))
        .await
        .unwrap();
    run
}

fn owner_of(stored: &Option<reins_core::store::StoredRun>) -> Option<String> {
    stored
        .as_ref()
        .and_then(|stored| stored.lease.as_ref())
        .map(|lease| lease.owner.clone())
}

// ------------------------------------------------------------------------------ child processes

/// The child side. Does nothing unless a test below started this process.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child() {
    let Ok(role) = std::env::var(ROLE) else {
        return;
    };
    let path = PathBuf::from(std::env::var(FILE).unwrap());
    let owner = std::env::var(OWNER).unwrap();
    let store = SqliteStore::open(&path).await.unwrap();
    match role.as_str() {
        // Take the lease of run_1 and hold it until the input closes (or the process is killed).
        "holder" => {
            let taken = store.acquire(&run_id("run_1"), &owner, 1_000, UNTIL).await;
            println!("{MARKER}{}", json!({"acquired": taken.is_ok()}));
            let _ = tokio::task::spawn_blocking(|| {
                let mut line = String::new();
                while std::io::stdin().lock().read_line(&mut line).unwrap_or(0) > 0 {
                    line.clear();
                }
            })
            .await;
        }
        // Take the lease and exit at once without releasing it, as a process that returns from
        // `main` with its engine still holding runs does.
        "leaver" => {
            let taken = store.acquire(&run_id("run_1"), &owner, 1_000, UNTIL).await;
            println!("{MARKER}{}", json!({"acquired": taken.is_ok()}));
        }
        other => panic!("unknown role {other}"),
    }
}

struct Process {
    child: Child,
    lines: mpsc::Receiver<String>,
}

impl Process {
    fn spawn(role: &str, file: &Path, owner: &str) -> Self {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["child", "--exact", "--nocapture", "--test-threads=1", "-q"])
            .env(ROLE, role)
            .env(FILE, file)
            .env(OWNER, owner)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (sender, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if let Some(message) = line.strip_prefix(MARKER) {
                    if sender.send(message.to_owned()).is_err() {
                        break;
                    }
                }
            }
        });
        Self { child, lines }
    }

    /// Wait until the child holds the lease.
    fn acquired(&self) {
        let line = self
            .lines
            .recv_timeout(PATIENCE)
            .expect("the child process answers");
        assert_eq!(line, json!({"acquired": true}).to_string());
    }

    #[cfg(unix)]
    fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Kill the child (SIGKILL on Unix, TerminateProcess on Windows) and reap it.
    fn kill(mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }

    fn wait(mut self) {
        let status = self.child.wait().unwrap();
        assert!(status.success(), "the child process failed: {status}");
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lease_of_an_ended_process_is_taken_over_at_once() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("killed.db");
    let store = SqliteStore::open(&path).await.unwrap();
    let run = unleased(&store, "run_1").await;
    let holder = Process::spawn("holder", &path, "engine_child");
    holder.acquired();
    // Alive: its lease keeps everyone else out.
    assert!(matches!(
        store.acquire(&run, "engine_parent", 2_000, UNTIL).await,
        Err(StoreError::Owned)
    ));
    holder.kill();
    // Killed: the lease, valid for a long time yet, is taken over at once.
    assert_eq!(
        store.acquire(&run, "engine_parent", 2_000, UNTIL).await,
        Ok(1)
    );
    assert_eq!(
        owner_of(&store.load(&run).await.unwrap()).as_deref(),
        Some("engine_parent")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lease_of_a_process_that_exited_without_releasing_it_is_taken_over_at_once() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("left.db");
    let store = SqliteStore::open(&path).await.unwrap();
    let run = unleased(&store, "run_1").await;
    let leaver = Process::spawn("leaver", &path, "engine_child");
    leaver.acquired();
    leaver.wait();
    // Its lock file stays (it still holds a lease of an active run), unlocked.
    let file = store.owners_directory().unwrap().join("engine_child.lock");
    assert!(file.exists());
    // A forced commit is not needed: an ordinary commit on the lease takes it over.
    store
        .commit(commit(
            &run,
            "engine_parent",
            1,
            2_000,
            LeaseChange::Hold { until_ms: UNTIL },
        ))
        .await
        .unwrap();
    assert_eq!(
        owner_of(&store.load(&run).await.unwrap()).as_deref(),
        Some("engine_parent")
    );
    // Once nobody's lease names the ended owner, the next open removes its file.
    drop(store);
    let _store = SqliteStore::open(&path).await.unwrap();
    assert!(!file.exists());
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lease_of_a_live_process_is_honoured() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("live.db");
    let store = SqliteStore::open(&path).await.unwrap();
    let run = unleased(&store, "run_1").await;
    let holder = Process::spawn("holder", &path, "engine_child");
    holder.acquired();
    let signal = |name: &str| {
        let status = Command::new("kill")
            .args([name, &holder.pid().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
    };
    for state in ["running", "stopped"] {
        if state == "stopped" {
            signal("-STOP");
        }
        assert!(
            matches!(
                store.acquire(&run, "engine_parent", 2_000, UNTIL).await,
                Err(StoreError::Owned)
            ),
            "a {state} owner keeps its lease"
        );
        assert!(
            matches!(
                store
                    .commit(commit(&run, "engine_parent", 1, 2_000, LeaseChange::Keep))
                    .await,
                Err(StoreError::Owned)
            ),
            "a {state} owner keeps out commits"
        );
    }
    signal("-CONT");
    // Once its lease expires, it is no longer honoured, alive or not.
    assert_eq!(
        store.acquire(&run, "engine_parent", UNTIL, UNTIL + 1).await,
        Ok(1)
    );
    holder.kill();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reused_owner_name_is_not_mistaken_for_an_ended_one() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("reused.db");
    let store = SqliteStore::open(&path).await.unwrap();
    let run = unleased(&store, "run_1").await;
    let other = unleased(&store, "run_2").await;
    let holder = Process::spawn("holder", &path, "engine_same");
    holder.acquired();
    // A live process holds the owner: another store may not write leases under its name, even
    // of another run.
    for attempt in [
        store.acquire(&other, "engine_same", 2_000, UNTIL).await,
        store
            .commit(commit(
                &other,
                "engine_same",
                1,
                2_000,
                LeaseChange::Hold { until_ms: UNTIL },
            ))
            .await,
    ] {
        assert!(
            matches!(&attempt, Err(StoreError::Rejected(message)) if message.contains("in use")),
            "{attempt:?}"
        );
    }
    assert_eq!(owner_of(&store.load(&other).await.unwrap()), None);
    assert_eq!(
        owner_of(&store.load(&run).await.unwrap()).as_deref(),
        Some("engine_same")
    );
    holder.kill();
    // Once that process has ended, the name is free again.
    assert_eq!(
        store.acquire(&other, "engine_same", 2_000, UNTIL).await,
        Ok(1)
    );
}

// ------------------------------------------------------------------------------- one process

#[tokio::test]
async fn two_stores_in_one_process_never_take_each_others_leases() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("two.db");
    let one = SqliteStore::open(&path).await.unwrap();
    let two = SqliteStore::open(&path).await.unwrap();
    let first = unleased(&one, "run_1").await;
    let second = unleased(&one, "run_2").await;
    assert_eq!(one.acquire(&first, "engine_one", 10, UNTIL).await, Ok(1));
    assert_eq!(two.acquire(&second, "engine_two", 10, UNTIL).await, Ok(1));
    for (store, run, owner) in [(&two, &first, "engine_two"), (&one, &second, "engine_one")] {
        assert!(matches!(
            store.acquire(run, owner, 20, UNTIL).await,
            Err(StoreError::Owned)
        ));
        assert!(matches!(
            store
                .commit(commit(run, owner, 1, 20, LeaseChange::Keep))
                .await,
            Err(StoreError::Owned)
        ));
    }
    // Clones share the store, and so its locks.
    let clone = one.clone();
    drop(one);
    assert!(matches!(
        two.acquire(&first, "engine_two", 20, UNTIL).await,
        Err(StoreError::Owned)
    ));
    drop(clone);
    // The last handle is gone: its leases are taken over.
    assert_eq!(two.acquire(&first, "engine_two", 20, UNTIL).await, Ok(1));
}

#[tokio::test]
async fn a_lease_without_its_lock_file_waits_for_expiry() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("missing.db");
    let one = SqliteStore::open(&path).await.unwrap();
    let run = unleased(&one, "run_1").await;
    one.acquire(&run, "engine_one", 10, 5_000).await.unwrap();
    let file = one.owners_directory().unwrap().join("engine_one.lock");
    assert!(file.exists());
    drop(one);
    std::fs::remove_file(&file).unwrap();
    let two = SqliteStore::open(&path).await.unwrap();
    assert!(matches!(
        two.acquire(&run, "engine_two", 4_999, UNTIL).await,
        Err(StoreError::Owned)
    ));
    assert_eq!(two.acquire(&run, "engine_two", 5_000, UNTIL).await, Ok(1));
}

#[tokio::test]
async fn owners_that_are_not_file_names_are_never_taken_over() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("names.db");
    let long = "a".repeat(65);
    let owners = [
        "../x",
        long.as_str(),
        "",
        "Engine_A",
        "a b",
        "x.lock",
        "a/b",
    ];
    let one = SqliteStore::open(&path).await.unwrap();
    let mut runs = Vec::new();
    for (index, owner) in owners.iter().enumerate() {
        let run = unleased(&one, &format!("run_{index}")).await;
        one.acquire(&run, owner, 10, 5_000).await.unwrap();
        runs.push(run);
    }
    let dir = one.owners_directory().unwrap().to_owned();
    drop(one);
    // No file was made for any of them, inside or outside the directory.
    let made: Vec<_> = std::fs::read_dir(&dir)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.file_name())
                .collect()
        })
        .unwrap_or_default();
    assert!(made.is_empty(), "{made:?}");
    assert!(!directory.path().join("x.lock").exists());
    let two = SqliteStore::open(&path).await.unwrap();
    for (run, owner) in runs.iter().zip(owners) {
        assert!(
            matches!(
                two.acquire(run, "engine_two", 20, UNTIL).await,
                Err(StoreError::Owned)
            ),
            "the lease of {owner:?} is honoured"
        );
        assert_eq!(two.acquire(run, "engine_two", 5_000, UNTIL).await, Ok(1));
    }
}

#[tokio::test]
async fn files_of_ended_owners_are_swept_on_open() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("swept.db");
    let live = SqliteStore::open(&path).await.unwrap();
    let held = unleased(&live, "run_held").await;
    let orphan = unleased(&live, "run_orphan").await;
    live.acquire(&held, "engine_live", 10, UNTIL).await.unwrap();
    let dir = live.owners_directory().unwrap().to_owned();
    {
        // An owner whose store closed while it held a lease, and two that left only files.
        let dead = SqliteStore::open(&path).await.unwrap();
        dead.acquire(&orphan, "engine_dead", 10, UNTIL)
            .await
            .unwrap();
    }
    std::fs::write(dir.join("engine_gone.lock"), b"").unwrap();
    std::fs::write(dir.join("engine_gone_too.lock"), b"").unwrap();
    // Files that are not owner locks are left alone.
    std::fs::write(dir.join("notes.txt"), b"keep").unwrap();
    std::fs::write(dir.join("Upper.lock"), b"keep").unwrap();
    let _next = SqliteStore::open(&path).await.unwrap();
    let mut left: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    assert_eq!(
        left,
        [
            "Upper.lock",
            "engine_dead.lock",
            "engine_live.lock",
            "notes.txt"
        ],
        "the files of owners without leases are gone; the live one and the one whose lease is \
         still to be taken over stay"
    );
}

#[tokio::test]
async fn an_unwritable_lock_directory_falls_back_to_expiry() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("blocked.db");
    let one = SqliteStore::open(&path).await.unwrap();
    // A file where the directory would go: it cannot be created.
    let dir = one.owners_directory().unwrap().to_owned();
    std::fs::write(&dir, b"in the way").unwrap();
    let run = unleased(&one, "run_1").await;
    assert_eq!(one.acquire(&run, "engine_one", 10, 5_000).await, Ok(1));
    drop(one);
    let two = SqliteStore::open(&path).await.unwrap();
    assert!(matches!(
        two.acquire(&run, "engine_two", 20, UNTIL).await,
        Err(StoreError::Owned)
    ));
    assert_eq!(two.acquire(&run, "engine_two", 5_000, UNTIL).await, Ok(1));
    assert_eq!(std::fs::read(&dir).unwrap(), b"in the way");
}

#[tokio::test]
async fn the_lock_files_of_a_store_without_leases_are_removed_when_it_closes() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("clean.db");
    let store = SqliteStore::open(&path).await.unwrap();
    let run = unleased(&store, "run_1").await;
    store.acquire(&run, "engine_one", 10, UNTIL).await.unwrap();
    let file = store.owners_directory().unwrap().join("engine_one.lock");
    assert!(file.exists());
    store.release(&run, "engine_one").await.unwrap();
    drop(store);
    assert!(!file.exists(), "released, then closed: nothing to prove");
    // A store that never writes a lease makes no directory.
    let fresh = directory.path().join("fresh.db");
    let store = SqliteStore::open(&fresh).await.unwrap();
    unleased(&store, "run_1").await;
    assert!(!store.owners_directory().unwrap().exists());
}
