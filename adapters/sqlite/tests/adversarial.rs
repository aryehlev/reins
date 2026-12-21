//! `SqliteStore` under attack: many writers in one process and a writer killed in the middle of
//! its commits by another, locks held beyond the busy timeout while a file is opened, handles
//! racing to create one file, damaged files (truncated, overwritten, tables dropped, artifact
//! bytes changed), very large artifacts and very many events.
//!
//! The test `child` is the other process of `a_process_killed_while_committing_...`: the test
//! starts a copy of this test binary running only `child` (`child --exact`) with the
//! environment variable `REINS_SQLITE_ADVERSARIAL_ROLE` set; without it `child` does nothing.

use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use reins_core::store::{ArtifactRecord, Commit, EffectRecord, LeaseChange, Store, StoreError};
use reins_protocol::common::ArtifactKind;
use reins_protocol::ident::{EffectId, RunId};
use reins_sqlite::{FsKind, SqliteOptions, SqliteStore};
use serde_json::{json, Value};
use tempfile::TempDir;

const ROLE: &str = "REINS_SQLITE_ADVERSARIAL_ROLE";
const FILE: &str = "REINS_SQLITE_ADVERSARIAL_FILE";
const MARKER: &str = "@reins-adversarial ";

fn run_id(text: &str) -> RunId {
    RunId::new(text).unwrap()
}

fn event(run: &RunId, seq: u64, data: Value) -> Value {
    json!({"type": "custom", "run": run.as_str(), "seq": seq, "name": "test.append", "data": data})
}

fn commit(run: &RunId, expected: u64, owner: &str, events: Vec<Value>) -> Commit {
    Commit {
        run: run.clone(),
        owner: owner.to_owned(),
        expected_version: expected,
        now_ms: 0,
        record: json!({"status": "running", "by": owner}),
        events,
        effects: Vec::new(),
        artifacts: Vec::new(),
        lease: LeaseChange::Keep,
        force: false,
    }
}

fn reason(error: &reins_protocol::ErrorObject) -> String {
    error
        .data_member("reason")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// The options of the tests in which connections race to write. SQLite does not queue them: each tries
/// again after a pause, so one can lose for a long time where a disk takes 100 ms to flush, and the
/// default of 5 s ran out on a Windows machine.
fn patient() -> SqliteOptions {
    SqliteOptions::default().with_busy_timeout(Duration::from_secs(60))
}

/// Before the fix, about one in twenty rounds had a handle fail at once with "database is
/// locked": two connections switching one new file to WAL mode at the same moment make SQLite
/// answer one of them SQLITE_BUSY without waiting for the busy timeout.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn handles_racing_to_create_a_file_never_fail_as_busy() {
    let directory = TempDir::new().unwrap();
    let mut failures = Vec::new();
    for round in 0..100 {
        let path = directory.path().join(format!("raced_{round}.db"));
        let tasks: Vec<_> = (0..12)
            .map(|index| {
                let path = path.clone();
                tokio::spawn(async move {
                    let store = SqliteStore::open_with(&path, patient()).await?;
                    let run = run_id(&format!("run_{index}"));
                    store
                        .create(commit(&run, 0, "racer", vec![event(&run, 1, json!(index))]))
                        .await
                        .map_err(|error| error.to_error(&run))?;
                    Ok::<_, reins_protocol::ErrorObject>(store)
                })
            })
            .collect();
        let mut stores = Vec::new();
        for task in tasks {
            match task.await.unwrap() {
                Ok(store) => stores.push(store),
                Err(error) => failures.push(format!("round {round}: {error:?}")),
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
        for store in stores {
            assert_eq!(store.runs().await.unwrap().len(), 12, "round {round}");
        }
    }
}

#[tokio::test]
async fn opening_a_file_locked_beyond_the_busy_timeout_is_busy_and_retryable() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("locked.db");
    drop(SqliteStore::open(&path).await.unwrap());
    let blocker = rusqlite::Connection::open(&path).unwrap();
    blocker.execute_batch("BEGIN EXCLUSIVE;").unwrap();

    let patience = Duration::from_millis(400);
    let started = Instant::now();
    let error = SqliteStore::open_with(&path, SqliteOptions::default().with_busy_timeout(patience))
        .await
        .unwrap_err();
    let waited = started.elapsed();
    assert_eq!(reason(&error), "busy", "{error:?}");
    assert!(error.is_retryable());
    assert!(
        waited >= patience,
        "it gave up after {waited:?}, before the busy timeout of {patience:?}"
    );

    // Released within the timeout: the open waits for it and succeeds.
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(150));
        blocker.execute_batch("COMMIT;").unwrap();
    });
    SqliteStore::open_with(
        &path,
        SqliteOptions::default().with_busy_timeout(Duration::from_secs(10)),
    )
    .await
    .unwrap();
    release.join().unwrap();
}

/// Sixteen writers on four handles append to one run, each retrying its compare-and-swap until it
/// wins: every append lands exactly once, in one contiguous log, and the version counts commits.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn writers_racing_in_one_process_build_one_contiguous_log() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("contended.db");
    let run = run_id("contended");
    let first = SqliteStore::open_with(&path, patient()).await.unwrap();
    first
        .create(commit(
            &run,
            0,
            "creator",
            vec![event(&run, 1, json!("creator"))],
        ))
        .await
        .unwrap();
    let mut handles = vec![first];
    for _ in 1..4 {
        handles.push(SqliteStore::open_with(&path, patient()).await.unwrap());
    }
    const APPENDS: u64 = 25;
    let mut tasks = Vec::new();
    for writer in 0..16 {
        let store = handles[writer % 4].clone();
        let run = run.clone();
        tasks.push(tokio::spawn(async move {
            let name = format!("writer_{writer}");
            let mut conflicts = 0u64;
            for append in 0..APPENDS {
                loop {
                    let head = store.head(&run).await.unwrap().unwrap();
                    let mut next = commit(
                        &run,
                        head.version,
                        &name,
                        vec![event(&run, head.seq + 1, json!([name, append]))],
                    );
                    next.record = json!({"status": "running", "last": [name, append]});
                    match store.commit(next).await {
                        Ok(version) => {
                            assert_eq!(version, head.version + 1);
                            break;
                        }
                        Err(StoreError::VersionMismatch { expected, actual }) => {
                            assert!(actual > expected);
                            conflicts += 1;
                        }
                        Err(other) => panic!("{name}: {other:?}"),
                    }
                }
            }
            conflicts
        }));
    }
    let mut conflicts = 0;
    for task in tasks {
        conflicts += task.await.unwrap();
    }
    let reopened = SqliteStore::open(&path).await.unwrap();
    let stored = reopened.load(&run).await.unwrap().unwrap();
    assert_eq!(stored.version, 1 + 16 * APPENDS);
    assert_eq!(stored.seq, 1 + 16 * APPENDS);
    let events = reopened.events(&run, 0, usize::MAX).await.unwrap();
    assert_eq!(events.len() as u64, 1 + 16 * APPENDS);
    let mut seen = std::collections::BTreeSet::new();
    for (index, event) in events.iter().enumerate() {
        assert_eq!(event["seq"], json!(index + 1));
        assert!(seen.insert(event["data"].to_string()), "twice: {event}");
    }
    // The last event's author wrote the record in the same transaction.
    assert_eq!(stored.record["last"], events.last().unwrap()["data"]);
    eprintln!("{conflicts} compare-and-swap conflicts");
}

/// Writers race for the lease of one run at the same moment: exactly one wins; the others are
/// kept out until it expires or is released, and none of them can commit without `force`.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn the_lease_has_exactly_one_winner_under_contention() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("lease.db");
    let run = run_id("leased");
    let store = SqliteStore::open(&path).await.unwrap();
    store
        .create(commit(&run, 0, "creator", vec![event(&run, 1, json!(0))]))
        .await
        .unwrap();
    for round in 0..10u64 {
        let now = 1_000 * (round + 1) * 10;
        let mut tasks = Vec::new();
        for contender in 0..12 {
            let path = path.clone();
            let run = run.clone();
            tasks.push(tokio::spawn(async move {
                let store = SqliteStore::open_with(&path, patient()).await.unwrap();
                let owner = format!("engine_{round}_{contender}");
                let result = store.acquire(&run, &owner, now, now + 5_000).await;
                (owner, store, result)
            }));
        }
        let mut winners = Vec::new();
        let mut losers = Vec::new();
        for task in tasks {
            let (owner, store, result) = task.await.unwrap();
            match result {
                Ok(_) => winners.push((owner, store)),
                Err(StoreError::Owned) => losers.push((owner, store)),
                Err(other) => panic!("{other:?}"),
            }
        }
        assert_eq!(winners.len(), 1, "round {round}: {} winners", winners.len());
        let (winner, winning) = winners.pop().unwrap();
        let head = winning.head(&run).await.unwrap().unwrap();
        assert_eq!(head.lease.as_ref().unwrap().owner, winner);
        for (loser, losing) in &losers {
            let mut attempt = commit(&run, head.version, loser, Vec::new());
            attempt.now_ms = now + 1;
            assert!(matches!(
                losing.commit(attempt).await,
                Err(StoreError::Owned)
            ));
            // Releasing a lease one does not hold changes nothing.
            losing.release(&run, loser).await.unwrap();
        }
        let mut own = commit(&run, head.version, &winner, Vec::new());
        own.now_ms = now + 1;
        winning.commit(own).await.unwrap();
        winning.release(&run, &winner).await.unwrap();
        assert!(store.head(&run).await.unwrap().unwrap().lease.is_none());
    }
}

/// What the killed child commits: three events, one effect, one artifact and a record counting
/// its commits, in each transaction.
fn crash_commit(run: &RunId, version: u64, seq: u64) -> Commit {
    let next = version + 1;
    let mut commit = commit(
        run,
        version,
        "child",
        (seq + 1..=seq + 3)
            .map(|seq| event(run, seq, json!({"commit": next})))
            .collect(),
    );
    commit.record = json!({"status": "running", "commits": next, "pad": "r".repeat(4096)});
    commit.effects = vec![EffectRecord {
        effect: EffectId::new(format!("{run}/{next}")).unwrap(),
        revision: next,
        action: "tool".into(),
        name: Some("crash.test".into()),
        started: None,
        result: Some(json!({"value": next})),
    }];
    commit.artifacts = vec![ArtifactRecord::new(
        ArtifactKind::Log,
        Some("text/plain"),
        format!("commit {next}\n").repeat(512).into_bytes(),
    )];
    commit
}

/// The other process: commit in a tight loop until killed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child() {
    let Ok(role) = std::env::var(ROLE) else {
        return;
    };
    assert_eq!(role, "committer");
    let path = PathBuf::from(std::env::var(FILE).unwrap());
    let run = run_id("crash");
    let store = SqliteStore::open(&path).await.unwrap();
    let head = store.head(&run).await.unwrap();
    let (mut version, mut seq) = match head {
        Some(head) => (head.version, head.seq),
        None => {
            let mut first = crash_commit(&run, 0, 0);
            first.expected_version = 0;
            store.create(first).await.unwrap();
            (1, 3)
        }
    };
    println!("{MARKER}ready");
    std::io::stdout().flush().unwrap();
    loop {
        store
            .commit(crash_commit(&run, version, seq))
            .await
            .unwrap();
        version += 1;
        seq += 3;
    }
}

/// The file after a kill: everything a commit wrote is there for every commit that is, and
/// nothing of any other.
async fn assert_consistent(path: &Path, run: &RunId) -> u64 {
    let store = SqliteStore::open(path).await.unwrap();
    let stored = store.load(run).await.unwrap().unwrap();
    let commits = stored.version;
    assert_eq!(stored.record["commits"], json!(commits));
    assert_eq!(stored.seq, 3 * commits);
    let events = store.events(run, 0, usize::MAX).await.unwrap();
    assert_eq!(events.len() as u64, 3 * commits);
    for (index, event) in events.iter().enumerate() {
        assert_eq!(event["seq"], json!(index + 1));
        assert_eq!(event["data"]["commit"], json!(index / 3 + 1));
    }
    let effects = store.effects(run).await.unwrap();
    assert_eq!(effects.len() as u64, commits);
    for number in 1..=commits {
        let artifact = crash_commit(run, number - 1, 0).artifacts.remove(0);
        assert_eq!(
            store
                .artifact(run, artifact.descriptor.reference.as_str())
                .await
                .unwrap(),
            Some(artifact)
        );
    }
    let beyond = crash_commit(run, commits, 0).artifacts.remove(0);
    assert_eq!(
        store
            .artifact(run, beyond.descriptor.reference.as_str())
            .await
            .unwrap(),
        None
    );
    commits
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_process_killed_while_committing_leaves_every_commit_whole_or_absent() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("killed.db");
    let run = run_id("crash");
    let mut total = 0;
    // Then for longer, where a commit takes long (a slow disk), until enough were made.
    let longer = std::iter::successors(Some(100u64), |delay| Some((delay * 2).min(2_000))).take(20);
    let delays = [2u64, 5, 9, 14, 20, 27, 35, 44, 54, 65].into_iter();
    for (round, delay) in delays.chain(longer).enumerate() {
        if round >= 10 && total > 10 {
            break;
        }
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["child", "--exact", "--nocapture", "--test-threads=1", "-q"])
            .env(ROLE, "committer")
            .env(FILE, &path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        loop {
            let line = lines.next().expect("the child says ready").unwrap();
            if line.starts_with(MARKER) {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(delay));
        child.kill().unwrap();
        child.wait().unwrap();
        let commits = assert_consistent(&path, &run).await;
        assert!(commits >= total, "commits were lost: {commits} < {total}");
        total = commits;
    }
    assert!(total > 10, "the child committed only {total} times");
}

/// A copy of `path` (with its write-ahead log checkpointed into it) at `name`.
fn copy(path: &Path, name: &str) -> PathBuf {
    let connection = rusqlite::Connection::open(path).unwrap();
    connection
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
    drop(connection);
    let target = path.with_file_name(name);
    std::fs::copy(path, &target).unwrap();
    target
}

async fn filled(directory: &TempDir) -> PathBuf {
    let path = directory.path().join("full.db");
    let store = SqliteStore::open(&path).await.unwrap();
    for index in 0..200u64 {
        let run = run_id(&format!("run_{index}"));
        let mut first = commit(
            &run,
            0,
            "filler",
            vec![event(&run, 1, json!("e".repeat(2000)))],
        );
        first.record = json!({"status": "running", "pad": "p".repeat(3000)});
        store.create(first).await.unwrap();
        store
            .put_artifact(
                &run,
                ArtifactRecord::json(&json!({"index": index, "pad": "a".repeat(5000)})),
            )
            .await
            .unwrap();
    }
    drop(store);
    path
}

#[tokio::test]
async fn truncated_files_are_refused_as_damaged() {
    let directory = TempDir::new().unwrap();
    let path = filled(&directory).await;
    let length = std::fs::metadata(&path).unwrap().len();
    for (name, keep) in [("half.db", length / 2), ("header.db", 100)] {
        let damaged = copy(&path, name);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&damaged)
            .unwrap()
            .set_len(keep)
            .unwrap();
        let error = SqliteStore::open(&damaged).await.unwrap_err();
        assert_eq!(reason(&error), "corrupt", "{name}: {error:?}");
        assert!(!error.is_retryable(), "{name}");
        assert!(error.message.contains("damaged"), "{error:?}");
    }
}

/// SQLite keeps no checksums: bytes overwritten inside a value go unnoticed by it. Before the fix
/// an artifact whose stored bytes were changed was served as if intact.
#[tokio::test]
async fn damaged_artifact_bytes_are_reported_not_served() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("artifacts.db");
    let store = SqliteStore::open(&path).await.unwrap();
    let run = run_id("run_1");
    store
        .create(commit(&run, 0, "writer", vec![event(&run, 1, json!(1))]))
        .await
        .unwrap();
    let log = ArtifactRecord::new(
        ArtifactKind::Log,
        Some("text/plain"),
        b"line\n".repeat(10_000),
    );
    let reference = log.descriptor.reference.as_str().to_owned();
    store.put_artifact(&run, log.clone()).await.unwrap();
    assert_eq!(
        store.artifact(&run, &reference).await.unwrap(),
        Some(log.clone())
    );

    // The same number of bytes, one of them different, as damage on the disk would leave it.
    let connection = rusqlite::Connection::open(&path).unwrap();
    let mut changed = log.content.clone();
    changed[25_000] = b'X';
    connection
        .execute(
            "UPDATE artifacts SET content = ?1 WHERE ref = ?2",
            rusqlite::params![changed, reference],
        )
        .unwrap();
    let error = store.artifact(&run, &reference).await.unwrap_err();
    assert!(
        matches!(&error, StoreError::Unavailable(message) if message.contains("digest")),
        "{error:?}"
    );
    // Bytes cut off.
    connection
        .execute(
            "UPDATE artifacts SET content = ?1 WHERE ref = ?2",
            rusqlite::params![&log.content[..1000], reference],
        )
        .unwrap();
    let error = store.artifact(&run, &reference).await.unwrap_err();
    assert!(
        matches!(&error, StoreError::Unavailable(message) if message.contains("1000 bytes")),
        "{error:?}"
    );

    // And a descriptor that contradicts its content is not stored in the first place.
    let mut lying = ArtifactRecord::new(ArtifactKind::Text, None, b"short".to_vec());
    lying.content = b"longer than described".to_vec();
    for result in [
        store.put_artifact(&run, lying.clone()).await,
        store
            .commit(Commit {
                artifacts: vec![lying.clone()],
                ..commit(&run, 1, "writer", Vec::new())
            })
            .await
            .map(|_| ()),
    ] {
        assert!(
            matches!(&result, Err(StoreError::Rejected(message)) if message.contains("descriptor")),
            "{result:?}"
        );
    }
    assert_eq!(store.load(&run).await.unwrap().unwrap().version, 1);
}

#[tokio::test]
async fn overwritten_pages_never_pass_for_data() {
    let directory = TempDir::new().unwrap();
    let path = filled(&directory).await;
    let length = std::fs::metadata(&path).unwrap().len();
    for (name, at) in [("third.db", length / 3), ("twothirds.db", 2 * length / 3)] {
        let damaged = copy(&path, name);
        {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .open(&damaged)
                .unwrap();
            file.seek(SeekFrom::Start(at)).unwrap();
            file.write_all(&[0xA5; 16_384]).unwrap();
        }
        let store = match SqliteStore::open(&damaged).await {
            Ok(store) => store,
            Err(error) => {
                assert_eq!(reason(&error), "corrupt", "{name}: {error:?}");
                continue;
            }
        };
        let mut failures = 0;
        for index in 0..200u64 {
            let run = run_id(&format!("run_{index}"));
            let expected = ArtifactRecord::json(&json!({"index": index, "pad": "a".repeat(5000)}));
            // Whatever is returned is what was written; what is damaged is an error.
            match store
                .artifact(&run, expected.descriptor.reference.as_str())
                .await
            {
                Ok(found) => assert_eq!(found, Some(expected), "{name}: run_{index}"),
                Err(StoreError::Unavailable(_)) => failures += 1,
                Err(other) => panic!("{other:?}"),
            }
            match store.events(&run, 0, 10).await {
                Ok(events) => {
                    assert_eq!(events, vec![event(&run, 1, json!("e".repeat(2000)))]);
                }
                Err(StoreError::Unavailable(_)) => failures += 1,
                Err(other) => panic!("{other:?}"),
            }
        }
        assert!(failures > 0, "{name}: the damage went unnoticed");
    }
}

#[tokio::test]
async fn a_file_that_lost_tables_is_refused() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("dropped.db");
    drop(SqliteStore::open(&path).await.unwrap());
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch("DROP TABLE events; DROP TABLE effects;")
        .unwrap();
    let error = SqliteStore::open(&path).await.unwrap_err();
    assert_eq!(reason(&error), "schema_incomplete", "{error:?}");
    assert!(error.message.contains("events, effects"), "{error:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn very_large_artifacts_round_trip_and_stay_content_addressed() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("large.db");
    let store = SqliteStore::open(&path).await.unwrap();
    let run = run_id("run_large");
    store
        .create(commit(&run, 0, "writer", vec![event(&run, 1, json!(1))]))
        .await
        .unwrap();
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let bytes: Vec<u8> = (0..48 << 20)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 24) as u8
        })
        .collect();
    let large = ArtifactRecord::new(ArtifactKind::Binary, None, bytes);
    let reference = large.descriptor.reference.as_str().to_owned();
    let mut with_it = commit(&run, 1, "writer", vec![event(&run, 2, json!(2))]);
    with_it.artifacts = vec![large.clone()];
    store.commit(with_it).await.unwrap();
    store.put_artifact(&run, large.clone()).await.unwrap();
    let reopened = SqliteStore::open(&path).await.unwrap();
    let found = reopened.artifact(&run, &reference).await.unwrap().unwrap();
    assert_eq!(found.descriptor, large.descriptor);
    assert!(found.content == large.content);
    let mut other = ArtifactRecord::new(ArtifactKind::Binary, None, vec![7u8; 48 << 20]);
    other.descriptor.reference = large.descriptor.reference.clone();
    assert!(matches!(
        reopened.put_artifact(&run, other).await,
        Err(StoreError::Rejected(_))
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn very_many_events_stay_ordered_and_pageable() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("many.db");
    let store = Arc::new(SqliteStore::open(&path).await.unwrap());
    let run = run_id("run_many");
    let big: Vec<Value> = (1..=20_000)
        .map(|seq| event(&run, seq, json!(seq)))
        .collect();
    store.create(commit(&run, 0, "writer", big)).await.unwrap();
    let mut seq = 20_000;
    for version in 1..=200u64 {
        let batch = (seq + 1..=seq + 50)
            .map(|seq| event(&run, seq, json!(seq)))
            .collect();
        store
            .commit(commit(&run, version, "writer", batch))
            .await
            .unwrap();
        seq += 50;
    }
    // One event out of order in a large commit: nothing of it is stored.
    let mut broken: Vec<Value> = (seq + 1..=seq + 5_000)
        .map(|seq| event(&run, seq, json!(seq)))
        .collect();
    broken[4_000] = event(&run, seq + 4_002, json!("gap"));
    assert!(matches!(
        store.commit(commit(&run, 201, "writer", broken)).await,
        Err(StoreError::Rejected(_))
    ));
    let head = store.head(&run).await.unwrap().unwrap();
    assert_eq!((head.version, head.seq), (201, 30_000));
    let mut after = 0;
    let mut pages = 0;
    loop {
        let page = store.events(&run, after, 1_000).await.unwrap();
        if page.is_empty() {
            break;
        }
        for event in &page {
            after += 1;
            assert_eq!(event["seq"], json!(after));
            assert_eq!(event["data"], json!(after));
        }
        pages += 1;
    }
    assert_eq!((after, pages), (30_000, 30));
    assert_eq!(
        store.events(&run, 29_990, usize::MAX).await.unwrap().len(),
        10
    );
    assert!(store.events(&run, u64::MAX, 10).await.unwrap().is_empty());
}

// ------------------------------------------------------------------------ network file systems

fn on_nfs(_directory: &Path) -> FsKind {
    FsKind::Network("nfs")
}

fn on_something_unknown(_directory: &Path) -> FsKind {
    FsKind::Unknown
}

/// SQLite's locks and its shared-memory WAL index do not work across hosts: a file on a network
/// file system is refused before anything is created, unless the operator says that exactly one
/// host ever opens it.
#[tokio::test]
async fn a_store_on_a_network_filesystem_is_refused() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("shared.db");
    let error = SqliteStore::open_with(
        &path,
        SqliteOptions::default().with_filesystem_probe(on_nfs),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, reins_protocol::ErrorCode::Internal, "{error:?}");
    assert_eq!(reason(&error), "network_filesystem");
    assert_eq!(error.data_member("filesystem"), Some(&json!("nfs")));
    assert!(!error.is_retryable());
    assert!(
        error.message.contains("allow_network_filesystem"),
        "{}",
        error.message
    );
    assert!(!path.exists(), "nothing was created");
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);

    // An existing file is refused just the same, and left as it was.
    drop(SqliteStore::open(&path).await.unwrap());
    let before = std::fs::read(&path).unwrap();
    let error = SqliteStore::open_with(
        &path,
        SqliteOptions::default().with_filesystem_probe(on_nfs),
    )
    .await
    .unwrap_err();
    assert_eq!(reason(&error), "network_filesystem");
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[tokio::test]
async fn allow_network_filesystem_opens_it() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("single_host.db");
    let store = SqliteStore::open_with(
        &path,
        SqliteOptions::default()
            .with_filesystem_probe(on_nfs)
            .with_allow_network_filesystem(true),
    )
    .await
    .unwrap();
    let run = run_id("run_1");
    store
        .create(commit(&run, 0, "engine_one", Vec::new()))
        .await
        .unwrap();
    assert_eq!(store.runs().await.unwrap(), [run]);
}

/// A probe for which every directory inside one named `remote_share` is on NFS (its test needs
/// symbolic links, so Unix only).
#[cfg(unix)]
fn nfs_inside_remote_share(directory: &Path) -> FsKind {
    if directory
        .components()
        .any(|component| component.as_os_str() == "remote_share")
    {
        FsKind::Network("nfs")
    } else {
        FsKind::Local
    }
}

/// Review finding S8P2-ROBUST-03: SQLite follows a symbolic link at the store path and keeps the
/// database, its `-wal` and its `-shm` next to the file the link names, so that file's directory
/// decides. A link on a local disk to a file on NFS is refused like the file itself, whether the
/// target exists yet or not and through a chain of links; a link the other way is allowed.
/// Revert check: with the directory of the link probed, every link below opens.
#[cfg(unix)]
#[tokio::test]
async fn a_link_to_a_file_on_a_network_filesystem_is_refused() {
    use std::os::unix::fs::symlink;
    let directory = TempDir::new().unwrap();
    let local = directory.path().join("local");
    let share = directory.path().join("remote_share");
    std::fs::create_dir(&local).unwrap();
    std::fs::create_dir(&share).unwrap();
    let options = || SqliteOptions::default().with_filesystem_probe(nfs_inside_remote_share);
    let refused = |result: Result<SqliteStore, reins_protocol::ErrorObject>| match result {
        Ok(_) => panic!("a store on the share was opened"),
        Err(error) => {
            assert_eq!(reason(&error), "network_filesystem", "{error:?}");
            assert_eq!(error.data_member("filesystem"), Some(&json!("nfs")));
        }
    };

    // A relative link whose target does not exist yet: SQLite would create it on the share.
    let dangling = local.join("new.db");
    symlink("../remote_share/new.db", &dangling).unwrap();
    refused(SqliteStore::open_with(&dangling, options()).await);
    assert_eq!(
        std::fs::read_dir(&share).unwrap().count(),
        0,
        "nothing was created"
    );

    // An absolute link to an existing store on the share, and a chain of two links to it.
    let existing = share.join("runs.db");
    drop(
        SqliteStore::open_with(&existing, options().with_allow_network_filesystem(true))
            .await
            .unwrap(),
    );
    let absolute = local.join("runs.db");
    symlink(&existing, &absolute).unwrap();
    refused(SqliteStore::open_with(&absolute, options()).await);
    let chained = local.join("chained.db");
    symlink("runs.db", &chained).unwrap();
    refused(SqliteStore::open_with(&chained, options()).await);

    // A directory link on the way is resolved by the real probe's canonicalization; the file
    // itself decides here.
    let back = share.join("back.db");
    symlink(local.join("local.db"), &back).unwrap();
    SqliteStore::open_with(&back, options()).await.unwrap();
    assert!(local.join("local.db").exists());
}

/// What cannot be identified is not refused: the check guards against a known hazard, it does
/// not demand proof of safety.
#[tokio::test]
async fn an_unknown_filesystem_is_allowed() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("unknown.db");
    SqliteStore::open_with(
        &path,
        SqliteOptions::default().with_filesystem_probe(on_something_unknown),
    )
    .await
    .unwrap();
    assert!(path.exists());
}

/// The real probe: the test's own temporary directory and, where there is one, a RAM disk are
/// local.
#[tokio::test]
async fn tmpfs_and_the_test_disk_are_local() {
    let directory = TempDir::new().unwrap();
    let kind = reins_sqlite::fs::filesystem(directory.path());
    assert!(!matches!(kind, FsKind::Network(_)), "{kind:?}");
    #[cfg(target_os = "linux")]
    {
        assert_eq!(kind, FsKind::Local, "the test disk is identified");
        let shm = Path::new("/dev/shm");
        if shm.is_dir() {
            assert_eq!(reins_sqlite::fs::filesystem(shm), FsKind::Local);
        }
        assert_eq!(
            reins_sqlite::fs::filesystem(Path::new("/proc")),
            FsKind::Local
        );
    }
    // The default probe opens a store there.
    SqliteStore::open(&directory.path().join("local.db"))
        .await
        .unwrap();
}
