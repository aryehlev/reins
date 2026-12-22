//! A durable [`Store`] on SQLite: the runs of a Reins engine in one file that several processes
//! open at the same time.
//!
//! [`SqliteStore`] implements the store contract of `reins-core` with the same semantics as
//! [`MemoryStore`](reins_core::store::MemoryStore): every [`Commit`] is one transaction under a
//! compare-and-swap on the run's version, the event log has contiguous `seq` numbers, an effect
//! has at most one result, artifacts are content-addressed, and the ownership lease keeps every
//! engine but its owner out of a run until it expires. A run written by one process is continued
//! by another: that is what `resume` and recovery after a crash need.
//!
//! ```no_run
//! # async fn example() -> Result<(), reins_protocol::ErrorObject> {
//! use std::sync::Arc;
//! use reins_core::engine::Engine;
//! use reins_sqlite::SqliteStore;
//!
//! let store = SqliteStore::open("/var/lib/my-harness/runs.db").await?;
//! let engine = Engine::builder().store(Arc::new(store)).build()?;
//! # let _ = engine;
//! # Ok(())
//! # }
//! ```
//!
//! # How it works
//!
//! * The file is in WAL mode: readers never wait for the writer, and one writer at a time
//!   commits. Every write is one `BEGIN IMMEDIATE` transaction, so two processes never both read
//!   a version and then both write; the second waits up to the busy timeout for the first.
//! * Each handle has one writer connection and a small pool of reader connections. The trait is
//!   asynchronous and SQLite is not: every operation runs on Tokio's blocking pool
//!   ([`tokio::task::spawn_blocking`]), never on the async threads. A store must therefore be
//!   used inside a Tokio runtime.
//! * An operation whose future is dropped still runs to its end on the blocking pool; like a
//!   crash after a commit, the engine finds out by reading the run again.
//! * With [`Durability::Full`] (the default) a commit has reached stable storage when it
//!   returns.
//! * Owner locks (below): a lease whose owner is proven to have ended is taken over at once
//!   instead of when it expires.
//! * Retention (revision 1.4): [`Store::final_runs`] answers from an index of end times,
//!   [`Store::delete_run`] deletes a final run in one transaction, and [`Store::reclaim`] gives
//!   the pages deleted runs left free back to the file system (new files use
//!   `auto_vacuum = INCREMENTAL`; [`SqliteStore::compact`] converts older ones).
//! * A file on a network or FUSE file system is refused unless
//!   [`SqliteOptions::allow_network_filesystem`] is set ([`fs`]).
//!
//! # Owner locks
//!
//! Before a store writes the first lease of an owner, it locks the file
//! `<canonical database path>.owners/<owner>.lock` and keeps it locked while the store exists.
//! When another store finds a lease of that owner and can take that lock, the owner's process
//! has ended (or its store was dropped), and the lease counts as expired. Only owners named with
//! 1 to 64 characters of `a-z`, `0-9`, `_` and `-` get a file (the engine's owners do); the
//! leases of other owners are honoured until they expire.
//!
//! `docs/reference/sqlite.md` of the repository describes the file layout, the concurrency and
//! durability guarantees and the limits.

pub mod fs;
mod owners;
mod schema;

/// The examples of the README.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use reins_core::store::{
    record_ended_ms, record_status, ArtifactRecord, Commit, EffectRecord, FinalRuns, Lease,
    LeaseChange, Reclaimed, RunHead, Store, StoreError, StoredRun,
};
use reins_protocol::common::{ArtifactRef, RunStatus};
use reins_protocol::ident::{EffectId, RunId};
use reins_protocol::ErrorObject;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde::de::DeserializeOwned;
use serde_json::Value;

pub use fs::FsKind;
pub use schema::SCHEMA_VERSION;

use crate::fs::FilesystemProbe;
use crate::owners::{Liveness, Owners};

/// `PRAGMA journal_size_limit` of every connection: after a checkpoint resets the write-ahead log,
/// the file is truncated to at most this many bytes (64 MiB).
pub const JOURNAL_SIZE_LIMIT: i64 = 64 * 1024 * 1024;

/// How often `reclaim` tries the checkpoint that shrinks the file, and the pause after each try.
const CHECKPOINT_TRIES: u32 = 80;
const CHECKPOINT_PAUSE: Duration = Duration::from_millis(25);

/// How many levels of nested arrays and objects a stored JSON document may have. A protocol
/// message nests up to 128 levels ([`reins_protocol::codec::MAX_NESTING_DEPTH`]), and a record
/// nests what a message carried a few levels deeper (a tool's value sits three levels down), so
/// the limit leaves 32 levels of room above the protocol's. A commit
/// with a deeper record, event or effect result is rejected rather than stored; reading measures a
/// document before it parses it, so a file holding a deeper one never makes the reader recurse
/// further.
pub const MAX_JSON_DEPTH: usize = reins_protocol::codec::MAX_NESTING_DEPTH + 32;

/// What a returned commit survives.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Durability {
    /// `PRAGMA synchronous = FULL`: the write-ahead log is flushed to stable storage (`fsync`)
    /// before a commit returns. A commit that returned survives a crash of the process, of the
    /// operating system and a power cut, as far as the disk honours flushes. On macOS, where
    /// `fsync` leaves data in the drive's cache, `PRAGMA fullfsync` and `checkpoint_fullfsync`
    /// make the flushes `F_FULLFSYNC`.
    #[default]
    Full,
    /// `PRAGMA synchronous = NORMAL`: a commit that returned survives a crash of the process; a
    /// crash of the operating system or a power cut may lose the last commits (the file stays
    /// consistent). Faster, but a started mark lost this way lets a recovery execute a
    /// non-idempotent tool again.
    Normal,
}

/// Settings of a [`SqliteStore`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SqliteOptions {
    /// What a returned commit survives. Default [`Durability::Full`].
    pub durability: Durability,
    /// How long an operation waits for a lock another connection holds before it fails with
    /// [`StoreError::Unavailable`]. Default 5 seconds.
    pub busy_timeout: Duration,
    /// How many idle reader connections a handle keeps. Default 4.
    pub max_idle_readers: usize,
    /// Open a file on a network or FUSE file system (NFS, SMB, sshfs, a Windows share) instead
    /// of refusing it. Default `false`. SQLite's locks and its WAL index are unsafe on such file
    /// systems when more than one host opens the file; set this only if exactly one host ever
    /// opens it and its locks are known to work. It never makes sharing a store between machines
    /// safe.
    pub allow_network_filesystem: bool,
    /// How the file system of the store's directory is told. For tests.
    #[doc(hidden)]
    pub filesystem_probe: FilesystemProbe,
}

impl Default for SqliteOptions {
    fn default() -> Self {
        Self {
            durability: Durability::Full,
            busy_timeout: Duration::from_secs(5),
            max_idle_readers: 4,
            allow_network_filesystem: false,
            filesystem_probe: FilesystemProbe::default(),
        }
    }
}

impl SqliteOptions {
    /// The same settings with another durability.
    pub fn with_durability(mut self, durability: Durability) -> Self {
        self.durability = durability;
        self
    }

    /// The same settings with another busy timeout.
    pub fn with_busy_timeout(mut self, busy_timeout: Duration) -> Self {
        self.busy_timeout = busy_timeout;
        self
    }

    /// The same settings with another number of idle reader connections.
    pub fn with_max_idle_readers(mut self, max_idle_readers: usize) -> Self {
        self.max_idle_readers = max_idle_readers;
        self
    }

    /// The same settings, allowing (or refusing) a file on a network file system; see
    /// [`allow_network_filesystem`](Self::allow_network_filesystem).
    pub fn with_allow_network_filesystem(mut self, allow: bool) -> Self {
        self.allow_network_filesystem = allow;
        self
    }

    /// The same settings with another way to tell the file system of a directory. For tests,
    /// which cannot mount a network file system.
    #[doc(hidden)]
    pub fn with_filesystem_probe(mut self, probe: fn(&Path) -> FsKind) -> Self {
        self.filesystem_probe = FilesystemProbe(probe);
        self
    }
}

/// What [`SqliteStore::compact`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct CompactReport {
    /// The size of the database before, in bytes (pages times page size, without the
    /// write-ahead log).
    pub bytes_before: u64,
    /// The size after.
    pub bytes_after: u64,
}

/// A [`Store`] in an SQLite file. Clones share the connections; handles opened separately on
/// one file (in one process or in several) share the data. See the crate documentation.
#[derive(Clone)]
pub struct SqliteStore {
    inner: Arc<Inner>,
}

struct Inner {
    path: PathBuf,
    options: SqliteOptions,
    writer: Mutex<Connection>,
    readers: Mutex<Vec<Connection>>,
    owners: Owners,
}

impl Drop for Inner {
    /// The store closes: its owner locks are given up. A lock file whose owner still holds a
    /// lease of an active run stays, so that the next store takes that lease over at once.
    fn drop(&mut self) {
        let writer = self
            .writer
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        self.owners.close(|owner| holds_active_lease(writer, owner));
    }
}

/// Whether `owner` holds the lease of a run that is not final (an error counts as yes, which
/// keeps the owner's lock file).
fn holds_active_lease(connection: &Connection, owner: &str) -> bool {
    connection
        .prepare_cached("SELECT 1 FROM runs WHERE final = 0 AND lease_owner = ?1 LIMIT 1")
        .and_then(|mut statement| statement.query_row([owner], |_| Ok(())).optional())
        .map(|found| found.is_some())
        .unwrap_or(true)
}

impl std::fmt::Debug for SqliteStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SqliteStore")
            .field("path", &self.inner.path)
            .field("options", &self.inner.options)
            .finish()
    }
}

impl SqliteStore {
    /// Open the store in the file at `path` with the default [`SqliteOptions`], creating the file
    /// if it does not exist (its directory must exist).
    ///
    /// Fails with `internal` and `data.reason`: `schema_too_new` (written by a newer release;
    /// `data.found`, `data.supported`), `not_a_reins_store` (an SQLite database of another
    /// application), `schema_incomplete` (a store of this version that lacks tables),
    /// `schema_unreadable` (the stored schema version is missing or not a number),
    /// `not_a_database`, `corrupt` (a damaged file), `wal_unavailable` (an in-memory database, or a
    /// file system without the shared memory WAL needs), `busy` (locked beyond the busy timeout;
    /// retryable), `network_filesystem` (the file's directory is on a network or FUSE file system;
    /// `data.filesystem` names it; see [`SqliteOptions::allow_network_filesystem`]) or `sqlite`
    /// (anything else SQLite reports). `data.path` names the file.
    pub fn open(
        path: impl AsRef<Path>,
    ) -> impl Future<Output = Result<SqliteStore, ErrorObject>> + Send + 'static {
        Self::open_with(path, SqliteOptions::default())
    }

    /// [`open`](Self::open) with explicit settings.
    pub fn open_with(
        path: impl AsRef<Path>,
        options: SqliteOptions,
    ) -> impl Future<Output = Result<SqliteStore, ErrorObject>> + Send + 'static {
        let path = path.as_ref().to_path_buf();
        async move {
            let task_path = path.clone();
            match tokio::task::spawn_blocking(move || Self::open_blocking(task_path, options)).await
            {
                Ok(result) => result,
                Err(error) => Err(schema::open_error(
                    &path,
                    "sqlite",
                    format!("the opening task failed: {error}"),
                )),
            }
        }
    }

    fn open_blocking(path: PathBuf, options: SqliteOptions) -> Result<SqliteStore, ErrorObject> {
        // Before anything is created: a refused file is not created. The directory is the one of
        // the file SQLite opens, after the symbolic links at `path` (on Windows also the one of
        // `path`).
        if !options.allow_network_filesystem {
            let network = fs::store_directories(&path)
                .iter()
                .find_map(|directory| match (options.filesystem_probe.0)(directory) {
                    FsKind::Network(name) => Some(name),
                    FsKind::Local | FsKind::Unknown => None,
                });
            if let Some(name) = network {
                return Err(schema::open_error(
                    &path,
                    "network_filesystem",
                    format!(
                        "the store file is on a network file system ({name}); SQLite's locking \
                         and WAL index are unsafe there. Use a local disk, or set \
                         allow_network_filesystem if exactly one host ever opens this file"
                    ),
                )
                .with_data("filesystem", name));
            }
        }
        let mut writer = connect(&path, &options, Role::Writer)
            .map_err(|error| schema::sqlite_open_error(&path, &error))?;
        schema::prepare(&mut writer, &path, options.busy_timeout)?;
        let owners = Owners::new(&path);
        owners.sweep(|owner| holds_active_lease(&writer, owner));
        Ok(SqliteStore {
            inner: Arc::new(Inner {
                path,
                options,
                writer: Mutex::new(writer),
                readers: Mutex::new(Vec::new()),
                owners,
            }),
        })
    }

    /// Rewrite the store file at `path` so that it gives space back to the file system: the file
    /// is converted to `auto_vacuum = INCREMENTAL` (files created before revision 1.4 lack it, so
    /// [`Store::reclaim`] cannot shrink them) and compacted with `VACUUM`. Every run, event,
    /// effect record and artifact is kept as it is.
    ///
    /// Meant to run while no runtime uses the file: it fails with `internal` and `data.reason`
    /// `in_use` when an owner lock of the file is held (a live engine holds or held a lease),
    /// and a writer that is not stopped waits for the busy timeout and then fails. The other
    /// errors are those of [`open_with`](Self::open_with); `VACUUM` is atomic, so a failed
    /// compaction leaves the file as it was.
    pub fn compact(
        path: impl AsRef<Path>,
        options: SqliteOptions,
    ) -> impl Future<Output = Result<CompactReport, ErrorObject>> + Send + 'static {
        let path = path.as_ref().to_path_buf();
        async move {
            let task_path = path.clone();
            match tokio::task::spawn_blocking(move || Self::compact_blocking(task_path, options))
                .await
            {
                Ok(result) => result,
                Err(error) => Err(schema::open_error(
                    &path,
                    "sqlite",
                    format!("the compacting task failed: {error}"),
                )),
            }
        }
    }

    fn compact_blocking(
        path: PathBuf,
        options: SqliteOptions,
    ) -> Result<CompactReport, ErrorObject> {
        let store = Self::open_blocking(path.clone(), options)?;
        if store.inner.owners.any_alive() {
            return Err(schema::open_error(
                &path,
                "in_use",
                "a runtime is using the store (an owner lock is held); stop it before compacting",
            ));
        }
        let sqlite = |error: rusqlite::Error| schema::sqlite_open_error(&path, &error);
        let writer = store
            .inner
            .writer
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let bytes_before = database_bytes(&writer).map_err(sqlite)?;
        writer
            .execute_batch("PRAGMA auto_vacuum = INCREMENTAL; VACUUM;")
            .map_err(sqlite)?;
        writer
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
            .map_err(sqlite)?;
        let bytes_after = database_bytes(&writer).map_err(sqlite)?;
        Ok(CompactReport {
            bytes_before,
            bytes_after,
        })
    }

    /// The file.
    pub fn path(&self) -> &Path {
        &self.inner.path
    }

    /// The settings.
    pub fn options(&self) -> &SqliteOptions {
        &self.inner.options
    }

    /// The schema version stored in the file (after opening, [`SCHEMA_VERSION`]).
    pub async fn schema_version(&self) -> Result<u32, StoreError> {
        self.blocking(|inner| {
            inner.read(|connection| {
                schema::stored_version(connection)
                    .map_err(database)?
                    .ok_or_else(|| StoreError::Unavailable("the schema version is missing".into()))
            })
        })
        .await
    }

    /// Every effect record of a run, in effect ID order. For tests and inspection, like
    /// [`MemoryStore::effects`](reins_core::store::MemoryStore::effects).
    pub async fn effects(&self, run: &RunId) -> Result<Vec<EffectRecord>, StoreError> {
        let run = run.clone();
        self.blocking(move |inner| {
            inner.read(|connection| {
                exists(connection, &run)?;
                let mut statement = connection
                    .prepare_cached("SELECT record FROM effects WHERE run = ?1 ORDER BY effect")
                    .map_err(database)?;
                let texts = statement
                    .query_map([run.as_str()], |row| row.get::<_, String>(0))
                    .map_err(database)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(database)?;
                texts.iter().map(|text| parse_effect(&run, text)).collect()
            })
        })
        .await
    }

    /// `PRAGMA synchronous`, `fullfsync` and `checkpoint_fullfsync` of the writer connection and
    /// of a reader connection, in that order. For tests: the values follow
    /// [`SqliteOptions::durability`].
    #[doc(hidden)]
    pub async fn durability_pragmas(&self) -> Result<[[i64; 3]; 2], StoreError> {
        fn pragmas(connection: &Connection) -> Result<[i64; 3], StoreError> {
            let mut values = [0; 3];
            for (value, name) in
                values
                    .iter_mut()
                    .zip(["synchronous", "fullfsync", "checkpoint_fullfsync"])
            {
                *value = connection
                    .query_row(&format!("PRAGMA {name}"), [], |row| row.get(0))
                    .map_err(database)?;
            }
            Ok(values)
        }
        self.blocking(|inner| {
            let writer = pragmas(&inner.writer.lock().unwrap_or_else(PoisonError::into_inner))?;
            Ok([writer, inner.read(pragmas)?])
        })
        .await
    }

    /// `PRAGMA journal_size_limit` of the writer connection and of a reader connection. For
    /// tests: both are [`JOURNAL_SIZE_LIMIT`].
    #[doc(hidden)]
    pub async fn journal_size_limits(&self) -> Result<[i64; 2], StoreError> {
        fn limit(connection: &Connection) -> Result<i64, StoreError> {
            connection
                .query_row("PRAGMA journal_size_limit", [], |row| row.get(0))
                .map_err(database)
        }
        self.blocking(|inner| {
            let writer = limit(&inner.writer.lock().unwrap_or_else(PoisonError::into_inner))?;
            Ok([writer, inner.read(limit)?])
        })
        .await
    }

    /// `PRAGMA auto_vacuum` of the file (2: incremental, which new files use) and
    /// `PRAGMA freelist_count`. For tests and inspection.
    #[doc(hidden)]
    pub async fn vacuum_state(&self) -> Result<(i64, i64), StoreError> {
        self.blocking(|inner| {
            inner.read(|connection| {
                let mode = connection
                    .query_row("PRAGMA auto_vacuum", [], |row| row.get(0))
                    .map_err(database)?;
                let free = connection
                    .query_row("PRAGMA freelist_count", [], |row| row.get(0))
                    .map_err(database)?;
                Ok((mode, free))
            })
        })
        .await
    }

    /// The owner-lock directory of the file (`<canonical path>.owners`), or `None` when owners
    /// get no lock files. For tests and inspection.
    #[doc(hidden)]
    pub fn owners_directory(&self) -> Option<&Path> {
        self.inner.owners.dir()
    }

    /// Run `work` on the blocking pool.
    async fn blocking<T, F>(&self, work: F) -> Result<T, StoreError>
    where
        T: Send + 'static,
        F: FnOnce(&Inner) -> Result<T, StoreError> + Send + 'static,
    {
        let inner = self.inner.clone();
        match tokio::task::spawn_blocking(move || work(&inner)).await {
            Ok(result) => result,
            Err(error) => Err(StoreError::Unavailable(format!(
                "the SQLite task failed: {error}"
            ))),
        }
    }
}

#[derive(Clone, Copy)]
enum Role {
    Writer,
    Reader,
}

/// The name to give SQLite for `path`. The bundled SQLite reads a name that starts with `file:` as
/// a URI (it is compiled with `SQLITE_USE_URI`), whatever the open flags say; such a relative path
/// is made to start with `./` so that it stays a path.
fn sqlite_name(path: &Path) -> std::borrow::Cow<'_, Path> {
    if path.as_os_str().as_encoded_bytes().starts_with(b"file:") {
        std::borrow::Cow::Owned(Path::new(".").join(path))
    } else {
        std::borrow::Cow::Borrowed(path)
    }
}

fn connect(path: &Path, options: &SqliteOptions, role: Role) -> rusqlite::Result<Connection> {
    // Each connection is used by one thread at a time (behind a mutex or taken out of the pool),
    // so SQLite's own mutexes are not needed. Only the writer creates the file.
    let mut flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    if matches!(role, Role::Writer) {
        flags |= OpenFlags::SQLITE_OPEN_CREATE;
    }
    let connection = Connection::open_with_flags(sqlite_name(path), flags)?;
    connection.busy_timeout(options.busy_timeout)?;
    connection.set_prepared_statement_cache_capacity(32);
    connection.execute_batch(match options.durability {
        // On macOS `fsync` leaves the data in the drive's cache; `fullfsync` makes SQLite flush
        // with `F_FULLFSYNC` instead, for commits and checkpoints. Other platforms keep the flags
        // and ignore them.
        Durability::Full => {
            "PRAGMA synchronous = FULL; PRAGMA fullfsync = ON; PRAGMA checkpoint_fullfsync = ON;"
        }
        Durability::Normal => "PRAGMA synchronous = NORMAL;",
    })?;
    connection.execute_batch(&format!(
        "PRAGMA journal_size_limit = {JOURNAL_SIZE_LIMIT};"
    ))?;
    if matches!(role, Role::Reader) {
        connection.execute_batch("PRAGMA query_only = ON;")?;
    }
    Ok(connection)
}

/// The size of the database: pages times page size.
fn database_bytes(connection: &Connection) -> rusqlite::Result<u64> {
    let pages: i64 = connection.query_row("PRAGMA page_count", [], |row| row.get(0))?;
    let size: i64 = connection.query_row("PRAGMA page_size", [], |row| row.get(0))?;
    Ok(from_sql(pages.saturating_mul(size)))
}

impl Inner {
    /// One write transaction (`BEGIN IMMEDIATE`) on the writer connection. `work` returning an
    /// error rolls everything back.
    fn write<T>(
        &self,
        work: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let mut connection = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        if !connection.is_autocommit() {
            // A transaction left open by a panic or a failed COMMIT.
            connection.execute_batch("ROLLBACK").map_err(database)?;
        }
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(database)?;
        let value = work(&transaction)?;
        transaction.commit().map_err(database)?;
        Ok(value)
    }

    /// Reads on a reader connection from the pool.
    fn read<T>(
        &self,
        work: impl FnOnce(&Connection) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let pooled = self.readers().pop();
        let connection = match pooled {
            Some(connection) => connection,
            None => connect(&self.path, &self.options, Role::Reader).map_err(database)?,
        };
        let result = work(&connection);
        if connection.is_autocommit() {
            let mut readers = self.readers();
            if readers.len() < self.options.max_idle_readers {
                readers.push(connection);
            }
        }
        result
    }

    /// A passive checkpoint, which waits for nobody. `false` when it could not write everything
    /// into the file, or did not shrink it: a read that began earlier needs what is there, another
    /// connection is at a checkpoint, or one committed during this one.
    fn checkpoint(&self) -> rusqlite::Result<bool> {
        let writer = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        let moved = writer.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |row| {
            let (busy, written, moved): (i64, i64, i64) = (row.get(0)?, row.get(1)?, row.get(2)?);
            Ok(busy == 0 && written == moved)
        })?;
        // After a commit of another connection during it, the checkpoint says that it wrote all it
        // knew of, but SQLite did not shrink the file.
        let bytes = database_bytes(&writer)?;
        Ok(moved && std::fs::metadata(&self.path).map_or(true, |file| file.len() <= bytes))
    }

    fn readers(&self) -> MutexGuard<'_, Vec<Connection>> {
        self.readers.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A failure of SQLite. A lock held beyond the busy timeout, like most other failures, is
/// [`StoreError::Unavailable`]: the operation may succeed later. A value larger than SQLite stores
/// (`SQLITE_TOOBIG`, about 1 GB per value) is [`StoreError::Rejected`]: the transaction is rolled
/// back, and the same commit can never succeed.
fn database(error: rusqlite::Error) -> StoreError {
    use rusqlite::ErrorCode;
    match error.sqlite_error_code() {
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => {
            StoreError::Unavailable(format!(
                "the SQLite database stayed locked by another connection beyond the busy timeout: {error}"
            ))
        }
        Some(ErrorCode::TooBig) => StoreError::Rejected(format!(
            "a value is larger than SQLite can store: {error}"
        )),
        Some(ErrorCode::DatabaseCorrupt) => StoreError::Unavailable(format!(
            "the SQLite file is damaged (truncated or overwritten): {error}"
        )),
        _ => StoreError::Unavailable(format!("SQLite failed: {error}")),
    }
}

/// Whether `content` is what `descriptor` describes: its size, and its digest when the digest is
/// a SHA-256 (the only kind this repository writes). `None` when it is; otherwise what differs.
fn mismatch(descriptor: &ArtifactRef, content: &[u8]) -> Option<String> {
    if descriptor.bytes != content.len() as u64 {
        return Some(format!(
            "it holds {} bytes, its descriptor says {}",
            content.len(),
            descriptor.bytes
        ));
    }
    let digest = descriptor.digest.as_ref()?;
    if digest.as_str().starts_with("sha256:") && reins_core::hash::digest(content) != *digest {
        return Some(format!("its content does not have the digest {digest}"));
    }
    None
}

/// Refuse to store an artifact whose descriptor does not describe its content: it could not be
/// told apart from a damaged one when it is read back.
fn check_artifact(artifact: &ArtifactRecord) -> Result<(), StoreError> {
    match mismatch(&artifact.descriptor, &artifact.content) {
        Some(problem) => Err(StoreError::Rejected(format!(
            "the artifact {} does not match its descriptor: {problem}",
            artifact.descriptor.reference
        ))),
        None => Ok(()),
    }
}

/// A column that does not hold what this crate wrote.
fn corrupt(run: &RunId, what: &str, error: impl std::fmt::Display) -> StoreError {
    StoreError::Unavailable(format!(
        "the stored {what} of the run {run} is unreadable: {error}"
    ))
}

/// A u64 in an INTEGER column: its bits as an i64, so every value round trips.
fn to_sql(value: u64) -> i64 {
    value as i64
}

fn from_sql(value: i64) -> u64 {
    value as u64
}

/// A bound in a comparison with a column of small non-negative values (`seq`, `LIMIT`).
fn bound<T: TryInto<i64>>(value: T) -> i64 {
    value.try_into().unwrap_or(i64::MAX)
}

/// Whether `value` nests deeper than `budget` levels of arrays and objects.
fn too_deep(value: &Value, budget: usize) -> bool {
    match value {
        Value::Array(items) => budget == 0 || items.iter().any(|item| too_deep(item, budget - 1)),
        Value::Object(members) => {
            budget == 0 || members.values().any(|item| too_deep(item, budget - 1))
        }
        _ => false,
    }
}

/// The JSON text of a document to store, or why it cannot be stored.
fn encode(value: &Value, what: impl FnOnce() -> String) -> Result<String, StoreError> {
    if too_deep(value, MAX_JSON_DEPTH) {
        return Err(StoreError::Rejected(format!(
            "{} nests deeper than {MAX_JSON_DEPTH} levels of arrays and objects, which the SQLite \
             store could not read back",
            what()
        )));
    }
    serde_json::to_string(value).map_err(|error| StoreError::Rejected(error.to_string()))
}

/// The deepest nesting of arrays and objects in a JSON text, counted without recursion.
fn text_depth(text: &str) -> usize {
    let (mut depth, mut deepest) = (0usize, 0usize);
    let (mut in_string, mut escaped) = (false, false);
    for byte in text.bytes() {
        if in_string {
            match byte {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'[' | b'{' => {
                depth += 1;
                deepest = deepest.max(depth);
            }
            b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    deepest
}

/// Read a stored JSON document of at most [`MAX_JSON_DEPTH`] levels. serde_json reads 127 by
/// itself; its limit is lifted only once the text is known to be no deeper than ours.
fn read<T: DeserializeOwned>(text: &str) -> Result<T, String> {
    let depth = text_depth(text);
    if depth > MAX_JSON_DEPTH {
        return Err(format!(
            "it nests {depth} levels of arrays and objects, more than {MAX_JSON_DEPTH}"
        ));
    }
    let mut deserializer = serde_json::Deserializer::from_str(text);
    deserializer.disable_recursion_limit();
    let value = T::deserialize(&mut deserializer).map_err(|error| error.to_string())?;
    deserializer.end().map_err(|error| error.to_string())?;
    Ok(value)
}

fn parse_effect(run: &RunId, text: &str) -> Result<EffectRecord, StoreError> {
    read(text).map_err(|error| corrupt(run, "effect record", error))
}

/// The columns of a run that every write reads first.
struct Current {
    version: u64,
    seq: u64,
    lease: Option<Lease>,
}

fn lease_of(owner: Option<String>, expires: Option<i64>) -> Option<Lease> {
    match (owner, expires) {
        (Some(owner), Some(expires)) => Some(Lease {
            owner,
            expires_at_ms: from_sql(expires),
        }),
        _ => None,
    }
}

fn current(connection: &Connection, run: &RunId) -> Result<Option<Current>, StoreError> {
    connection
        .prepare_cached(
            "SELECT version, seq, lease_owner, lease_expires_ms FROM runs WHERE run = ?1",
        )
        .map_err(database)?
        .query_row([run.as_str()], |row| {
            Ok(Current {
                version: from_sql(row.get(0)?),
                seq: from_sql(row.get(1)?),
                lease: lease_of(row.get(2)?, row.get(3)?),
            })
        })
        .optional()
        .map_err(database)
}

/// Fails with [`StoreError::NotFound`] unless the run exists.
fn exists(connection: &Connection, run: &RunId) -> Result<(), StoreError> {
    let found = connection
        .prepare_cached("SELECT 1 FROM runs WHERE run = ?1")
        .map_err(database)?
        .query_row([run.as_str()], |_| Ok(()))
        .optional()
        .map_err(database)?;
    found.ok_or_else(|| StoreError::NotFound(run.clone()))
}

/// The lease rule of [`MemoryStore`](reins_core::store::MemoryStore): another owner's lease
/// keeps everyone else out until it expires, unless its owner is proven to have ended (its owner
/// lock is free), which makes it expired at once (revision 1.4, section 10.3).
fn check_lease(
    lease: Option<&Lease>,
    owner: &str,
    now_ms: u64,
    owners: &Owners,
) -> Result<(), StoreError> {
    match lease {
        Some(lease) if lease.owner != owner && lease.expires_at_ms > now_ms => {
            match owners.ended(&lease.owner) {
                Liveness::Ended => Ok(()),
                Liveness::Alive | Liveness::Unknown => Err(StoreError::Owned),
            }
        }
        _ => Ok(()),
    }
}

/// Whether the stored artifact `reference` of the run has other content than `content`
/// (`None`: there is no such artifact). SQLite compares the bytes.
fn artifact_differs(
    connection: &Connection,
    run: &RunId,
    reference: &str,
    content: &[u8],
) -> Result<Option<bool>, StoreError> {
    connection
        .prepare_cached("SELECT content = ?3 FROM artifacts WHERE run = ?1 AND ref = ?2")
        .map_err(database)?
        .query_row(params![run.as_str(), reference, content], |row| {
            row.get::<_, bool>(0)
        })
        .optional()
        .map_err(database)
        .map(|same| same.map(|same| !same))
}

fn insert_artifact(
    connection: &Connection,
    run: &RunId,
    artifact: &ArtifactRecord,
) -> Result<(), StoreError> {
    let descriptor = serde_json::to_string(&artifact.descriptor)
        .map_err(|error| StoreError::Rejected(error.to_string()))?;
    connection
        .prepare_cached(
            "INSERT INTO artifacts (run, ref, descriptor, content) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (run, ref) DO NOTHING",
        )
        .map_err(database)?
        .execute(params![
            run.as_str(),
            artifact.descriptor.reference.as_str(),
            descriptor,
            artifact.content
        ])
        .map_err(database)?;
    Ok(())
}

/// Apply one commit inside a write transaction, checking everything before changing anything.
/// `create` is the first commit of a run.
fn apply(
    transaction: &rusqlite::Transaction<'_>,
    commit: Commit,
    create: bool,
    owners: &Owners,
) -> Result<u64, StoreError> {
    let run = &commit.run;
    let found = current(transaction, run)?;
    let (version, seq, lease) = if create {
        if found.is_some() {
            return Err(StoreError::RunExists(run.clone()));
        }
        if commit.expected_version != 0 {
            return Err(StoreError::VersionMismatch {
                expected: commit.expected_version,
                actual: 0,
            });
        }
        (0, 0, None)
    } else {
        let found = found.ok_or_else(|| StoreError::NotFound(run.clone()))?;
        if found.version != commit.expected_version {
            return Err(StoreError::VersionMismatch {
                expected: commit.expected_version,
                actual: found.version,
            });
        }
        if !commit.force {
            check_lease(found.lease.as_ref(), &commit.owner, commit.now_ms, owners)?;
        }
        (found.version, found.seq, found.lease)
    };

    // Check everything before changing anything: the commit is atomic.
    let mut events = Vec::with_capacity(commit.events.len());
    for (next, event) in (seq..).zip(commit.events.iter()) {
        let event_seq = event.get("seq").and_then(Value::as_u64);
        if event_seq != Some(next + 1) {
            return Err(StoreError::Rejected(format!(
                "event seq {event_seq:?} does not continue the log at {next}"
            )));
        }
        events.push((
            next + 1,
            encode(event, || format!("the event {}", next + 1))?,
        ));
    }
    let mut effects = Vec::with_capacity(commit.effects.len());
    for effect in &commit.effects {
        let known = transaction
            .prepare_cached("SELECT record FROM effects WHERE run = ?1 AND effect = ?2")
            .map_err(database)?
            .query_row(params![run.as_str(), effect.effect.as_str()], |row| {
                row.get::<_, String>(0)
            })
            .optional()
            .map_err(database)?;
        if let Some(known) = known {
            let known = parse_effect(run, &known)?;
            if known.result.is_some() && &known != effect {
                return Err(StoreError::Rejected(format!(
                    "the effect {} already has a result",
                    effect.effect
                )));
            }
        }
        let value = serde_json::to_value(effect)
            .map_err(|error| StoreError::Rejected(error.to_string()))?;
        effects.push((
            effect.effect.as_str(),
            encode(&value, || format!("the effect record {}", effect.effect))?,
        ));
    }
    for artifact in &commit.artifacts {
        check_artifact(artifact)?;
        let reference = artifact.descriptor.reference.as_str();
        if artifact_differs(transaction, run, reference, &artifact.content)? == Some(true) {
            return Err(StoreError::Rejected(format!(
                "the artifact {reference} exists with other content"
            )));
        }
    }
    let record = encode(&commit.record, || "the run record".to_owned())?;
    let status = record_status(&commit.record);
    let lease = match commit.lease {
        LeaseChange::Hold { until_ms } => Some(Lease {
            owner: commit.owner.clone(),
            expires_at_ms: until_ms,
        }),
        LeaseChange::Release => None,
        LeaseChange::Keep => lease,
    };
    let version = version + 1;
    let seq = seq + events.len() as u64;

    let status_text = status.map(RunStatus::as_str);
    let ended = status.is_some_and(RunStatus::is_final);
    // When a final run ended (revision 1.4): what `final_runs` reads, through its index.
    let ended_ms = if ended {
        record_ended_ms(&commit.record).map(bound)
    } else {
        None
    };
    let lease_owner = lease.as_ref().map(|lease| lease.owner.as_str());
    let lease_expires = lease.as_ref().map(|lease| to_sql(lease.expires_at_ms));
    let sql = if create {
        "INSERT INTO runs (run, version, seq, status, final, lease_owner, lease_expires_ms, record,
         ended_ms) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)"
    } else {
        "UPDATE runs SET version = ?2, seq = ?3, status = ?4, final = ?5, lease_owner = ?6,
         lease_expires_ms = ?7, record = ?8, ended_ms = ?9 WHERE run = ?1"
    };
    transaction
        .prepare_cached(sql)
        .map_err(database)?
        .execute(params![
            run.as_str(),
            to_sql(version),
            to_sql(seq),
            status_text,
            ended,
            lease_owner,
            lease_expires,
            record,
            ended_ms,
        ])
        .map_err(database)?;
    {
        let mut insert = transaction
            .prepare_cached("INSERT INTO events (run, seq, event) VALUES (?1, ?2, ?3)")
            .map_err(database)?;
        for (seq, event) in &events {
            insert
                .execute(params![run.as_str(), to_sql(*seq), event])
                .map_err(database)?;
        }
    }
    {
        let mut upsert = transaction
            .prepare_cached(
                "INSERT INTO effects (run, effect, record) VALUES (?1, ?2, ?3)
                 ON CONFLICT (run, effect) DO UPDATE SET record = excluded.record",
            )
            .map_err(database)?;
        for (effect, record) in &effects {
            upsert
                .execute(params![run.as_str(), effect, record])
                .map_err(database)?;
        }
    }
    for artifact in &commit.artifacts {
        insert_artifact(transaction, run, artifact)?;
    }
    Ok(version)
}

#[async_trait]
impl Store for SqliteStore {
    async fn create(&self, commit: Commit) -> Result<u64, StoreError> {
        self.blocking(move |inner| {
            if matches!(commit.lease, LeaseChange::Hold { .. }) {
                inner.owners.register(&commit.owner)?;
            }
            inner.write(|transaction| apply(transaction, commit, true, &inner.owners))
        })
        .await
    }

    async fn load(&self, run: &RunId) -> Result<Option<StoredRun>, StoreError> {
        let run = run.clone();
        self.blocking(move |inner| {
            inner.read(|connection| {
                let row = connection
                    .prepare_cached(
                        "SELECT version, seq, lease_owner, lease_expires_ms, record FROM runs
                         WHERE run = ?1",
                    )
                    .map_err(database)?
                    .query_row([run.as_str()], |row| {
                        Ok((
                            from_sql(row.get(0)?),
                            from_sql(row.get(1)?),
                            lease_of(row.get(2)?, row.get(3)?),
                            row.get::<_, String>(4)?,
                        ))
                    })
                    .optional()
                    .map_err(database)?;
                row.map(|(version, seq, lease, record)| {
                    Ok(StoredRun {
                        record: read(&record).map_err(|error| corrupt(&run, "record", error))?,
                        run: run.clone(),
                        version,
                        seq,
                        lease,
                    })
                })
                .transpose()
            })
        })
        .await
    }

    async fn head(&self, run: &RunId) -> Result<Option<RunHead>, StoreError> {
        let run = run.clone();
        self.blocking(move |inner| {
            inner.read(|connection| {
                connection
                    .prepare_cached(
                        "SELECT version, seq, status, lease_owner, lease_expires_ms FROM runs
                         WHERE run = ?1",
                    )
                    .map_err(database)?
                    .query_row([run.as_str()], |row| {
                        Ok(RunHead {
                            version: from_sql(row.get(0)?),
                            seq: from_sql(row.get(1)?),
                            status: row
                                .get::<_, Option<String>>(2)?
                                .as_deref()
                                .and_then(RunStatus::from_wire),
                            lease: lease_of(row.get(3)?, row.get(4)?),
                        })
                    })
                    .optional()
                    .map_err(database)
            })
        })
        .await
    }

    async fn commit(&self, commit: Commit) -> Result<u64, StoreError> {
        self.blocking(move |inner| {
            if matches!(commit.lease, LeaseChange::Hold { .. }) {
                inner.owners.register(&commit.owner)?;
            }
            inner.write(|transaction| apply(transaction, commit, false, &inner.owners))
        })
        .await
    }

    async fn events(
        &self,
        run: &RunId,
        after: u64,
        limit: usize,
    ) -> Result<Vec<Value>, StoreError> {
        let run = run.clone();
        self.blocking(move |inner| {
            inner.read(|connection| {
                exists(connection, &run)?;
                let mut statement = connection
                    .prepare_cached(
                        "SELECT event FROM events WHERE run = ?1 AND seq > ?2 ORDER BY seq
                         LIMIT ?3",
                    )
                    .map_err(database)?;
                let texts = statement
                    .query_map(params![run.as_str(), bound(after), bound(limit)], |row| {
                        row.get::<_, String>(0)
                    })
                    .map_err(database)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(database)?;
                texts
                    .iter()
                    .map(|text| read(text).map_err(|error| corrupt(&run, "event", error)))
                    .collect()
            })
        })
        .await
    }

    async fn effect(
        &self,
        run: &RunId,
        effect: &EffectId,
    ) -> Result<Option<EffectRecord>, StoreError> {
        let run = run.clone();
        let effect = effect.clone();
        self.blocking(move |inner| {
            inner.read(|connection| {
                exists(connection, &run)?;
                let text = connection
                    .prepare_cached("SELECT record FROM effects WHERE run = ?1 AND effect = ?2")
                    .map_err(database)?
                    .query_row(params![run.as_str(), effect.as_str()], |row| {
                        row.get::<_, String>(0)
                    })
                    .optional()
                    .map_err(database)?;
                text.map(|text| parse_effect(&run, &text)).transpose()
            })
        })
        .await
    }

    async fn artifact(
        &self,
        run: &RunId,
        reference: &str,
    ) -> Result<Option<ArtifactRecord>, StoreError> {
        let run = run.clone();
        let reference = reference.to_owned();
        self.blocking(move |inner| {
            inner.read(|connection| {
                exists(connection, &run)?;
                let row = connection
                    .prepare_cached(
                        "SELECT descriptor, content FROM artifacts WHERE run = ?1 AND ref = ?2",
                    )
                    .map_err(database)?
                    .query_row(params![run.as_str(), reference], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
                    })
                    .optional()
                    .map_err(database)?;
                row.map(|(descriptor, content)| {
                    let descriptor: ArtifactRef = read(&descriptor)
                        .map_err(|error| corrupt(&run, "artifact descriptor", error))?;
                    // SQLite keeps no checksums of its pages: damage inside a value goes
                    // unnoticed by it. An artifact is checked against its own descriptor, so a
                    // damaged one is reported instead of served.
                    if let Some(problem) = mismatch(&descriptor, &content) {
                        return Err(corrupt(
                            &run,
                            &format!("artifact {}", descriptor.reference),
                            problem,
                        ));
                    }
                    Ok(ArtifactRecord {
                        descriptor,
                        content,
                    })
                })
                .transpose()
            })
        })
        .await
    }

    async fn put_artifact(&self, run: &RunId, artifact: ArtifactRecord) -> Result<(), StoreError> {
        let run = run.clone();
        self.blocking(move |inner| {
            inner.write(|transaction| {
                exists(transaction, &run)?;
                check_artifact(&artifact)?;
                let reference = artifact.descriptor.reference.as_str();
                match artifact_differs(transaction, &run, reference, &artifact.content)? {
                    Some(true) => Err(StoreError::Rejected(format!(
                        "the artifact {reference} exists with other content"
                    ))),
                    Some(false) => Ok(()),
                    None => insert_artifact(transaction, &run, &artifact),
                }
            })
        })
        .await
    }

    async fn acquire(
        &self,
        run: &RunId,
        owner: &str,
        now_ms: u64,
        until_ms: u64,
    ) -> Result<u64, StoreError> {
        let run = run.clone();
        let owner = owner.to_owned();
        self.blocking(move |inner| {
            inner.owners.register(&owner)?;
            inner.write(|transaction| {
                let found =
                    current(transaction, &run)?.ok_or_else(|| StoreError::NotFound(run.clone()))?;
                check_lease(found.lease.as_ref(), &owner, now_ms, &inner.owners)?;
                transaction
                    .prepare_cached(
                        "UPDATE runs SET lease_owner = ?2, lease_expires_ms = ?3 WHERE run = ?1",
                    )
                    .map_err(database)?
                    .execute(params![run.as_str(), owner, to_sql(until_ms)])
                    .map_err(database)?;
                Ok(found.version)
            })
        })
        .await
    }

    async fn release(&self, run: &RunId, owner: &str) -> Result<(), StoreError> {
        let run = run.clone();
        let owner = owner.to_owned();
        self.blocking(move |inner| {
            inner.write(|transaction| {
                let changed = transaction
                    .prepare_cached(
                        "UPDATE runs SET lease_owner = NULL, lease_expires_ms = NULL
                         WHERE run = ?1 AND lease_owner = ?2",
                    )
                    .map_err(database)?
                    .execute(params![run.as_str(), owner])
                    .map_err(database)?;
                if changed == 0 {
                    exists(transaction, &run)?;
                }
                Ok(())
            })
        })
        .await
    }

    async fn runs(&self) -> Result<Vec<RunId>, StoreError> {
        self.blocking(|inner| {
            inner.read(|connection| run_ids(connection, "SELECT run FROM runs ORDER BY run", []))
        })
        .await
    }

    async fn active_runs(&self) -> Result<Vec<RunId>, StoreError> {
        self.blocking(|inner| {
            inner.read(|connection| {
                run_ids(
                    connection,
                    "SELECT run FROM runs WHERE final = 0 ORDER BY run",
                    [],
                )
            })
        })
        .await
    }

    /// Answered from the index `runs_ended` over `(ended_ms, run)` of final runs (migration 2).
    /// A file migrated from version 1 gives the runs that had ended by then the time of the
    /// migration, so they become eligible one retention period after the upgrade.
    async fn final_runs(
        &self,
        ended_before_ms: u64,
        after: Option<&RunId>,
        limit: usize,
    ) -> Result<FinalRuns, StoreError> {
        if limit == 0 || ended_before_ms == 0 {
            return Ok(FinalRuns::default());
        }
        // `ended_ms` is stored clamped to i64::MAX; compare with the last millisecond included.
        let last = bound(ended_before_ms - 1);
        let after = after.map(|run| run.as_str().to_owned()).unwrap_or_default();
        let runs = self
            .blocking(move |inner| {
                inner.read(|connection| {
                    run_ids(
                        connection,
                        "SELECT run FROM runs WHERE final = 1 AND ended_ms <= ?1 AND run > ?2
                         ORDER BY run LIMIT ?3",
                        params![last, after, bound(limit)],
                    )
                })
            })
            .await?;
        Ok(FinalRuns::of(runs, limit))
    }

    /// One transaction: the run's events, effect records, artifacts and row go together, or
    /// nothing does.
    async fn delete_run(&self, run: &RunId) -> Result<(), StoreError> {
        let run = run.clone();
        self.blocking(move |inner| {
            inner.write(|transaction| {
                let ended = transaction
                    .prepare_cached("SELECT final FROM runs WHERE run = ?1")
                    .map_err(database)?
                    .query_row([run.as_str()], |row| row.get::<_, bool>(0))
                    .optional()
                    .map_err(database)?;
                match ended {
                    None => return Ok(()),
                    Some(false) => {
                        return Err(StoreError::Rejected(format!("the run {run} is not final")))
                    }
                    Some(true) => {}
                }
                for table in ["events", "effects", "artifacts", "runs"] {
                    transaction
                        .prepare_cached(&format!("DELETE FROM {table} WHERE run = ?1"))
                        .map_err(database)?
                        .execute([run.as_str()])
                        .map_err(database)?;
                }
                Ok(())
            })
        })
        .await
    }

    /// `PRAGMA incremental_vacuum` of at most `pages` pages of the free list, in one write
    /// transaction, then a checkpoint so that the file shrinks. A read that began before keeps it
    /// from doing so: the checkpoint is repeated for up to two seconds, which this call then takes,
    /// holding no lock between the tries; after that the file shrinks at a later checkpoint of
    /// SQLite's own. A file without `auto_vacuum = INCREMENTAL` (created before revision 1.4 and
    /// not [compacted](SqliteStore::compact)) gives nothing back.
    async fn reclaim(&self, pages: u32) -> Result<Reclaimed, StoreError> {
        self.blocking(move |inner| {
            if pages == 0 {
                return Ok(Reclaimed::default());
            }
            let freed = inner.write(|transaction| {
                let mode: i64 = transaction
                    .query_row("PRAGMA auto_vacuum", [], |row| row.get(0))
                    .map_err(database)?;
                if mode != 2 {
                    return Ok(0);
                }
                let free = |transaction: &rusqlite::Transaction<'_>| {
                    transaction
                        .query_row("PRAGMA freelist_count", [], |row| row.get::<_, i64>(0))
                        .map_err(database)
                };
                let before = free(transaction)?;
                let count = before.min(i64::from(pages));
                if count > 0 {
                    // Every page given back is one row of the pragma's result: step to the end.
                    let mut statement = transaction
                        .prepare(&format!("PRAGMA incremental_vacuum({count})"))
                        .map_err(database)?;
                    let mut rows = statement.query([]).map_err(database)?;
                    while rows.next().map_err(database)?.is_some() {}
                }
                Ok(from_sql(before.saturating_sub(free(transaction)?)))
            })?;
            if freed > 0 {
                // Best effort: SQLite checkpoints by itself as well, but only when enough was
                // written since, which may be never.
                for _ in 0..CHECKPOINT_TRIES {
                    if inner.checkpoint().unwrap_or(true) {
                        break;
                    }
                    std::thread::sleep(CHECKPOINT_PAUSE);
                }
            }
            Ok(Reclaimed::new(freed))
        })
        .await
    }
}

fn run_ids(
    connection: &Connection,
    sql: &str,
    parameters: impl rusqlite::Params,
) -> Result<Vec<RunId>, StoreError> {
    let mut statement = connection.prepare_cached(sql).map_err(database)?;
    let names = statement
        .query_map(parameters, |row| row.get::<_, String>(0))
        .map_err(database)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(database)?;
    // Like `MemoryStore`, a stored name that is not a valid run ID is left out.
    Ok(names
        .into_iter()
        .filter_map(|name| RunId::new(name).ok())
        .collect())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn nested(depth: usize) -> Value {
        let mut value = json!(1);
        for _ in 0..depth {
            value = json!([value]);
        }
        value
    }

    /// A commit of another process during a checkpoint leaves this: everything is in the file, as
    /// the checkpoint says, and the file is longer than the database.
    #[tokio::test]
    async fn a_checkpoint_that_did_not_shrink_the_file_is_not_done() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("long.db");
        let store = SqliteStore::open(&path).await.unwrap();
        assert!(store.inner.checkpoint().unwrap());
        let length = || std::fs::metadata(&path).unwrap().len();
        let database = length();
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(database + 64 * 1024).unwrap();
        assert!(!store.inner.checkpoint().unwrap());

        // The commit that kept the file from being shrunk is what the next try writes.
        let written = store.inner.write(|transaction| {
            transaction
                .execute_batch("PRAGMA user_version = 7")
                .map_err(super::database)
        });
        written.unwrap();
        assert!(store.inner.checkpoint().unwrap());
        assert_eq!(length(), database);
    }

    #[test]
    fn the_depth_limit_is_the_one_the_store_reads() {
        for depth in [MAX_JSON_DEPTH - 1, MAX_JSON_DEPTH] {
            let value = nested(depth);
            assert!(!too_deep(&value, MAX_JSON_DEPTH));
            let text = encode(&value, String::new).unwrap();
            assert_eq!(text_depth(&text), depth);
            assert_eq!(read::<Value>(&text).unwrap(), value);
        }
        let value = nested(MAX_JSON_DEPTH + 1);
        assert!(too_deep(&value, MAX_JSON_DEPTH));
        assert!(matches!(
            encode(&value, || "x".into()),
            Err(StoreError::Rejected(_))
        ));
        assert!(read::<Value>(&serde_json::to_string(&value).unwrap()).is_err());
        // A file can hold anything: a document nested a million levels deep is refused without
        // recursion, and brackets inside strings do not count.
        let deep = format!("{}{}", "[".repeat(1_000_000), "]".repeat(1_000_000));
        assert!(read::<Value>(&deep).unwrap_err().contains("1000000 levels"));
        assert_eq!(text_depth(r#"{"a":"[[[{\"]]","b":[1]}"#), 2);
        // Every message the protocol accepts, nested a few levels deeper, is stored.
        const { assert!(MAX_JSON_DEPTH >= reins_protocol::codec::MAX_NESTING_DEPTH + 5) };
    }

    #[test]
    fn a_value_too_large_for_sqlite_is_rejected_not_retried() {
        let failure = |code| {
            rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(code), Some("test".into()))
        };
        // SQLITE_TOOBIG rolls the transaction back and can never succeed: retrying is pointless.
        assert!(matches!(
            database(failure(rusqlite::ffi::SQLITE_TOOBIG)),
            StoreError::Rejected(message) if message.contains("larger")
        ));
        assert!(matches!(
            database(failure(rusqlite::ffi::SQLITE_BUSY)),
            StoreError::Unavailable(message) if message.contains("busy timeout")
        ));
        assert!(matches!(
            database(failure(rusqlite::ffi::SQLITE_CORRUPT)),
            StoreError::Unavailable(message) if message.contains("damaged")
        ));
    }

    #[test]
    fn artifacts_are_checked_against_their_descriptor() {
        use reins_protocol::common::ArtifactKind;
        let good = ArtifactRecord::new(ArtifactKind::Text, None, b"text".to_vec());
        assert_eq!(mismatch(&good.descriptor, &good.content), None);
        assert!(check_artifact(&good).is_ok());
        assert!(mismatch(&good.descriptor, b"texT")
            .unwrap()
            .contains("digest"));
        assert!(mismatch(&good.descriptor, b"tex")
            .unwrap()
            .contains("3 bytes"));
        let mut undigested = good.clone();
        undigested.descriptor.digest = None;
        assert_eq!(mismatch(&undigested.descriptor, b"texT"), None);
        let mut forged = good;
        forged.content = b"TEXT".to_vec();
        assert!(matches!(
            check_artifact(&forged),
            Err(StoreError::Rejected(_))
        ));
    }

    #[test]
    fn integers_keep_every_bit() {
        for value in [0, 1, i64::MAX as u64, i64::MAX as u64 + 1, u64::MAX] {
            assert_eq!(from_sql(to_sql(value)), value);
        }
        assert_eq!(bound(u64::MAX), i64::MAX);
        assert_eq!(bound(usize::MAX), i64::MAX);
        assert_eq!(bound(7u64), 7);
    }
}
