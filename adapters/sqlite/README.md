# reins-sqlite

A durable `Store` for the Reins engine on SQLite. The runs of an engine live in one file, and several processes
on one machine can open that file at the same time: a run that waits for an approval in one process is resumed,
resolved and finished by another, and a process that crashes leaves behind exactly what it had committed.

`SqliteStore` implements the store contract of [`reins-core`](../../core) (`reins_core::store::Store`) with the
same semantics as `MemoryStore`, the reference implementation, and passes the same conformance suite
(`reins_core::testing::store_suite`). It is re-exported by the facade crate as `reins::sqlite` behind the
feature `sqlite`, which is not a default feature because it compiles SQLite from C source.

```rust
use std::sync::Arc;
use reins_core::engine::Engine;
use reins_sqlite::{Durability, SqliteOptions, SqliteStore};

let store = SqliteStore::open("/var/lib/my-harness/runs.db").await?;
let engine = Engine::builder().store(Arc::new(store)).build()?;

// Or with settings:
let store = SqliteStore::open_with(
    "/var/lib/my-harness/runs.db",
    SqliteOptions::default()
        .with_durability(Durability::Full)
        .with_busy_timeout(std::time::Duration::from_secs(5)),
)
.await?;
```

## Public API

| Item | What it is |
|---|---|
| `SqliteStore::open(path) -> impl Future<Output = Result<SqliteStore, reins_protocol::ErrorObject>> + Send + 'static` | Open (and create, if the file does not exist; its directory must) a store with the default settings. |
| `SqliteStore::open_with(path, SqliteOptions)` | The same with explicit settings. |
| `impl Store for SqliteStore` | Every method of the trait, including `head` and `active_runs` answered from indexed columns, and (revision 1.4) `final_runs` from the indexed `ended_ms` column, `delete_run` in one transaction and `reclaim` (below). `SqliteStore` is `Clone + Send + Sync + 'static`; clones share the connections and the owner locks. |
| `SqliteStore::compact(path, SqliteOptions) -> impl Future<Output = Result<CompactReport, ErrorObject>>` | Offline: switch a file to incremental auto-vacuum and rewrite it (`VACUUM`), returning `CompactReport { bytes_before, bytes_after }`. Refused with `internal`, `data.reason` `in_use`, while any process holds an owner lock of the file. |
| `SqliteStore::effects(run)` | Every effect record of a run, for tests and inspection (like `MemoryStore::effects`). |
| `SqliteStore::path()`, `options()`, `schema_version()` | The file, the settings, the schema version stored in the file. |
| `SqliteOptions { durability, busy_timeout, max_idle_readers, allow_network_filesystem }` | Settings, `#[non_exhaustive]`; build them with `SqliteOptions::default().with_…()`. Defaults: `Durability::Full`, 5 s, 4, `false`. |
| `Durability::{Full, Normal}` | What a returned commit survives (below). |
| `fs::{filesystem, classify_magic, classify_type_name, classify_windows_path}`, `FsKind::{Local, Network(name), Unknown}` | How the file system of a store's directory is told (below). |
| `SCHEMA_VERSION` | The schema version this release writes and the newest it opens (2). |
| `JOURNAL_SIZE_LIMIT` | The size the WAL is truncated to after a checkpoint (64 MiB), on every connection. |
| `MAX_JSON_DEPTH` | The deepest JSON document the store accepts (160 levels; below). |

Opening fails with an `internal` error object whose `data.reason` says why and whose `data.path` names the file:
`schema_too_new` (with `data.found` and `data.supported`), `not_a_reins_store` (an SQLite database of another
application; nothing is written to it), `schema_incomplete` (a Reins store of the current version that lacks some
of its tables), `not_a_database`, `corrupt` (a damaged file: truncated, or pages overwritten where SQLite notices),
`wal_unavailable` (`:memory:`, or a file system without the shared memory WAL needs), `busy` (locked beyond the busy
timeout; `retryable: true`), `network_filesystem` (the file's directory is on a network or FUSE file system;
`data.filesystem` names it; nothing is created) or `sqlite` (anything else SQLite reports, such as a missing
directory). A path is always a path: one that starts with `file:` is not read as an SQLite URI.

While SQLite reports the file busy, opening tries again with short pauses until the busy timeout has passed. When
several processes open one *new* file at the same moment, SQLite answers some of their switches to WAL mode with
`SQLITE_BUSY` at once, without waiting (it does not wait where waiting could deadlock); before this retry such an
open failed within a millisecond about once in twenty races.

The store must be used inside a Tokio runtime: the trait is asynchronous and SQLite is not, so every operation runs
on Tokio's blocking pool (`spawn_blocking`) and never blocks an async thread.

## File layout

The file is an SQLite 3 database in WAL mode, so it comes with two companion files while it is open, `<file>-wal`
and `<file>-shm`; copy or back up all three, or use SQLite's backup API. The database header's `application_id` is
`0x5245494E` (the bytes `REIN`), which marks the file as a Reins store.

| Table | Key | Columns |
|---|---|---|
| `meta` | `key` | `value`. Holds `schema_version`. |
| `runs` | `run` | `version`, `seq` (last durable event), `status` (the record's `status`, if it is a run status), `final` (1 for `completed`, `failed`, `cancelled`), `lease_owner`, `lease_expires_ms`, `record` (the run record as JSON text), `ended_ms` (schema 2: when a final run ended, from the record's `ended_ms`; `NULL` otherwise). A partial index over `run WHERE final = 0` answers `active_runs`; `runs_ended` over `(ended_ms, run) WHERE final = 1` answers `final_runs`. |
| `events` | `(run, seq)` | `event`: the durable event as JSON text. |
| `effects` | `(run, effect)` | `record`: the effect record (`EffectRecord`) as JSON text. |
| `artifacts` | `(run, ref)` | `descriptor` (the `ArtifactRef` as JSON text), `content` (the bytes, a BLOB). |

INTEGER columns that hold a `u64` (versions, sequence numbers, lease expiry) store its bits as an `i64`, so every
value round-trips; a lease until `u64::MAX` reads as `-1` in the SQLite shell.

**Schema versions.** Opening a file runs, in one `BEGIN IMMEDIATE` transaction, the migrations from the stored
`schema_version` up to `SCHEMA_VERSION`. The migrations are written in code (`src/schema.rs`), are append-only
(entry *n* turns version *n* into *n + 1*) and are never edited once released. A file with a newer version than the
crate knows is refused with `schema_too_new` rather than read wrongly. Processes that share a file must be upgraded
together: a process that opened the file before a newer release migrated it keeps its own assumptions.

Migration 2 (revision 1.4) adds `ended_ms` and `runs_ended`. It fills `ended_ms` of the final runs that are already
in the file with the time of the migration: they become eligible for retention one retention period after the
upgrade, never earlier than an operator could expect.

**Owner locks** (revision 1.4). Next to the file, the directory `<file>.owners/` (created at the first lease, mode
0700) holds one `<owner>.lock` per lease owner, which the store that writes the owner's leases keeps locked
(`flock` on Unix, `LockFileEx` on Windows, through the standard library) for as long as it exists. The operating
system releases the lock when the process ends, however it ends. A store that finds another owner's unexpired lease
tries that owner's lock: when it can take it, the owner has ended and the lease is taken over at once, instead of
when it expires. A lease whose owner holds its lock, whose owner has no lock file, or whose owner's name is not 1 to
64 characters of `a-z0-9_-` (the engine's owners are) is honoured until it expires, as before. Two stores in one
process never take each other's leases (locks belong to the open file), and a store refuses (`Rejected`) to write a
lease for an owner whose lock another live store holds: every engine needs an owner of its own. A store removes its
own lock files when it closes unless they still name the lease of an active run, and opening a store removes the
files of ended owners that hold none. When the directory cannot be created, or an owner's file cannot be opened or
locked, the store works without that owner's lock (its leases are honoured until they expire): it first removes a file
of that owner that is there, unlocked, since that file would prove to other stores that the owner ended, refuses the
lease (`Unavailable`) when it can open such a file but not remove it, and never makes that owner's file again. A lock
that stays held through 21 attempts (about a third of a second) is refused as in use by another store.

## Concurrency

* **Between processes.** WAL mode lets readers proceed while a writer commits; writers take turns. Every write
  (`create`, `commit`, `put_artifact`, `acquire`, `release`) is one `BEGIN IMMEDIATE` transaction that reads the
  run's version and lease and then writes, so two processes can never both read version *n* and both commit on it:
  the second waits for the first (up to the busy timeout) and then fails the compare-and-swap with
  `VersionMismatch`. Lease checks happen inside the same transaction. The multi-process tests prove this with real
  processes.
* **Within a process.** A handle has one writer connection behind a mutex, so in-process writers queue there rather
  than in SQLite's busy handler, and a pool of reader connections (`max_idle_readers` stay open). Clones of a handle
  share both. Several handles on one file in one process behave like several processes.
* **Busy.** A lock held by another connection beyond `busy_timeout` fails the operation with
  `StoreError::Unavailable`, which the engine treats as transient: it retries the commit a few times (reading the
  run to find out whether an unanswered commit was applied) and otherwise recovers the run later. Hosts see
  `internal` with `retryable: true`.
* **Leases and clocks.** A lease is a row value (`lease_owner`, `lease_expires_ms`) compared with the `now_ms` the
  committing engine passes. The engines sharing a file must therefore use clocks that agree, which processes on one
  machine using the system clock do.
* **Cancellation.** An operation whose future is dropped still runs to its end on the blocking pool. Like a process
  that crashes right after a commit, the engine learns the outcome by reading the run again.

## Durability

Each commit of the engine is one SQLite transaction: its record, events, effect records, artifacts and lease change
become visible together or not at all, to every process. What a commit that *returned* survives depends on
`Durability`:

* `Durability::Full` (default; `PRAGMA synchronous = FULL`, `PRAGMA fullfsync = ON`,
  `PRAGMA checkpoint_fullfsync = ON`). The write-ahead log is flushed with `fsync` before the commit returns. The
  commit survives a crash of the process, a crash of the operating system and a power cut, as far as the disk
  honours flushes (a disk or virtual machine that acknowledges writes it has only cached can still lose them).
  **macOS:** there `fsync` does not empty the drive's write cache, so `fullfsync` makes SQLite flush commits and
  checkpoints with `F_FULLFSYNC`, which does. Commits are slower on macOS than with `fsync` alone; other platforms
  ignore the two flags. `Durability::Normal` sets neither.
* `Durability::Normal` (`PRAGMA synchronous = NORMAL`). The log is flushed only at checkpoints. A commit survives a
  crash of the process; a crash of the operating system or a power cut can lose the most recent commits, but the
  file stays consistent. This weakens the engine's guarantees: if the commit of a started mark is lost after the
  tool ran, the recovery sees an intent without a start and executes a non-idempotent tool again instead of
  reconciling it. Use it for runs whose tools are idempotent or for tests.

A process that dies in the middle of a transaction leaves nothing of it behind: SQLite ignores the uncommitted
part of the log when the file is next opened. The crash-matrix test interrupts a run at every write, reopens the
file in a fresh "process" (new handle, new connections, new engine) and checks that the result is the one the
same run has on `MemoryStore` without interruption.

**JSON.** Records, events and effect records are stored as JSON text and parsed again on reading. Two details make
that exact: serde_json's `float_roundtrip` feature is enabled (without it about a third of all doubles read back
one unit in the last place off, and the engine compares a reloaded record with the one it committed), and a
document nested deeper than `MAX_JSON_DEPTH` (160) levels of arrays and objects is rejected at commit time with
`StoreError::Rejected` instead of being stored. A protocol message nests up to 128 levels
(`reins_protocol::codec::MAX_NESTING_DEPTH`), and the engine nests what a message carries a few levels deeper
in a record (a tool's value sits three levels down), so the limit leaves 32 levels of room above the protocol's.
serde_json reads 127 levels by itself; the store measures a
document's depth first (a scan without recursion) and lifts serde_json's limit only for a document within
`MAX_JSON_DEPTH`, so a file holding a deeper one is reported as unreadable instead of exhausting the stack.
`MemoryStore` has no such limit.

A row that does not hold valid JSON (a file edited by hand, say) is reported as `Unavailable` with the run and the
column; it is never trusted or silently skipped.

**Damage.** SQLite keeps no checksums of its pages. It notices damage to the structure of the file (a truncated file
is refused with `corrupt`; an operation that reads a damaged page fails with `Unavailable`, "damaged"), but not
bytes changed inside a stored value. Artifacts are therefore checked against their own descriptor on every read:
content whose size or SHA-256 differs from the descriptor's `bytes` and `digest` is reported as `Unavailable`
instead of served. In return the store refuses (`Rejected`) to store an artifact whose descriptor contradicts its
content, which `ArtifactRecord::new` never produces; `MemoryStore` accepts one. A JSON document damaged so that it
still parses is not detected.

## Hot and cold fields: not split

The engine rewrites the whole run record with every commit. `reins-core` left open whether a SQL store should keep
the fields that never change after `start` (task, configuration, capabilities, controller) apart from the hot ones,
and write only the latter. This crate does **not** split the record, because the split is not measurably useful:

* The fields that polling readers need are already separate: `version`, `seq`, `status`, `final` and the lease are
  columns of their own in front of the record, so `head` and `active_runs` (what waiting readers and `recover_all`
  ask for) never read the record's pages.
* A commit's cost does not depend on the record's size in the range that matters. `cargo run --release -p
  reins-sqlite --example record_split` measures both sides. On the development machine (Linux virtual machine,
  local disk) one run gave:

  | Record size | Commit, `Full` | Commit, `Normal` |
  |---|---|---|
  | 1 000 bytes | 256 µs | 89 µs |
  | 2 000 bytes | 205 µs | 117 µs |
  | 4 000 bytes | 217 µs | 79 µs |
  | 8 000 bytes | 202 µs | 83 µs |
  | 16 000 bytes | 217 µs | 90 µs |
  | 64 000 bytes | 270 µs | 140 µs |

  A commit's time is dominated by the transaction and the flush, not by the bytes: the differences up to 16 KB are
  smaller than the noise between neighbouring rows.
* The unchanging part is small in absolute terms. In the measured run (a model call, a deferred patch with its
  approval, three checks with evidence, a verified finish, and a configuration of the size a coding run has) the
  record grows from 1.7 KB to 3.8 KB over 22 commits and the unchanging part is a constant 1.2 KB. That is 44 % of
  the bytes of that short run, but saving 1.2 KB per commit saves no measurable time (see the table). What grows in
  longer runs is hot: the controller state (a script's journal, the coding loop's history), the evidence ledger and
  the requests.
* A split would cost complexity in the one place that must be right: the store would have to know the record's
  member names (it only sees a JSON value), detect whether the cold part changed on every commit (serialising and
  comparing it, which costs about what writing it does), and assemble two rows into one record on every load.

If records ever grow large *and* mostly cold, the split can be added by a schema migration without changing the
`Store` trait.

## Limits

* **One machine, local file systems.** WAL mode needs shared memory between the processes (`<file>-shm`), and
  SQLite's file locks are unreliable on network file systems, so all processes must run on the same host and the
  file must be on a local disk. Opening refuses a file whose directory is on a network or FUSE file system
  (`network_filesystem`); when the store path is a symbolic link (or a chain of them), the directory of the file it
  names decides, as SQLite keeps the database, `-wal` and `-shm` there (on Windows, where `-wal` and `-shm` stay next
  to the link, both directories do): NFS, SMB/CIFS, AFS, Ceph, 9p (also WSL 2's view of Windows drives), Coda, NCP and FUSE
  on Linux (by `statfs` magic number), `nfs`, `smbfs`, `afpfs`, `webdav`, `ftp` and macFUSE on macOS and the BSDs
  (by type name), UNC paths on Windows. What cannot be identified is allowed. `allow_network_filesystem` opens such a
  file anyway, for setups where exactly one host ever opens it. To serve runs to several machines, run one runtime
  next to the file and let the others use its HTTP transport; for failover, move the file (cold, with no process
  using it) to the next host: owner locks make the new host take its runs over at once.
* **One writer at a time.** Commits of all processes are serialised by SQLite's write lock: with `Durability::Full`
  a few thousand commits per second on a fast local disk, far fewer on slow disks. Readers do not wait for writers.
* **Retention and space** (revision 1.4). `delete_run` removes a final run (its record, events, effects and
  artifacts) in one transaction; the runtime's retention sweep picks runs with `final_runs`. Deleted pages go to
  SQLite's free list: new files use `auto_vacuum = INCREMENTAL`, and `reclaim(pages)` gives up to `pages` free pages
  back to the file system in one transaction, then checkpoints, so the file shrinks. While a read that began earlier
  is in the way, the checkpoint is repeated for up to two seconds, which the call then takes; between the tries it
  holds no lock. A file created before revision 1.4 keeps its size until it is compacted: `SqliteStore::compact`
  (offline, refused while an owner lock is held) converts it and rewrites it; `reclaim` on it gives nothing back.
  Every connection sets `journal_size_limit` to `JOURNAL_SIZE_LIMIT`, so the WAL is truncated back to at most 64 MiB
  after a checkpoint.
* **Sizes.** A single record, event or artifact is limited by SQLite's maximum string or BLOB length (1 000 000 000
  bytes by default); a commit that exceeds it is `Rejected` (it can never succeed, so it is not reported as
  `Unavailable`). JSON documents are limited by `MAX_JSON_DEPTH`. An artifact is read whole (the `Store` trait reads
  artifacts whole), so a host that reads a large artifact in many small chunks makes the store read it once per
  chunk.
* **Toolchain.** Rust 1.89 or newer (`rusqlite` 0.44) and a C compiler: SQLite 3.55 is compiled into the crate
  (`bundled`), so no system library is used and every platform runs the same SQLite.
* **Runtime.** Every operation needs a Tokio runtime (the blocking pool).

## Tests

`cargo test -p reins-sqlite` runs:

| File | What it proves |
|---|---|
| `tests/store.rs` | The conformance suite of `reins-core` on a file opened twice (two handles sharing the data), on one and several threads, with both durability settings and without idle readers; `Durability::Full` sets `fullfsync` and `checkpoint_fullfsync` on the writer and the readers, `Normal` neither; everything survives closing and reopening; a new file is marked, versioned and in WAL mode; newer schemas, foreign databases, non-database files, missing directories and `:memory:` are refused with their reasons; eight handles creating one file at once agree on its schema; a lock held beyond the busy timeout is `Unavailable` and retryable while readers carry on, and one released in time is waited for; documents too deep to read back are rejected without changing anything; unreadable rows are reported; a dropped operation still completes. Revision 1.4: migration 2 fills `ended_ms` of a version-1 file and `final_runs` uses its index; new files use incremental auto-vacuum; `journal_size_limit` is set on every connection; `reclaim` shrinks a file after `delete_run`, also when a read is in its way (and is a no-op on an old file), `compact` converts an old file keeping every run and refuses while an owner lock is held; a failed delete changes nothing. |
| `tests/crash_matrix.rs` | The crash matrix of `reins-core` on a file: a failure and a crash at every single write of a run with a model call, a deferred patch, a reconciled tool, evidence and a rejected then accepted `finish`, then the same at the first and second write of the recovery; every engine opens the file anew; each case ends with the same result as the run on `MemoryStore`, the patch and the changelog entry applied exactly once, and the file, read by yet another handle, agreeing with the engine. Revision 1.4: the run is started with a mark (`Engine::start_marked`), which exists exactly when the run does; a dead engine's unexpired lease is taken over at once (its owner lock is free) and no lock file is left at the end; `delete_run` and `reclaim` failed at their write change nothing, crashed they are whole, and the next call succeeds without touching another run. The deployments `children` and `children-cancel` of the core matrix (a parent with three children, a refused spawn and a refused join, a mark every child inherits, two diffs applied through `diff_ref`, one of them approved with its `patch_ref`) fail and crash at every write of the tree on a file, then at the first write of a recovery; each following process recovers what is active as a runtime does at startup and resumes the parent; every result equals the tree on `MemoryStore`, every run that exists has the parent's mark, the approval's `patch_ref` reads back, and the file holds the same logs, every run of the tree final with no lease. |
| `tests/owners.rs` | Owner locks with real processes: the lease of a killed process, and of one that exited without releasing it, is taken over at once (also by an ordinary commit); a live process's lease, running or stopped (`SIGSTOP`), is honoured until it expires; an owner name held by a live process is refused to another store; two stores in one process never take each other's leases, and the last clone's drop frees them; a lease without its lock file, owners that are not file names, and an unwritable lock directory fall back to expiry; files of ended owners are swept on open; a store without leases leaves no file. |
| `tests/multiprocess.rs` | Real processes (the test binary re-executing itself): the lease, a forced commit, the compare-and-swap and the event order between two processes in a deterministic interleaving; three processes and the parent creating a new file at once and appending 160 events with retries on conflicts into one contiguous log; and the exit test of weeks 4–5: a run waits for an approval in one process, which then exits cleanly or is killed, and a host in another process resolves it, the approved effect happens once, a second answer is `already_resolved`, and both endings give the same result. Revision 1.4: a process is killed while its parent run waits in a join for three children that wait for inputs; another process resumes the parent, answers each child once by its run ID and completes the join, every child created and started once. Two more processes then cancel such a parent at the same moment and cascade its end, recovering what the other does not hold: every run of the tree ends once, cancelled (the children for their parent), with a contiguous log and no lease left. |
| `tests/adversarial.rs` | A store on a network file system is refused before anything is created (an existing file too, and a local link to a file on one, dangling, absolute or chained), opened with `allow_network_filesystem`, and an unknown file system is allowed; the test's temporary directory, `/dev/shm` and `/proc` are local. Twelve handles racing to create one new file, a hundred times, never fail as busy; an open blocked beyond the busy timeout fails `busy` and retryable only after the timeout, and one released in time succeeds; sixteen writers on four handles retrying their compare-and-swap build one contiguous log with every append once; twelve contenders for a lease have exactly one winner, and the others can neither commit nor release it; a process killed ten times in the middle of committing (three events, an effect, an artifact and the record per transaction) leaves every commit whole or absent; truncated files are refused as `corrupt`; changed artifact bytes and overwritten pages are reported, never served; a file that lost tables is refused; a 48 MiB artifact round trips and stays content-addressed; 30 000 events (20 000 in one commit) stay ordered and pageable, and a gap in a 5 000-event commit stores nothing. |
| `src/lib.rs` | The JSON depth limit is exactly serde_json's; `u64` values keep every bit; `SQLITE_TOOBIG` is `Rejected`, busy and damage are `Unavailable`; artifacts are checked against their descriptor. |
| `src/fs.rs`, `src/owners.rs` | The file-system decision for every platform's input (Linux magic numbers, BSD type names, Windows canonical paths) and the real probe; which owner names get a lock file, and a lock's life cycle (alive, ended, swept, removed on close); an owner that goes on without its lock (the lock fails, the open fails, the table of 1 024 owners is full) never reads as ended to another store, and a lock held at every attempt is refused. |
