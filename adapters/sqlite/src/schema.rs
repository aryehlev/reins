//! The file layout and its migrations.
//!
//! A store file is an SQLite database in WAL mode with five tables (see
//! `docs/reference/sqlite.md` for the columns). The table `meta` holds the schema version under the key `schema_version`,
//! and the database header's `application_id` marks the file as a Reins store. Opening a file:
//!
//! 1. for a new (empty) file, sets `PRAGMA auto_vacuum = INCREMENTAL`, so that
//!    [`Store::reclaim`](reins_core::store::Store::reclaim) can give freed pages back. SQLite takes
//!    the setting only before the database's first page is written, and switching to WAL mode
//!    writes it, so this comes first. It is a header setting, not a migration;
//! 2. switches it to WAL mode (a persistent property of the file);
//! 3. in one `BEGIN IMMEDIATE` transaction, so that processes opening one file at the same time
//!    take turns: checks that the file is empty or a Reins store, refuses a schema newer than
//!    this crate knows, and applies the migrations from the stored version up to
//!    [`SCHEMA_VERSION`].
//!
//! Both steps are tried again, with short pauses, while SQLite reports the database busy and the
//! busy timeout has not passed. That matters for the first step: when several connections switch
//! one new file to WAL mode at the same moment, SQLite answers some of them `SQLITE_BUSY` at once,
//! without calling the busy handler, because waiting there could deadlock (two connections that
//! both read the file and both need the exclusive lock to change its journal mode).
//!
//! [`MIGRATIONS`] is append-only: entry `n` turns version `n` into version `n + 1`. A release
//! that changes the layout adds an entry and never edits an existing one.

use std::path::Path;
use std::time::{Duration, Instant};

use reins_protocol::ErrorObject;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};

/// The schema version this crate writes, and the newest it can open.
pub const SCHEMA_VERSION: u32 = MIGRATIONS.len() as u32;

/// `PRAGMA application_id` of a Reins store: the bytes `REIN`.
pub(crate) const APPLICATION_ID: i64 = 0x5245_494E;

/// The migrations, in order: entry `n` turns version `n` into version `n + 1`.
const MIGRATIONS: &[&str] = &[
    // Version 1. The run record is one JSON document, the last column of its row, so that
    // `head` and `active_runs` read the small columns before it without touching the pages of a
    // large record. Columns of type INTEGER that hold a u64 hold its bits as an i64.
    "CREATE TABLE runs (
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
    CREATE TABLE events (
        run TEXT NOT NULL,
        seq INTEGER NOT NULL,
        event TEXT NOT NULL,
        PRIMARY KEY (run, seq)
    );
    CREATE TABLE effects (
        run TEXT NOT NULL,
        effect TEXT NOT NULL,
        record TEXT NOT NULL,
        PRIMARY KEY (run, effect)
    );
    CREATE TABLE artifacts (
        run TEXT NOT NULL,
        ref TEXT NOT NULL,
        descriptor TEXT NOT NULL,
        content BLOB NOT NULL,
        PRIMARY KEY (run, ref)
    );",
    // Version 2 (revision 1.4, retention). When a final run ended: its record's `ended_ms`, so
    // that `final_runs` answers from an index. Runs that had already ended get the time of the
    // migration, so they become eligible for retention one period after the upgrade, never at
    // once.
    "ALTER TABLE runs ADD COLUMN ended_ms INTEGER;
    UPDATE runs SET ended_ms = CAST(strftime('%s', 'now') AS INTEGER) * 1000 WHERE final = 1;
    CREATE INDEX runs_ended ON runs (ended_ms, run) WHERE final = 1;",
];

/// The tables of the current schema, besides `meta`.
const TABLES: &[&str] = &["runs", "events", "effects", "artifacts"];

/// Why a file could not be opened as a store.
pub(crate) fn open_error(path: &Path, reason: &str, message: impl Into<String>) -> ErrorObject {
    reins_core::error::errors::internal(format!(
        "cannot open the SQLite store {}: {}",
        path.display(),
        message.into()
    ))
    .with_data("reason", reason)
    .with_data("path", path.display().to_string())
}

/// A failure of SQLite while opening; a busy database is worth another try.
pub(crate) fn sqlite_open_error(path: &Path, error: &rusqlite::Error) -> ErrorObject {
    use rusqlite::ErrorCode;
    match error.sqlite_error_code() {
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => open_error(
            path,
            "busy",
            format!("the database stayed locked beyond the busy timeout: {error}"),
        )
        .with_retryable(true),
        Some(ErrorCode::NotADatabase) => open_error(
            path,
            "not_a_database",
            format!("the file is not an SQLite database: {error}"),
        ),
        Some(ErrorCode::DatabaseCorrupt) => open_error(
            path,
            "corrupt",
            format!("the file is damaged (truncated or overwritten): {error}"),
        ),
        _ => open_error(path, "sqlite", error.to_string()),
    }
}

/// The longest pause between two attempts to prepare a busy file.
const MAX_PAUSE: Duration = Duration::from_millis(50);

/// Whether an opening error is a busy database, which another attempt may get past.
fn is_busy(error: &ErrorObject) -> bool {
    error
        .data_member("reason")
        .is_some_and(|reason| reason == "busy")
}

/// Switch the file to WAL mode, then create or migrate its tables; while the database is busy,
/// try again until `patience` (the busy timeout) has passed. Blocks the calling thread.
pub(crate) fn prepare(
    connection: &mut Connection,
    path: &Path,
    patience: Duration,
) -> Result<(), ErrorObject> {
    let deadline = Instant::now() + patience;
    let mut pause = Duration::from_millis(1);
    loop {
        match prepare_once(connection, path) {
            Err(error) if is_busy(&error) => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(error);
                }
                std::thread::sleep(pause.min(deadline - now));
                pause = (pause * 2).min(MAX_PAUSE);
            }
            done => return done,
        }
    }
}

/// One attempt of [`prepare`]. A failed attempt changes nothing: the transaction rolls back.
fn prepare_once(connection: &mut Connection, path: &Path) -> Result<(), ErrorObject> {
    let sqlite = |error: rusqlite::Error| sqlite_open_error(path, &error);
    // A new file: incremental auto-vacuum, set before WAL mode writes the first page. On a file
    // that has pages the setting would only take effect at a `VACUUM`, so it is not issued.
    let pages: i64 = connection
        .query_row("PRAGMA page_count", [], |row| row.get(0))
        .map_err(sqlite)?;
    if pages == 0 {
        connection
            .execute_batch("PRAGMA auto_vacuum = INCREMENTAL;")
            .map_err(sqlite)?;
    }
    // Reading the mode needs no lock beyond a read; only a file that is not in WAL mode yet is
    // switched, which needs the exclusive lock.
    let mut mode: String = connection
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .map_err(sqlite)?;
    if !mode.eq_ignore_ascii_case("wal") {
        mode = connection
            .query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
            .map_err(sqlite)?;
    }
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(open_error(
            path,
            "wal_unavailable",
            format!(
                "the database cannot use WAL mode (journal mode {mode:?}): an in-memory database \
                 or a file system without shared memory cannot be shared between processes"
            ),
        ));
    }
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sqlite)?;
    let application: i64 = transaction
        .query_row("PRAGMA application_id", [], |row| row.get(0))
        .map_err(sqlite)?;
    let tables: Vec<String> = {
        let mut statement = transaction
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\'")
            .map_err(sqlite)?;
        let names = statement
            .query_map([], |row| row.get(0))
            .map_err(sqlite)?
            .collect::<Result<Vec<String>, _>>()
            .map_err(sqlite)?;
        names
    };
    let foreign = || {
        open_error(
            path,
            "not_a_reins_store",
            "the database holds tables of another application",
        )
    };
    let found = if tables.is_empty() {
        if application != 0 && application != APPLICATION_ID {
            return Err(foreign());
        }
        transaction
            .execute_batch(&format!(
                "PRAGMA application_id = {APPLICATION_ID};
                 CREATE TABLE meta (key TEXT PRIMARY KEY NOT NULL, value TEXT NOT NULL);"
            ))
            .map_err(sqlite)?;
        0
    } else {
        if application != APPLICATION_ID || !tables.iter().any(|name| name == "meta") {
            return Err(foreign());
        }
        let stored: Option<String> = transaction
            .query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(sqlite)?;
        match stored.as_deref().map(str::parse::<u32>) {
            Some(Ok(version)) => version,
            _ => {
                return Err(open_error(
                    path,
                    "schema_unreadable",
                    format!("the schema version {stored:?} in the table meta is not a number"),
                ))
            }
        }
    };
    if found > SCHEMA_VERSION {
        return Err(open_error(
            path,
            "schema_too_new",
            format!(
                "the file has schema version {found}, newer than version {SCHEMA_VERSION} that \
                 reins-sqlite {} reads; open it with a newer release",
                env!("CARGO_PKG_VERSION")
            ),
        )
        .with_data("found", found)
        .with_data("supported", SCHEMA_VERSION));
    }
    if found == SCHEMA_VERSION {
        let missing: Vec<&str> = TABLES
            .iter()
            .copied()
            .filter(|table| !tables.iter().any(|name| name == table))
            .collect();
        if !missing.is_empty() {
            return Err(open_error(
                path,
                "schema_incomplete",
                format!(
                    "the file has schema version {found} but lacks the tables {}",
                    missing.join(", ")
                ),
            ));
        }
    }
    for (version, migration) in MIGRATIONS.iter().enumerate().skip(found as usize) {
        transaction.execute_batch(migration).map_err(sqlite)?;
        transaction
            .execute(
                "INSERT INTO meta (key, value) VALUES ('schema_version', ?1)
                 ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                [(version + 1).to_string()],
            )
            .map_err(sqlite)?;
    }
    transaction.commit().map_err(sqlite)?;
    Ok(())
}

/// The schema version stored in a file, for tests and inspection.
pub(crate) fn stored_version(connection: &Connection) -> rusqlite::Result<Option<u32>> {
    let stored: Option<String> = connection
        .query_row(
            "SELECT value FROM meta WHERE key = 'schema_version'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    Ok(stored.and_then(|text| text.parse().ok()))
}
