//! `SqliteStore` against the store conformance suite of `reins-core`, and what only a file-backed
//! store has: reopening, the schema version, foreign and newer files, a lock held beyond the busy
//! timeout, unreadable rows, documents too deep to read back, and retention (revision 1.4):
//! migration 2, an atomic `delete_run`, `reclaim` and `compact`.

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
    assert_eq!(store.schema_version().await.unwrap(), SCHEMA_VERSION);
    assert_eq!(SCHEMA_VERSION, 2, "migration 2 (ended_ms) is the newest");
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

// ------------------------------------------------------------------------------------- retention

/// The schema of version 1, as releases before revision 1.4 created it: no `ended_ms`, and no
/// `auto_vacuum`.
const VERSION_1: &str = "
    PRAGMA journal_mode = WAL;
    PRAGMA application_id = 1380272462;
    CREATE TABLE meta (key TEXT PRIMARY KEY NOT NULL, value TEXT NOT NULL);
    CREATE TABLE runs (
        run TEXT PRIMARY KEY NOT NULL,
        version INTEGER NOT NULL,
        seq INTEGER NOT NULL,
        status TEXT,
        final INTEGER NOT NULL,
        lease_owner TEXT,
        lease_expires_ms INTEGER,
        record TEXT NOT NULL
    );
    CREATE INDEX runs_active ON runs (run) WHERE final = 0;
    CREATE TABLE events (run TEXT NOT NULL, seq INTEGER NOT NULL, event TEXT NOT NULL, PRIMARY KEY (run, seq));
    CREATE TABLE effects (run TEXT NOT NULL, effect TEXT NOT NULL, record TEXT NOT NULL, PRIMARY KEY (run, effect));
    CREATE TABLE artifacts (run TEXT NOT NULL, ref TEXT NOT NULL, descriptor TEXT NOT NULL, content BLOB NOT NULL, PRIMARY KEY (run, ref));
    INSERT INTO meta (key, value) VALUES ('schema_version', '1');";

/// A version-1 file at `path` with a completed run (`old_done`) and a running one
/// (`old_running`).
fn version_1_file(path: &std::path::Path) {
    let connection = rusqlite::Connection::open(path).unwrap();
    connection.execute_batch(VERSION_1).unwrap();
    connection
        .execute_batch(
            r#"INSERT INTO runs VALUES ('old_done', 1, 0, 'completed', 1, NULL, NULL, '{"status":"completed"}');
               INSERT INTO runs VALUES ('old_running', 1, 0, 'running', 0, NULL, NULL, '{"status":"running"}');"#,
        )
        .unwrap();
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn ended_ms_column(path: &std::path::Path, run: &str) -> Option<i64> {
    rusqlite::Connection::open(path)
        .unwrap()
        .query_row("SELECT ended_ms FROM runs WHERE run = ?1", [run], |row| {
            row.get(0)
        })
        .unwrap()
}

#[tokio::test]
async fn migration_2_backfills_ended_ms_for_final_runs() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("v1.db");
    version_1_file(&path);
    let before = now_ms();
    let store = SqliteStore::open(&path).await.unwrap();
    let after = now_ms();
    assert_eq!(store.schema_version().await.unwrap(), 2);
    // The run that had ended gets the time of the migration (whole seconds), the running one
    // nothing.
    let backfilled = ended_ms_column(&path, "old_done").unwrap() as u64;
    assert!(
        backfilled + 1_000 > before && backfilled <= after,
        "{before} <= {backfilled} <= {after}"
    );
    assert_eq!(ended_ms_column(&path, "old_running"), None);
    // Eligible one retention period after the upgrade, never at once.
    assert_eq!(
        store.final_runs(u64::MAX, None, 10).await.unwrap().runs,
        vec![run_id("old_done")]
    );
    assert!(store
        .final_runs(before.saturating_sub(1_000), None, 10)
        .await
        .unwrap()
        .runs
        .is_empty());
    // A run that ends after the upgrade has its own end time from its record.
    store
        .commit(commit(
            &run_id("old_running"),
            1,
            json!({"status": "failed", "ended_ms": 7}),
            Vec::new(),
        ))
        .await
        .unwrap();
    assert_eq!(ended_ms_column(&path, "old_running"), Some(7));
    assert_eq!(
        store.final_runs(8, None, 10).await.unwrap().runs,
        vec![run_id("old_running")]
    );
    // The index answers the query.
    let plan: String = rusqlite::Connection::open(&path)
        .unwrap()
        .query_row(
            "EXPLAIN QUERY PLAN SELECT run FROM runs WHERE final = 1 AND ended_ms <= 5 AND run > '' ORDER BY run LIMIT 3",
            [],
            |row| row.get(3),
        )
        .unwrap();
    assert!(plan.contains("runs_ended"), "{plan}");
}

/// A final run with three events, an effect record and an artifact of `size` bytes.
async fn final_run(store: &SqliteStore, name: &str, size: usize) {
    let run = run_id(name);
    let mut first = commit(&run, 0, json!({"status": "running"}), Vec::new());
    first.events = (1..=3)
        .map(|seq| json!({"type": "custom", "run": name, "seq": seq, "name": "x"}))
        .collect();
    first.effects = vec![EffectRecord {
        effect: EffectId::new(format!("{name}/0")).unwrap(),
        revision: 0,
        action: "tool".into(),
        name: Some("t".into()),
        started: None,
        result: Some(json!({"value": 1})),
    }];
    first.artifacts = vec![ArtifactRecord::new(
        reins_protocol::common::ArtifactKind::Log,
        None,
        (0..size)
            .map(|index| (index * 7 + name.len()) as u8)
            .collect(),
    )];
    store.create(first).await.unwrap();
    store
        .commit(commit(
            &run,
            1,
            json!({"status": "completed", "ended_ms": 10}),
            Vec::new(),
        ))
        .await
        .unwrap();
}

/// The size of the file after the write-ahead log was written back and truncated.
fn checkpointed_size(path: &std::path::Path) -> u64 {
    rusqlite::Connection::open(path)
        .unwrap()
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
        .unwrap();
    std::fs::metadata(path).unwrap().len()
}

#[tokio::test]
async fn new_files_use_incremental_auto_vacuum() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("new.db");
    let store = SqliteStore::open(&path).await.unwrap();
    assert_eq!(store.vacuum_state().await.unwrap(), (2, 0));
    let mode: i64 = rusqlite::Connection::open(&path)
        .unwrap()
        .query_row("PRAGMA auto_vacuum", [], |row| row.get(0))
        .unwrap();
    assert_eq!(mode, 2, "INCREMENTAL in the file's header");
    // Reopening keeps it, and so do several handles racing to create a file.
    drop(store);
    let store = SqliteStore::open(&path).await.unwrap();
    assert_eq!(store.vacuum_state().await.unwrap().0, 2);
}

#[tokio::test]
async fn journal_size_limit_bounds_the_wal_of_every_connection() {
    let directory = TempDir::new().unwrap();
    let store = SqliteStore::open(directory.path().join("wal.db"))
        .await
        .unwrap();
    assert_eq!(
        store.journal_size_limits().await.unwrap(),
        [reins_sqlite::JOURNAL_SIZE_LIMIT; 2]
    );
    assert_eq!(reins_sqlite::JOURNAL_SIZE_LIMIT, 64 * 1024 * 1024);
}

#[tokio::test]
async fn reclaim_shrinks_the_file_after_delete_run() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("reclaim.db");
    let store = SqliteStore::open(&path).await.unwrap();
    for index in 0..200 {
        final_run(&store, &format!("run_{index:03}"), 64 * 1024).await;
    }
    final_run(&store, "run_kept", 1024).await;
    let full = checkpointed_size(&path);
    assert!(full > 200 * 64 * 1024, "{full}");
    for index in 0..200 {
        store
            .delete_run(&run_id(&format!("run_{index:03}")))
            .await
            .unwrap();
    }
    let (_, free) = store.vacuum_state().await.unwrap();
    assert!(
        free > 3_000,
        "the deleted pages are on the free list: {free}"
    );
    // Bounded work: at most the pages asked for.
    assert_eq!(store.reclaim(0).await.unwrap().pages, 0);
    assert_eq!(store.reclaim(100).await.unwrap().pages, 100);
    let rest = store.reclaim(1_000_000).await.unwrap().pages;
    assert_eq!(rest as i64, free - 100);
    assert_eq!(store.vacuum_state().await.unwrap().1, 0);
    assert_eq!(
        store.reclaim(1_000_000).await.unwrap().pages,
        0,
        "nothing left"
    );
    let shrunk = checkpointed_size(&path);
    assert!(shrunk * 3 < full, "{shrunk} is not under a third of {full}");
    // Nothing else changed.
    assert_eq!(store.runs().await.unwrap(), vec![run_id("run_kept")]);
    assert_eq!(
        store
            .events(&run_id("run_kept"), 0, 10)
            .await
            .unwrap()
            .len(),
        3
    );
}

/// A read that began before the pages were given back, in this process or another one, keeps the
/// checkpoint after it from shrinking the file. It is repeated once the read has ended.
#[tokio::test]
async fn reclaim_shrinks_the_file_although_a_read_is_in_its_way() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("read.db");
    let store = SqliteStore::open(&path).await.unwrap();
    for index in 0..50 {
        final_run(&store, &format!("run_{index:02}"), 64 * 1024).await;
    }
    let full = checkpointed_size(&path);
    for index in 0..50 {
        let run = run_id(&format!("run_{index:02}"));
        store.delete_run(&run).await.unwrap();
    }
    let reader = rusqlite::Connection::open(&path).unwrap();
    reader.execute_batch("BEGIN").unwrap();
    let read = "SELECT count(*) FROM runs";
    let runs: i64 = reader.query_row(read, [], |row| row.get(0)).unwrap();
    assert_eq!(runs, 0);
    let reclaiming = tokio::spawn({
        let store = store.clone();
        async move { store.reclaim(1_000_000).await }
    });
    while store.vacuum_state().await.unwrap().1 > 0 {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    // Given back, and the first checkpoint has met the read.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    reader.execute_batch("COMMIT").unwrap();
    assert!(reclaiming.await.unwrap().unwrap().pages > 0);
    let shrunk = std::fs::metadata(&path).unwrap().len();
    assert!(shrunk * 3 < full, "{shrunk} is not under a third of {full}");
}

#[tokio::test]
async fn reclaim_on_an_old_file_is_a_no_op() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("old.db");
    version_1_file(&path);
    let store = SqliteStore::open(&path).await.unwrap();
    for index in 0..20 {
        final_run(&store, &format!("run_{index:02}"), 16 * 1024).await;
    }
    for index in 0..20 {
        store
            .delete_run(&run_id(&format!("run_{index:02}")))
            .await
            .unwrap();
    }
    let (mode, free) = store.vacuum_state().await.unwrap();
    assert_eq!(mode, 0, "a version-1 file keeps auto_vacuum NONE");
    assert!(free > 0);
    assert_eq!(store.reclaim(1_000_000).await.unwrap().pages, 0);
    assert_eq!(store.vacuum_state().await.unwrap(), (0, free));
}

/// Everything a run holds, as read through the store.
async fn contents(store: &SqliteStore) -> Vec<Value> {
    let mut all = Vec::new();
    for run in store.runs().await.unwrap() {
        let stored = store.load(&run).await.unwrap().unwrap();
        let events = store.events(&run, 0, usize::MAX).await.unwrap();
        let effects = store.effects(&run).await.unwrap();
        let artifacts: Vec<_> = rusqlite::Connection::open(store.path())
            .unwrap()
            .prepare("SELECT ref FROM artifacts WHERE run = ?1 ORDER BY ref")
            .unwrap()
            .query_map([run.as_str()], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let mut contents = Vec::new();
        for reference in artifacts {
            let artifact = store.artifact(&run, &reference).await.unwrap().unwrap();
            contents.push(json!([reference, artifact.content]));
        }
        all.push(json!({
            "run": run.as_str(),
            "version": stored.version,
            "seq": stored.seq,
            "lease": stored.lease.map(|lease| json!([lease.owner, lease.expires_at_ms])),
            "record": stored.record,
            "events": events,
            "effects": serde_json::to_value(effects).unwrap(),
            "artifacts": contents,
        }));
    }
    all
}

#[tokio::test]
async fn compact_converts_an_old_file_and_keeps_every_run() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("old.db");
    version_1_file(&path);
    let before = {
        let store = SqliteStore::open(&path).await.unwrap();
        for index in 0..40 {
            final_run(&store, &format!("run_{index:02}"), 32 * 1024).await;
        }
        for index in 0..30 {
            store
                .delete_run(&run_id(&format!("run_{index:02}")))
                .await
                .unwrap();
        }
        assert_eq!(store.vacuum_state().await.unwrap().0, 0);
        contents(&store).await
    };
    assert_eq!(before.len(), 12, "10 final runs and the two old ones");
    let report = SqliteStore::compact(&path, SqliteOptions::default())
        .await
        .unwrap();
    assert!(
        report.bytes_after * 2 < report.bytes_before,
        "{report:?}: the space of the deleted runs is given back"
    );
    assert_eq!(std::fs::metadata(&path).unwrap().len(), report.bytes_after);
    let store = SqliteStore::open(&path).await.unwrap();
    assert_eq!(
        contents(&store).await,
        before,
        "every run is kept as it was"
    );
    assert_eq!(store.vacuum_state().await.unwrap(), (2, 0), "converted");
    // From now on deletions are reclaimed.
    for index in 30..40 {
        store
            .delete_run(&run_id(&format!("run_{index:02}")))
            .await
            .unwrap();
    }
    assert!(store.reclaim(1_000_000).await.unwrap().pages > 0);
    // Compacting a new file works too, and twice in a row changes nothing more.
    drop(store);
    let again = SqliteStore::compact(&path, SqliteOptions::default())
        .await
        .unwrap();
    let third = SqliteStore::compact(&path, SqliteOptions::default())
        .await
        .unwrap();
    assert_eq!(third.bytes_before, again.bytes_after);
    assert_eq!(third.bytes_after, again.bytes_after);
}

#[tokio::test]
async fn compact_refuses_while_an_owner_lock_is_held() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("busy.db");
    let store = SqliteStore::open(&path).await.unwrap();
    let mut first = commit(
        &run_id("run_1"),
        0,
        json!({"status": "running"}),
        Vec::new(),
    );
    first.lease = LeaseChange::Hold { until_ms: u64::MAX };
    store.create(first).await.unwrap();
    let error = SqliteStore::compact(&path, SqliteOptions::default())
        .await
        .unwrap_err();
    assert_eq!(error.code.as_str(), "internal");
    assert_eq!(reason(&error), "in_use");
    assert!(
        error.message.contains("a runtime is using the store"),
        "{}",
        error.message
    );
    // Once the store is closed (its process ended), compaction goes ahead and keeps the run and
    // its lease.
    drop(store);
    SqliteStore::compact(&path, SqliteOptions::default())
        .await
        .unwrap();
    let store = SqliteStore::open(&path).await.unwrap();
    assert_eq!(
        store
            .load(&run_id("run_1"))
            .await
            .unwrap()
            .unwrap()
            .lease
            .unwrap()
            .owner,
        "engine_a"
    );
}

#[tokio::test]
async fn a_failed_delete_changes_nothing() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("delete.db");
    let store = SqliteStore::open(&path).await.unwrap();
    final_run(&store, "run_doomed", 100).await;
    let before = contents(&store).await;
    // The deletion fails midway, after the events and effect records, at the artifacts.
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER refuse BEFORE DELETE ON artifacts BEGIN SELECT RAISE(ABORT, 'x'); END;",
        )
        .unwrap();
    let error = store.delete_run(&run_id("run_doomed")).await.unwrap_err();
    assert!(matches!(error, StoreError::Unavailable(_)), "{error:?}");
    assert_eq!(contents(&store).await, before, "all rows or none");
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch("DROP TRIGGER refuse;")
        .unwrap();
    store.delete_run(&run_id("run_doomed")).await.unwrap();
    assert!(contents(&store).await.is_empty());
}

/// Child runs (revision 1.4) on a file: a parent that spawns two children and joins them. After
/// reopening the file, the parent's record still holds its children, what they used and the
/// phase it ended in, and each child's record still names its parent.
#[tokio::test]
async fn a_spawn_and_its_join_survive_reopening_the_file() {
    use reins_core::controller::{DecideCall, Decision, FnController};
    use reins_core::engine::Engine;
    use reins_core::record::{ChildState, RunRecord};
    use reins_protocol::capability::CapabilitySet;
    use reins_protocol::controller::{Action, ControllerEvent};
    use reins_protocol::host::{StartParams, Task};

    fn action(value: Value) -> Action {
        serde_json::from_value(value).unwrap()
    }
    let planner = FnController::new(|call: DecideCall| {
        let next = match &call.event {
            ControllerEvent::Start => json!({"type": "spawn", "children": [
                {"key": "a", "controller": "echo", "input": 1},
                {"key": "b", "controller": "echo", "input": 2}
            ]}),
            ControllerEvent::Spawn { .. } => json!({"type": "join"}),
            ControllerEvent::Join { result } => {
                let joined = serde_json::to_value(result.as_ref().unwrap()).unwrap();
                json!({"type": "finish", "output": joined})
            }
            other => panic!("unexpected event {other:?}"),
        };
        Ok(Decision::new(call.state.clone(), action(next)))
    })
    .with_capabilities(CapabilitySet::all());
    let echo = FnController::new(|call: DecideCall| {
        Ok(Decision::new(
            call.state.clone(),
            action(json!({"type": "finish", "output": {"echo": call.input}})),
        ))
    });

    let directory = TempDir::new().unwrap();
    let path = directory.path().join("family.db");
    let parent = run_id("family");
    {
        let store: Arc<dyn Store> = Arc::new(SqliteStore::open(&path).await.unwrap());
        let engine = Engine::builder()
            .store(store.clone())
            .watch_ms(5)
            .controller("planner", Arc::new(planner))
            .controller("echo", Arc::new(echo))
            .build()
            .unwrap();
        let config = serde_json::from_value(json!({
            "version": 1, "controller": {"kind": "builtin", "name": "planner"},
            "budget": {"max_steps": 20}
        }))
        .unwrap();
        engine
            .start(StartParams {
                task: Task::new(json!({})),
                config,
                run: Some(parent.clone()),
            })
            .await
            .unwrap();
        let mut started = 0;
        for _ in 0..400 {
            let events = store.events(&parent, 0, 100).await.unwrap();
            started = events
                .iter()
                .filter(|event| event["type"] == "child.started")
                .count();
            if started == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(started, 2);
        for key in ["a", "b"] {
            engine
                .resume(&run_id(&format!("family/0/{key}")))
                .await
                .unwrap();
        }
        let mut status = RunStatus::Running;
        for _ in 0..400 {
            status = engine.result(&parent, Some(50)).await.unwrap().status;
            if status.is_final() {
                break;
            }
        }
        assert_eq!(status, RunStatus::Completed);
    }

    let store = SqliteStore::open(&path).await.unwrap();
    let stored = store.load(&parent).await.unwrap().unwrap();
    let record: RunRecord = serde_json::from_value(stored.record).unwrap();
    assert!(record.parent.is_none());
    let children: Vec<(&str, ChildState)> = record
        .children
        .iter()
        .map(|child| (child.run.as_str(), child.state))
        .collect();
    assert_eq!(
        children,
        [
            ("family/0/a", ChildState::Joined),
            ("family/0/b", ChildState::Joined)
        ]
    );
    assert_eq!(record.child_usage.steps, 2);
    assert_eq!(record.usage.steps, 3 + 2);
    assert_eq!(
        record.result.as_ref().unwrap().output.as_ref().unwrap()["children"][1]["output"],
        json!({"echo": 2})
    );
    for key in ["a", "b"] {
        let child = run_id(&format!("family/0/{key}"));
        let stored = store.load(&child).await.unwrap().unwrap();
        let record: RunRecord = serde_json::from_value(stored.record).unwrap();
        let link = record.parent.unwrap();
        assert_eq!(
            (link.run.as_str(), link.key.as_str(), link.depth),
            ("family", key, 1)
        );
        assert_eq!(record.config.budget.unwrap().max_steps, Some(5));
    }
    let events = store.events(&parent, 0, 100).await.unwrap();
    let types: Vec<&str> = events
        .iter()
        .map(|event| event["type"].as_str().unwrap())
        .collect();
    assert_eq!(
        types,
        [
            "run.started",
            "step.decided",
            "child.started",
            "child.started",
            "step.decided",
            "child.finished",
            "child.finished",
            "step.decided",
            "run.completed"
        ]
    );
}
