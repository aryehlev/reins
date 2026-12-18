//! `SqliteStore` against the store conformance suite of `reins-core`, and what only a file-backed
//! store has: reopening, the schema version, foreign and newer files, a lock held beyond the busy
//! timeout, unreadable rows, and documents too deep to read back.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use reins_core::store::{ArtifactRecord, Commit, EffectRecord, LeaseChange, Store, StoreError};
use reins_core::testing::store_suite::{self, Subject};
use reins_protocol::common::RunStatus;
use reins_protocol::ident::{CallId, EffectId, RunId};
use reins_sqlite::{Durability, SqliteOptions, SqliteStore, MAX_JSON_DEPTH, SCHEMA_VERSION};
use serde_json::{json, Value};
use tempfile::TempDir;

/// A factory of fresh databases in one temporary directory, each opened twice: the two handles
/// of a subject share the file, not the connections.
struct Files {
    directory: TempDir,
    next: AtomicUsize,
    options: SqliteOptions,
}

impl Files {
    fn new(options: SqliteOptions) -> Arc<Self> {
        Arc::new(Self {
            directory: TempDir::new().unwrap(),
            next: AtomicUsize::new(0),
            options,
        })
    }

    async fn subject(&self) -> Subject {
        let path = self.directory.path().join(format!(
            "store_{}.db",
            self.next.fetch_add(1, Ordering::SeqCst)
        ));
        let one = SqliteStore::open_with(&path, self.options.clone())
            .await
            .unwrap();
        let two = SqliteStore::open_with(&path, self.options.clone())
            .await
            .unwrap();
        Subject::new(Arc::new(one), Arc::new(two))
    }
}

#[tokio::test]
async fn sqlite_store_conforms() {
    let files = Files::new(SqliteOptions::default());
    store_suite::assert_conforms(|| {
        let files = files.clone();
        async move { files.subject().await }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_store_conforms_on_several_threads() {
    let files = Files::new(SqliteOptions::default());
    store_suite::assert_conforms(|| {
        let files = files.clone();
        async move { files.subject().await }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_store_conforms_with_normal_durability_and_no_idle_readers() {
    let files = Files::new(
        SqliteOptions::default()
            .with_durability(Durability::Normal)
            .with_max_idle_readers(0),
    );
    store_suite::assert_conforms(|| {
        let files = files.clone();
        async move { files.subject().await }
    })
    .await;
}

/// `Durability::Full` asks SQLite for `F_FULLFSYNC`, macOS's flush to stable storage, on every
/// connection; `Normal` keeps SQLite's defaults. SQLite keeps the flags on every platform, so this
/// runs anywhere.
#[tokio::test]
async fn durability_full_sets_fullfsync() {
    let dir = TempDir::new().unwrap();
    for (durability, synchronous, full) in [(Durability::Full, 2, 1), (Durability::Normal, 1, 0)] {
        let store = SqliteStore::open_with(
            dir.path().join(format!("{durability:?}.db")),
            SqliteOptions::default().with_durability(durability),
        )
        .await
        .unwrap();
        assert_eq!(
            store.durability_pragmas().await.unwrap(),
            [[synchronous, full, full]; 2],
            "{durability:?}: [synchronous, fullfsync, checkpoint_fullfsync] of the writer and a reader"
        );
    }
}

fn run_id(text: &str) -> RunId {
    RunId::new(text).unwrap()
}

fn commit(run: &RunId, expected: u64, record: Value, events: Vec<Value>) -> Commit {
    Commit {
        run: run.clone(),
        owner: "engine_a".into(),
        expected_version: expected,
        now_ms: 0,
        record,
        events,
        effects: Vec::new(),
        artifacts: Vec::new(),
        lease: LeaseChange::Keep,
        force: false,
    }
}

fn event(seq: u64) -> Value {
    json!({"type": "custom", "run": "run_1", "seq": seq, "name": "x"})
}

#[tokio::test]
async fn everything_survives_closing_and_reopening_the_file() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("runs.db");
    let run = run_id("run_1");
    let effect = EffectRecord {
        effect: EffectId::new("run_1/0").unwrap(),
        revision: 0,
        action: "tool".into(),
        name: Some("apply_patch".into()),
        started: Some(CallId::new("call_1").unwrap()),
        result: Some(json!({"value": {"cost": 0.1, "big": u64::MAX}})),
    };
    let artifact = ArtifactRecord::json(&json!({"diff": "--- a/x\n+++ b/x\n"}));
    {
        let store = SqliteStore::open(&path).await.unwrap();
        let mut first = commit(
            &run,
            0,
            json!({"status": "running"}),
            vec![event(1), event(2)],
        );
        first.lease = LeaseChange::Hold { until_ms: 5_000 };
        store.create(first).await.unwrap();
        let mut second = commit(
            &run,
            1,
            json!({"status": "awaiting_approval", "usage": {"cost_usd": 0.30000000000000004}}),
            vec![event(3)],
        );
        second.effects = vec![effect.clone()];
        second.artifacts = vec![artifact.clone()];
        second.lease = LeaseChange::Release;
        store.commit(second).await.unwrap();
        store
            .create(commit(
                &run_id("run_2"),
                0,
                json!({"status": "completed"}),
                Vec::new(),
            ))
            .await
            .unwrap();
    }
    let store = SqliteStore::open(&path).await.unwrap();
    let stored = store.load(&run).await.unwrap().unwrap();
    assert_eq!((stored.version, stored.seq, stored.lease), (2, 3, None));
    assert_eq!(
        stored.record,
        json!({"status": "awaiting_approval", "usage": {"cost_usd": 0.30000000000000004}})
    );
    assert_eq!(
        store.events(&run, 0, 10).await.unwrap(),
        vec![event(1), event(2), event(3)]
    );
    assert_eq!(
        store.effect(&run, &effect.effect).await.unwrap(),
        Some(effect.clone())
    );
    assert_eq!(store.effects(&run).await.unwrap(), vec![effect]);
    assert_eq!(
        store
            .artifact(&run, artifact.descriptor.reference.as_str())
            .await
            .unwrap(),
        Some(artifact)
    );
    let head = store.head(&run).await.unwrap().unwrap();
    assert_eq!(head.status, Some(RunStatus::AwaitingApproval));
    assert_eq!(
        store.runs().await.unwrap(),
        vec![run.clone(), run_id("run_2")]
    );
    assert_eq!(store.active_runs().await.unwrap(), vec![run]);
    assert_eq!(store.schema_version().await.unwrap(), SCHEMA_VERSION);
    assert_eq!(store.path(), path.as_path());
}

#[tokio::test]
async fn a_new_file_is_marked_and_versioned() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("new.db");
    let store = SqliteStore::open(&path).await.unwrap();
    assert_eq!(store.schema_version().await.unwrap(), 1);
    drop(store);
    let connection = rusqlite::Connection::open(&path).unwrap();
    let application: i64 = connection
        .query_row("PRAGMA application_id", [], |row| row.get(0))
        .unwrap();
    assert_eq!(application, 0x5245_494E, "the bytes REIN");
    let mode: String = connection
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
    let mut tables: Vec<String> = connection
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    tables.sort();
    assert_eq!(tables, ["artifacts", "effects", "events", "meta", "runs"]);
}

fn reason(error: &reins_protocol::ErrorObject) -> String {
    error
        .data_member("reason")
        .unwrap()
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn a_newer_schema_is_refused() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("newer.db");
    SqliteStore::open(&path).await.unwrap();
    {
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute(
                "UPDATE meta SET value = ?1 WHERE key = 'schema_version'",
                [(SCHEMA_VERSION + 1).to_string()],
            )
            .unwrap();
    }
    let error = SqliteStore::open(&path).await.unwrap_err();
    assert_eq!(error.code.as_str(), "internal");
    assert_eq!(reason(&error), "schema_too_new");
    assert_eq!(error.data_member("found"), Some(&json!(SCHEMA_VERSION + 1)));
    assert_eq!(error.data_member("supported"), Some(&json!(SCHEMA_VERSION)));
    assert!(error.message.contains("newer"), "{}", error.message);
    assert_eq!(
        error.data_member("path"),
        Some(&json!(path.display().to_string()))
    );
}

#[tokio::test]
async fn files_that_are_not_reins_stores_are_refused() {
    let directory = TempDir::new().unwrap();

    let foreign = directory.path().join("foreign.db");
    rusqlite::Connection::open(&foreign)
        .unwrap()
        .execute_batch("CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT);")
        .unwrap();
    let error = SqliteStore::open(&foreign).await.unwrap_err();
    assert_eq!(reason(&error), "not_a_reins_store");
    // Nothing was added to the foreign database.
    let tables: i64 = rusqlite::Connection::open(&foreign)
        .unwrap()
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(tables, 1);

    let marked = directory.path().join("marked.db");
    rusqlite::Connection::open(&marked)
        .unwrap()
        .execute_batch("PRAGMA application_id = 42;")
        .unwrap();
    assert_eq!(
        reason(&SqliteStore::open(&marked).await.unwrap_err()),
        "not_a_reins_store"
    );

    let text = directory.path().join("notes.txt");
    std::fs::write(&text, "these are not the pages of a database ".repeat(200)).unwrap();
    assert_eq!(
        reason(&SqliteStore::open(&text).await.unwrap_err()),
        "not_a_database"
    );

    let missing = directory.path().join("no/such/directory/runs.db");
    let error = SqliteStore::open(&missing).await.unwrap_err();
    assert_eq!(reason(&error), "sqlite");
    assert!(!missing.exists());

    assert_eq!(
        reason(&SqliteStore::open(":memory:").await.unwrap_err()),
        "wal_unavailable"
    );

    // A path is never read as an SQLite URI: `file:/<dir>/uri.db` is the relative path
    // `./file:/<dir>/uri.db` (whose directory `file:` does not exist), not the file `<dir>/uri.db`.
    let uri = format!("file:{}", directory.path().join("uri.db").display());
    assert_eq!(
        reason(&SqliteStore::open(&uri).await.unwrap_err()),
        "sqlite"
    );
    assert!(!directory.path().join("uri.db").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_handles_opening_a_new_file_at_once_agree_on_its_schema() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("raced.db");
    let mut tasks = Vec::new();
    for index in 0..8 {
        let path = path.clone();
        tasks.push(tokio::spawn(async move {
            let store = SqliteStore::open(&path).await.unwrap();
            let run = run_id(&format!("run_{index}"));
            store
                .create(commit(&run, 0, json!({"status": "running"}), Vec::new()))
                .await
                .unwrap();
            store
        }));
    }
    let mut stores = Vec::new();
    for task in tasks {
        stores.push(task.await.unwrap());
    }
    for store in &stores {
        assert_eq!(store.runs().await.unwrap().len(), 8);
        assert_eq!(store.schema_version().await.unwrap(), SCHEMA_VERSION);
    }
}

#[tokio::test]
async fn a_lock_held_beyond_the_busy_timeout_is_unavailable_and_retryable() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("busy.db");
    let store = SqliteStore::open_with(
        &path,
        SqliteOptions::default().with_busy_timeout(Duration::from_millis(100)),
    )
    .await
    .unwrap();
    let run = run_id("run_1");
    store
        .create(commit(
            &run,
            0,
            json!({"status": "running"}),
            vec![event(1)],
        ))
        .await
        .unwrap();

    // Another connection (as another process would) holds the write lock.
    let blocker = rusqlite::Connection::open(&path).unwrap();
    blocker.execute_batch("BEGIN IMMEDIATE;").unwrap();
    let error = store
        .commit(commit(
            &run,
            1,
            json!({"status": "running"}),
            vec![event(2)],
        ))
        .await
        .unwrap_err();
    let StoreError::Unavailable(message) = &error else {
        panic!("{error:?}");
    };
    assert!(message.contains("locked"), "{message}");
    let object = error.to_error(&run);
    assert_eq!(object.code.as_str(), "internal");
    assert!(object.is_retryable());
    for result in [
        store.acquire(&run, "engine_b", 0, 10).await.map(|_| ()),
        store.release(&run, "engine_a").await,
        store
            .put_artifact(&run, ArtifactRecord::json(&json!(1)))
            .await,
    ] {
        assert!(
            matches!(result, Err(StoreError::Unavailable(_))),
            "{result:?}"
        );
    }
    // Readers are not blocked by a writer.
    assert_eq!(store.load(&run).await.unwrap().unwrap().version, 1);
    assert_eq!(store.events(&run, 0, 10).await.unwrap(), vec![event(1)]);

    blocker.execute_batch("ROLLBACK;").unwrap();
    assert_eq!(
        store
            .commit(commit(
                &run,
                1,
                json!({"status": "running"}),
                vec![event(2)]
            ))
            .await
            .unwrap(),
        2
    );
}

#[tokio::test]
async fn a_writer_waits_for_a_lock_released_within_the_busy_timeout() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("wait.db");
    let store = SqliteStore::open(&path).await.unwrap();
    let run = run_id("run_1");
    store
        .create(commit(&run, 0, json!({}), vec![event(1)]))
        .await
        .unwrap();
    let blocker = rusqlite::Connection::open(&path).unwrap();
    blocker.execute_batch("BEGIN IMMEDIATE;").unwrap();
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        blocker.execute_batch("COMMIT;").unwrap();
    });
    assert_eq!(
        store
            .commit(commit(&run, 1, json!({}), vec![event(2)]))
            .await
            .unwrap(),
        2
    );
    release.join().unwrap();
}

fn nested(depth: usize) -> Value {
    let mut value = json!("leaf");
    for _ in 0..depth {
        value = json!({"down": value});
    }
    value
}

#[tokio::test]
async fn documents_too_deep_to_read_back_are_rejected_and_change_nothing() {
    let directory = TempDir::new().unwrap();
    let store = SqliteStore::open(directory.path().join("deep.db"))
        .await
        .unwrap();
    let run = run_id("run_1");
    // The deepest record that can be stored: the record object itself is one level.
    store
        .create(commit(&run, 0, nested(MAX_JSON_DEPTH), vec![event(1)]))
        .await
        .unwrap();
    assert_eq!(
        store.load(&run).await.unwrap().unwrap().record,
        nested(MAX_JSON_DEPTH)
    );
    let too_deep_record = commit(&run, 1, nested(MAX_JSON_DEPTH + 1), vec![event(2)]);
    let mut too_deep_event = commit(&run, 1, json!({}), vec![event(2)]);
    too_deep_event.events[0]["data"] = nested(MAX_JSON_DEPTH);
    let mut too_deep_effect = commit(&run, 1, json!({}), Vec::new());
    too_deep_effect.effects = vec![EffectRecord {
        effect: EffectId::new("run_1/0").unwrap(),
        revision: 0,
        action: "model".into(),
        name: Some("coder".into()),
        started: None,
        // With the effect record and its `result` object around it: one level too deep.
        result: Some(json!({"value": nested(MAX_JSON_DEPTH - 1)})),
    }];
    for wrong in [too_deep_record, too_deep_event, too_deep_effect] {
        let error = store.commit(wrong).await.unwrap_err();
        assert!(
            matches!(&error, StoreError::Rejected(message) if message.contains("deeper")),
            "{error:?}"
        );
    }
    let stored = store.load(&run).await.unwrap().unwrap();
    assert_eq!((stored.version, stored.seq), (1, 1));
}

#[tokio::test]
async fn an_unreadable_row_is_reported_not_trusted() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("broken.db");
    let store = SqliteStore::open(&path).await.unwrap();
    let run = run_id("run_1");
    store
        .create(commit(
            &run,
            0,
            json!({"status": "running"}),
            vec![event(1)],
        ))
        .await
        .unwrap();
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch("UPDATE runs SET record = '{not json'; UPDATE events SET event = '[1,';")
        .unwrap();
    for error in [
        store.load(&run).await.map(|_| ()).unwrap_err(),
        store.events(&run, 0, 10).await.map(|_| ()).unwrap_err(),
    ] {
        assert!(
            matches!(&error, StoreError::Unavailable(message) if message.contains("unreadable")),
            "{error:?}"
        );
    }
    // The head does not read the record.
    assert_eq!(store.head(&run).await.unwrap().unwrap().version, 1);
}

#[tokio::test]
async fn a_dropped_operation_still_completes() {
    let directory = TempDir::new().unwrap();
    let store = SqliteStore::open(directory.path().join("dropped.db"))
        .await
        .unwrap();
    let run = run_id("run_1");
    // Start a create and drop its future at once: the blocking task runs to its end anyway,
    // which is what the engine assumes of an unanswered commit.
    let pending = store.create(commit(&run, 0, json!({}), vec![event(1)]));
    let polled = tokio::time::timeout(Duration::ZERO, pending).await;
    drop(polled);
    let mut found = None;
    for _ in 0..200 {
        found = store.load(&run).await.unwrap();
        if found.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(found.map(|stored| stored.version), Some(1));
}
