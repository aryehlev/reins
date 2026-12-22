# SQLite store reference

Everything about `reins-sqlite`, the store that keeps runs in one SQLite file: its API, errors, file layout and
guarantees. To get started, read the [README](../../adapters/sqlite/README.md).

- [API](#api)
- [Options](#options)
- [Errors](#errors)
- [Several processes](#several-processes)
- [Owner locks](#owner-locks)
- [Durability](#durability)
- [Damaged files](#damaged-files)
- [Limits](#limits)
- [Network file systems](#network-file-systems)
- [Retention and space](#retention-and-space)
- [File layout](#file-layout)
- [Schema versions](#schema-versions)
- [How JSON is stored](#how-json-is-stored)
- [Why the run record is one value](#why-the-run-record-is-one-value)
- [Tests](#tests)

## API

`SqliteStore` implements the trait `reins_core::store::Store` with the semantics of `MemoryStore`, the reference
implementation, and passes the same conformance suite (`reins_core::testing::store_suite`). The facade crate
re-exports it as `reins::sqlite` behind the feature `sqlite`, which is off by default because it compiles SQLite from
C source.

| Item | What it does |
|---|---|
| `SqliteStore::open(path)` | Open a store with the default options. Creates the file if it is missing; its directory must exist. |
| `SqliteStore::open_with(path, options)` | The same with [options](#options). |
| `SqliteStore::compact(path, options)` | Rewrite a file that nobody uses, so that it gives its free space back ([below](#retention-and-space)). Returns `CompactReport { bytes_before, bytes_after }`. |
| `path()`, `options()` | The file and the options of an open store. |
| `schema_version()` | The schema version stored in the file. |
| `effects(run)` | Every effect record of a run in effect ID order, for tests and inspection. |
| `SCHEMA_VERSION` | The schema version that this release writes, and the newest it opens: 2. |
| `JOURNAL_SIZE_LIMIT` | The size to which the write-ahead log is cut back after a checkpoint: 64 MiB. |
| `MAX_JSON_DEPTH` | The deepest JSON document that the store accepts: 160 levels. |
| `fs::filesystem(directory)` | Which kind of file system a directory is on: `FsKind::{Local, Network(name), Unknown}`. |
| `fs::{classify_magic, classify_type_name, classify_windows_path}` | The same decision from what Linux, macOS and the BSDs, and Windows report. |

- `open`, `open_with` and `compact` return futures that are `Send + 'static` and fail with a
  `reins_protocol::ErrorObject`.
- `SqliteStore` is `Clone + Send + Sync + 'static`. Clones share the connections and the owner locks.
- Use the store inside a Tokio runtime. SQLite is synchronous, so every operation runs on Tokio's pool for blocking
  work and never blocks an async thread.
- An operation whose future is dropped still runs to its end. As after a crash, the engine learns the outcome by
  reading the run again.
- `head`, `active_runs` and `final_runs` are answered from indexed columns, without reading a run record.

## Options

`SqliteOptions` is `#[non_exhaustive]`: start from `SqliteOptions::default()` and call `with_<option>(value)`.

| Option | Default | Meaning |
|---|---|---|
| `durability` | `Durability::Full` | What a finished commit survives: see [Durability](#durability). |
| `busy_timeout` | 5 seconds | How long an operation waits for a lock that another connection holds. |
| `max_idle_readers` | 4 | How many idle reader connections a handle keeps open. |
| `allow_network_filesystem` | `false` | Open a file on a network file system anyway: see [Network file systems](#network-file-systems). |

`reins-runtime` has one of these as a setting, `sqlite.allow_network_filesystem`. The rest keep their defaults there.
See [storage and recovery](runtime.md#storage-and-recovery) for the settings that choose and recover a store.

## Errors

**Opening or compacting** fails with the error code `internal`. `data.path` names the file, and `data.reason` says
why:

| `data.reason` | Meaning |
|---|---|
| `schema_too_new` | A newer release wrote the file. `data.found` and `data.supported` hold the versions. |
| `not_a_reins_store` | An SQLite database of another application. Nothing is written to it. |
| `schema_incomplete` | A Reins store of the current version that lacks some of its tables. |
| `schema_unreadable` | The schema version in the file is missing or not a number. |
| `not_a_database` | The file is not an SQLite database. |
| `corrupt` | The file is damaged: it is cut short, or SQLite found overwritten pages. |
| `wal_unavailable` | `:memory:`, or a file system without the shared memory that WAL mode needs. |
| `busy` | Another connection held a lock longer than `busy_timeout`. The error has `retryable: true`. |
| `network_filesystem` | The file is on a network or FUSE file system. `data.filesystem` names it. Nothing is created. |
| `in_use` | Only from `compact`: a live process holds an owner lock of the file. |
| `sqlite` | Anything else that SQLite reports, such as a missing directory. |

- While SQLite reports the file busy, opening tries again, with short pauses, until `busy_timeout` has passed. SQLite
  itself does not wait when several processes create one new file at the same moment.
- A path is always a path. One that starts with `file:` is not read as an SQLite URI.

**An operation on an open store** fails with a `StoreError`. The variants that need an explanation here:

| Error | When |
|---|---|
| `Unavailable` | A lock held longer than `busy_timeout`, a damaged file or value, or another failure of SQLite. |
| `Rejected` | A commit that can never succeed, for example a value over SQLite's size limit, JSON that nests too deep, an artifact that contradicts its descriptor, or a lease for an owner whose lock another live store holds. |

The engine treats `Unavailable` as temporary. It retries the commit a few times, reading the run to find out whether
an unanswered commit was applied, and otherwise recovers the run later. Hosts see `internal` with `retryable: true`.

## Several processes

- **Readers and writers.** The file is in WAL mode: readers never wait for the writer, and one writer at a time
  commits.
- **No lost updates.** `create`, `commit`, `put_artifact`, `acquire`, `release` and `delete_run` are each one
  `BEGIN IMMEDIATE` transaction that reads the run and then writes. Two processes can never both read version *n* and
  both commit on it: the second waits, and then fails with `VersionMismatch`. The same transaction checks the lease.
- **Inside one process.** A handle has one writer connection behind a mutex, so its writers queue there, and a pool of
  reader connections. Clones share both. Handles opened separately on one file behave like separate processes.
- **Clocks.** A lease is stored with its expiry time and compared with the time that the committing engine passes. The
  engines that share a file need clocks that agree; processes that use one machine's system clock have that.
- **Upgrades.** Update all processes that share a file together. A process that had the file open before a newer
  release migrated it goes on with its old assumptions.

## Owner locks

An engine holds a *lease* on every run that it drives, and other engines keep out until the lease expires. Owner locks
let them take the run over at once when the owner has ended.

- The directory `<file>.owners/` next to the file holds one `<owner>.lock` per lease owner. It is created at the first
  lease, with mode 0700. For a store path that is a symbolic link, it is next to the file that the link names.
- The store that writes an owner's leases keeps that file locked for as long as it exists (`flock` on Unix,
  `LockFileEx` on Windows). The operating system frees the lock when the process ends, however it ends.
- A store that finds another owner's lease tries that owner's lock. If it can take the lock, the owner has ended, and
  the lease counts as expired.

A lease is honoured until it expires, as without owner locks, in each of these cases:

- its owner holds the lock;
- its owner has no lock file;
- its owner's name is not 1 to 64 characters of `a-z`, `0-9`, `_` and `-`. The engine's own names are.

More rules:

- Every engine needs an owner name of its own. A store refuses (`Rejected`) a lease for an owner whose lock another
  live store holds. It tries the lock 21 times, for about a third of a second, before it gives up.
- Two stores in one process never take each other's leases, because a lock belongs to the open file.
- A store removes its own lock files when it closes, except those of owners that still hold the lease of an active
  run. Opening a store removes the files of ended owners that hold none.
- A store keeps locks for at most 1,024 owners. Leases of further owners are honoured until they expire.

**When a lock file cannot be made.** If the directory cannot be created, or an owner's file cannot be opened or
locked, the store works without that owner's lock. An unlocked file would tell others that the owner has ended, so the
store first removes such a file, and never makes that owner's file again. If it can open the file but neither lock nor
remove it, it refuses the lease (`Unavailable`).

## Durability

Each commit of the engine is one SQLite transaction. Its record, events, effect records, artifacts and lease change
become visible together or not at all, to every process. A process that dies in the middle of a transaction leaves
nothing of it behind.

What a commit survives once it has *returned* depends on the option `durability`:

| | `Durability::Full` (default) | `Durability::Normal` |
|---|---|---|
| The log is flushed to the disk | before each commit returns | only at checkpoints |
| The process crashes | the commit survives | the commit survives |
| The system crashes or loses power | the commit survives | the last commits can be lost; the file stays consistent |
| SQLite settings | `synchronous = FULL`, `fullfsync = ON`, `checkpoint_fullfsync = ON` | `synchronous = NORMAL` |

- **`Normal` weakens the engine.** The engine records that a tool starts before it starts it. If that commit is lost
  after the tool ran, recovery runs the tool a second time, even one that is not idempotent, instead of finding out
  what happened. Use `Normal` for runs whose tools are all idempotent, and for tests.
- **Disks.** `Full` is as good as the disk: a disk or virtual machine that confirms writes which it has only cached
  can still lose them.
- **macOS.** There `fsync` leaves data in the drive's cache. `fullfsync` makes SQLite flush commits and checkpoints
  with `F_FULLFSYNC`, which empties it, so commits are slower than with `fsync` alone. Other platforms ignore the two
  flags.

## Damaged files

SQLite keeps no checksums of its pages, so not all damage is noticed.

| Damage | What happens |
|---|---|
| The file is cut short, or its structure is broken | Opening fails with `corrupt`; an operation that reads a damaged page fails with `Unavailable`. |
| A changed byte in an artifact | Reading it fails with `Unavailable`: its size or SHA-256 differs from its descriptor. |
| A stored value that is not valid JSON, for example after an edit by hand | Reading it fails with `Unavailable`, which names the run and the column. It is never skipped. |
| A changed JSON document that still parses | It is not noticed. |

In return, the store refuses (`Rejected`) to store an artifact whose descriptor contradicts its content.
`ArtifactRecord::new` never makes one; `MemoryStore` accepts it.

## Limits

| What | Limit |
|---|---|
| Machines | One. WAL mode needs memory that all processes share, so they must run on the same host. |
| File systems | Local ones: see [Network file systems](#network-file-systems). |
| Writers | One at a time, over all processes. With `Durability::Full`, a few thousand commits per second on a fast local disk, and far fewer on a slow one. Readers do not wait. |
| One record, event, effect record or artifact | 1,000,000,000 bytes, SQLite's default. A larger one is `Rejected`. |
| Nesting of a JSON document | 160 levels of arrays and objects (`MAX_JSON_DEPTH`). A deeper one is `Rejected`. |
| Reading an artifact | It is read whole. A host that reads a large one in many small chunks makes the store read it once per chunk. |
| Build | Rust 1.89 or newer (for `rusqlite` 0.44) and a C compiler. SQLite 3.55 is compiled into the crate: no system library is used, and every platform runs the same version. |

**Several machines.** Run one runtime next to the file and let the others use its
[HTTP endpoint](runtime.md#http-endpoint). To move to another host, stop every process that uses the file. Then move
the file together with `<file>-wal`, if it is there, and the directory `<file>.owners/`. After a crash, `<file>-wal`
holds changes that the file itself lacks. The directory lets the new host take over the runs at once; without it, the
new host waits until their leases expire.

## Network file systems

SQLite's file locks are unreliable on network file systems, and its shared memory works on one host only. The result
would be silent damage, so opening such a file fails with `network_filesystem`, before anything is created.

| Platform | Refused | How it is told |
|---|---|---|
| Linux | NFS, SMB and CIFS, AFS, Ceph, 9p (also Windows drives in WSL 2), Coda, NCP, every FUSE mount | the magic number from `statfs` |
| macOS, BSDs | `nfs`, `smbfs`, `afpfs`, `webdav`, `ftp`, macFUSE and OSXFUSE | the type name from `statfs` |
| Windows | network shares (UNC paths), also through a mapped drive | the canonical path |

- What cannot be identified is allowed.
- If the store path is a symbolic link, or a chain of them, the directory of the file that it names decides: SQLite
  keeps the file, `-wal` and `-shm` there. On Windows `-wal` and `-shm` stay next to the link, so both directories
  count.
- `allow_network_filesystem` opens the file anyway. Set it only if exactly one host ever opens the file and its locks
  are known to work. It never makes sharing a file between machines safe.

## Retention and space

A run stays in the file until somebody deletes it. The runtime does so with the settings `retention.*`
([storage and recovery](runtime.md#storage-and-recovery)). In Rust, call the methods of the `Store` trait:

| Call | What it does |
|---|---|
| `final_runs(before_ms, after, limit)` | The runs that ended before a time, a page at a time. |
| `delete_run(run)` | Delete a run that has ended, with its events, effect records and artifacts, in one transaction. A run that has not ended is `Rejected`; a missing one is not an error. |
| `reclaim(pages)` | Give up to `pages` free pages back to the file system, in one transaction, so that the file shrinks. |
| `SqliteStore::compact(path, options)` | Rewrite the whole file without free space (`VACUUM`). |

- **Deleting alone does not shrink the file.** SQLite keeps the freed pages for later use until `reclaim` or
  `compact`.
- **`reclaim` can take two seconds.** The file shrinks at a checkpoint. While a read that began earlier is in the way,
  the call tries again for up to two seconds, and holds no lock between the tries. After that, the file shrinks at a
  later checkpoint.
- **`compact` is for a file that nobody uses.** It fails with `in_use` while a process holds an owner lock. A failed
  `compact` leaves the file as it was. From the command line: `reins-runtime --store sqlite:PATH --compact`.
- **Old files.** `reclaim` works only on files with `auto_vacuum = INCREMENTAL`, as new files have it. A file created
  before the store set that gives nothing back until `compact` has converted it once.
- **The log.** Every connection sets `journal_size_limit`, so the write-ahead log is cut back to at most 64 MiB after
  a checkpoint.

The working copies of a run are not in this file. They are in the state directory of the
[workspaces](tools.md#workspaces) and must be released too.

## File layout

The file is an SQLite 3 database in WAL mode. The `application_id` in its header is `0x5245494E`, the bytes `REIN`,
and marks it as a Reins store. While it is open, two companions are next to it: `<file>-wal`, which holds recent
commits, and `<file>-shm`.

**Backup.** Use SQLite's backup API, or its command `.backup`. A plain copy is safe only while no process writes, and
must include the companions.

| Table | Key | Columns |
|---|---|---|
| `meta` | `key` | `value`. The key `schema_version` holds the version. |
| `runs` | `run` | The columns below. |
| `events` | `run`, `seq` | `event`: one durable event as JSON text. |
| `effects` | `run`, `effect` | `record`: the effect record (`EffectRecord`) as JSON text. |
| `artifacts` | `run`, `ref` | `descriptor`: the `ArtifactRef` as JSON text. `content`: the bytes. |

| Column of `runs` | Content |
|---|---|
| `version` | The number of the last commit, for the compare-and-swap. |
| `seq` | The last durable event. |
| `status` | The status in the record, if it is a run status. |
| `final` | 1 for `completed`, `failed` and `cancelled`, otherwise 0. |
| `lease_owner`, `lease_expires_ms` | The lease, or `NULL`. |
| `record` | The run record as JSON text. |
| `ended_ms` | When a final run ended, otherwise `NULL`. |

- The index `runs_active`, over `run` where `final = 0`, answers `active_runs`. The index `runs_ended`, over
  `ended_ms, run` where `final = 1`, answers `final_runs`.
- `version`, `seq` and `lease_expires_ms` are 64-bit unsigned numbers. SQLite has only signed ones, so the columns
  hold the same bits: a lease until `u64::MAX` reads as `-1` in the SQLite shell.

## Schema versions

Opening a file applies the migrations from its `schema_version` up to `SCHEMA_VERSION`, in one transaction. A file
with a newer version is refused with `schema_too_new`.

| Version | Change |
|---|---|
| 1 | The tables above without `ended_ms`. |
| 2 | `runs.ended_ms` and the index `runs_ended`. Runs that had already ended get the time of the migration, so they become old enough for retention one full period after the upgrade, never at once. |

For maintainers: the migrations are in `adapters/sqlite/src/schema.rs`. Entry *n* turns version *n* into *n + 1*. Add
entries at the end, and never change one that was released.

## How JSON is stored

Records, events and effect records are stored as JSON text and parsed when they are read.

- **Numbers.** serde_json's feature `float_roundtrip` is on. Without it, about a third of all doubles would come back
  slightly different, and the engine compares a record that it reads again with the one it committed.
- **Depth.** A protocol message nests at most 128 levels (`reins_protocol::codec::MAX_NESTING_DEPTH`), and a record
  holds what a message carried a few levels deeper. The limit of 160 leaves room for that. The store measures a
  document before it parses it, so a file with a deeper one is reported as unreadable instead of exhausting the stack.
  `MemoryStore` has no such limit.

## Why the run record is one value

The engine writes the whole run record with every commit, although parts of it never change after the start: the task,
the configuration, the capabilities and the controller. The store does not split off those parts, because that would
save no measurable time.

- What waiting readers need (`version`, `seq`, `status`, `final`, the lease) has columns of its own in front of the
  record, so `head` and `active_runs` never read the record.
- The transaction and the flush take most of the time of a commit, not the bytes. One measurement on a Linux virtual
  machine with a local disk:

  | Record size | Commit, `Full` | Commit, `Normal` |
  |---|---|---|
  | 1,000 bytes | 256 µs | 89 µs |
  | 2,000 bytes | 205 µs | 117 µs |
  | 4,000 bytes | 217 µs | 79 µs |
  | 8,000 bytes | 202 µs | 83 µs |
  | 16,000 bytes | 217 µs | 90 µs |
  | 64,000 bytes | 270 µs | 140 µs |

  Up to 16 KB the differences are smaller than the noise.
- The part that never changes is small. In the measured run (a model call, a patch with its approval, three checks and
  a verified finish) the record grew from 1.7 KB to 3.8 KB over 22 commits, and 1.2 KB of it never changed: 44 % of
  all the bytes written in that short run. In longer runs the rest grows: the controller's state, the evidence and the
  requests.
- A split would need code in the place that must be right: the store would have to know the record's members, compare
  the fixed part at every commit, and join two rows at every load.

If records ever become large and mostly fixed, a migration can add the split without a change of the `Store` trait. To
measure it on your machine, run `cargo run --release -p reins-sqlite --example record_split`.

## Tests

`cargo test -p reins-sqlite` runs offline. It covers crashes at every write, owner locks and the multi-process cases
with real processes that are killed, and damaged files. The comment at the head of each file in
`adapters/sqlite/tests/` says what that file proves.
