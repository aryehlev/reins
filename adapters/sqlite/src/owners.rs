//! Owner locks: proving that the process holding a lease has ended, so that its runs are taken
//! over at once instead of when the lease expires (revision 1.4, specification section 10.3).
//!
//! Every lease names an owner, the engine that holds it. Before a store writes the first lease of
//! an owner, it creates `<owner>.lock` in the directory `<canonical database path>.owners/` and
//! takes an exclusive lock on it ([`std::fs::File::try_lock`]: `flock` on Unix, `LockFileEx` on
//! Windows). It keeps the file open, and so locked, for as long as the store exists. The
//! operating system releases the lock when the last descriptor of that open file closes: when the
//! process ends, however it ends, or when the store is dropped, after which it writes nothing.
//! Another store that finds a lease of that owner tries the same lock. If it can take it, the
//! owner has ended ([`Liveness::Ended`]), and the lease counts as expired.
//!
//! Locks belong to the open file, not to the process, so two stores in one process never take
//! each other's leases. The files are opened close-on-exec (the standard library's default), so
//! child processes never inherit them.
//!
//! Only owners whose name is 1 to 64 characters of `a-z`, `0-9`, `_` and `-` get a file; every
//! other owner is never taken over (its lease is honoured until it expires). Upper-case letters
//! are excluded because Windows and macOS fold the case of file names, so two owners could share
//! one file. The engine's owners (`engine_<16 hex digits>`) qualify.
//!
//! When the directory cannot be created, or a file cannot be opened or locked, the store keeps
//! working without the lock: such an owner's leases are honoured until they expire, as before
//! revision 1.4. An unlocked file of that owner would tell every other store that the owner has
//! ended, so the store first removes a file of that owner that is there; when it can neither lock
//! nor remove a file it can open, the lease is refused ([`StoreError::Unavailable`]). The store
//! then never makes that owner's file again (it would be there, unlocked, between its creation and
//! its lock, while the owner holds leases), so the owner stays without a lock for the life of the
//! store.
//!
//! A file stays while its owner holds a lease of an active run, so that every process can prove
//! the owner ended. A store removes its own files when it closes, unless they still hold such a
//! lease, and opening a store removes the files of ended owners that hold none
//! ([`Owners::sweep`]).

use std::collections::HashMap;
use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use reins_core::store::StoreError;

/// The most owners one store keeps lock files for. An engine has one owner, so this bounds the
/// engines that share one store handle; an owner beyond it gets no file, and its leases are
/// honoured until they expire.
pub(crate) const MAX_HELD_OWNERS: usize = 1024;

/// The most files one [`Owners::sweep`] looks at.
pub(crate) const MAX_SWEPT_FILES: usize = 4096;

/// How often [`Owners::register`] tries to lock a file that another descriptor holds: a store
/// that checks or sweeps the file holds it for a moment.
const LOCK_ATTEMPTS: u32 = 20;

/// The longest pause between two attempts.
const MAX_PAUSE: Duration = Duration::from_millis(20);

/// What the owner lock of a lease says about its owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Liveness {
    /// Its lock is held: the owner may still commit.
    Alive,
    /// Its lock file exists and is free: the owner can commit nothing any more.
    Ended,
    /// No lock file, a name that never gets one, or an error: nothing is proven.
    Unknown,
}

/// A locked file, unlocked when dropped. Closing the file is not enough: on Unix a process this
/// one is starting on another thread shares its open files until it runs its program, and the
/// lock lasts until the last of them is closed, so an owner that ended would seem alive for a
/// moment. Unlocking releases it for all of them.
#[derive(Debug)]
struct Locked(File);

impl Locked {
    /// Lock `file` without waiting.
    fn take(file: File) -> Result<Locked, TryLockError> {
        file.try_lock().map(|()| Locked(file))
    }
}

impl Drop for Locked {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// The owner locks of one store.
pub(crate) struct Owners {
    /// `<canonical database path>.owners`, or `None` (an owner then never gets a file).
    dir: Option<PathBuf>,
    /// The owners this store registered, with their locked files; `None` for an owner registered
    /// without its lock, whose leases are honoured until they expire.
    held: Mutex<HashMap<String, Option<Locked>>>,
    /// What the next lock attempts of [`register`](Self::register) do instead of what the file
    /// system says.
    #[cfg(test)]
    faults: Mutex<std::collections::VecDeque<Fault>>,
}

/// What a test makes one lock attempt of [`Owners::register`] do.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault {
    /// The file cannot be opened (or created).
    OpenFails,
    /// The file is opened (and created), and locking it fails with an error.
    LockFails,
    /// The file is opened (and created), and its lock is held by another descriptor.
    Busy,
}

/// The outcome of one attempt to lock the file of an owner.
enum Attempt {
    /// Locked, and still the file at the path.
    Held(Locked),
    /// Locked, but removed from the path between the open and the lock (by a sweep).
    Unlinked,
    /// Another descriptor holds the lock.
    Busy,
    /// The file could not be opened or locked.
    Failed,
}

/// Whether `owner` gets a lock file: 1 to 64 characters of `a-z`, `0-9`, `_` and `-`.
pub(crate) fn valid_name(owner: &str) -> bool {
    (1..=64).contains(&owner.len())
        && owner.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_' || byte == b'-'
        })
}

/// The owners directory of the database file `database`, which exists.
pub(crate) fn directory_for(database: &Path) -> Option<PathBuf> {
    let canonical = std::fs::canonicalize(database).ok()?;
    let mut name = canonical.file_name()?.to_os_string();
    name.push(".owners");
    Some(canonical.with_file_name(name))
}

fn create_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    let builder = {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = std::fs::DirBuilder::new();
        builder.mode(0o700);
        builder
    };
    #[cfg(not(unix))]
    let builder = std::fs::DirBuilder::new();
    match builder.create(dir) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && dir.is_dir() => Ok(()),
        Err(error) => Err(error),
    }
}

fn open_for_lock(path: &Path, create: bool) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    if create {
        options.create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
    }
    options.open(path)
}

/// Whether the open file `file` is still the file at `path` (a sweep may have removed it
/// between the open and the lock).
#[cfg(unix)]
fn still_linked(file: &File, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (file.metadata(), std::fs::metadata(path)) {
        (Ok(open), Ok(named)) => open.dev() == named.dev() && open.ino() == named.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn still_linked(_file: &File, path: &Path) -> bool {
    path.is_file()
}

/// Go on without the lock of `owner`, whose file is `path`: its leases are then honoured until
/// they expire, which holds only while no unlocked file of the owner is there (it would prove to
/// every other store that the owner ended). Such a file, left by an earlier store of the owner or
/// just created by the failed attempt, is removed. Refused with [`StoreError::Unavailable`] when
/// it can be opened but not removed.
fn without_lock(path: &Path, owner: &str) -> Result<(), StoreError> {
    let error = match std::fs::remove_file(path) {
        Ok(()) => return Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => error,
    };
    // A path that cannot be opened proves nothing to anyone (a directory, a missing directory).
    if open_for_lock(path, false).is_err() {
        return Ok(());
    }
    Err(StoreError::Unavailable(format!(
        "the owner lock file of {owner} can be neither locked nor removed: {error}"
    )))
}

impl Owners {
    /// The owner locks of the database file `database` (which exists). The directory is created
    /// at the first [`register`](Self::register).
    pub(crate) fn new(database: &Path) -> Owners {
        Owners {
            dir: directory_for(database),
            held: Mutex::new(HashMap::new()),
            #[cfg(test)]
            faults: Mutex::new(std::collections::VecDeque::new()),
        }
    }

    /// The directory, when owners get lock files.
    pub(crate) fn dir(&self) -> Option<&Path> {
        self.dir.as_deref()
    }

    fn held(&self) -> MutexGuard<'_, HashMap<String, Option<Locked>>> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn file(&self, owner: &str) -> Option<PathBuf> {
        let dir = self.dir.as_ref()?;
        valid_name(owner).then(|| dir.join(format!("{owner}.lock")))
    }

    /// Lock the file of `owner` for the life of this store, before its first lease is written.
    /// Without a directory, for a name that gets no file, or when the file cannot be created or
    /// locked, nothing is locked and the owner's leases are honoured until they expire; a file of
    /// the owner that is left is removed then ([`without_lock`]), and the store never makes the
    /// owner's file again. Refused with [`StoreError::Rejected`] when another store (in this or
    /// another process) holds the lock: two live engines must never share an owner.
    pub(crate) fn register(&self, owner: &str) -> Result<(), StoreError> {
        let Some(path) = self.file(owner) else {
            return Ok(());
        };
        let mut held = self.held();
        if held.contains_key(owner) {
            return Ok(());
        }
        // Not remembered (the table is full), so this owner makes no file at any register.
        if held.len() >= MAX_HELD_OWNERS {
            return without_lock(&path, owner);
        }
        let Some(dir) = self.dir.as_deref() else {
            return Ok(());
        };
        // Go on without the lock, and remember it.
        let unlocked = |held: &mut HashMap<String, Option<Locked>>| -> Result<(), StoreError> {
            without_lock(&path, owner)?;
            held.insert(owner.to_owned(), None);
            Ok(())
        };
        if create_dir(dir).is_err() {
            return unlocked(&mut held);
        }
        let mut pause = Duration::from_millis(1);
        for attempt in 0..=LOCK_ATTEMPTS {
            match self.attempt(&path) {
                Attempt::Held(file) => {
                    held.insert(owner.to_owned(), Some(file));
                    return Ok(());
                }
                // Removed by a sweep between the open and the lock: open it again.
                Attempt::Unlinked => {}
                // Held through every attempt: by another store, not by a check or a sweep, which
                // hold it for a moment.
                Attempt::Busy if attempt == LOCK_ATTEMPTS => {
                    return Err(StoreError::Rejected(format!(
                        "the lease owner {owner} is in use by another store; every engine needs \
                         an owner of its own"
                    )));
                }
                Attempt::Busy => {
                    std::thread::sleep(pause);
                    pause = (pause * 2).min(MAX_PAUSE);
                }
                Attempt::Failed => return unlocked(&mut held),
            }
        }
        // Removed under every attempt.
        unlocked(&mut held)
    }

    /// One attempt to open (creating it) and lock the file `path`.
    fn attempt(&self, path: &Path) -> Attempt {
        #[cfg(test)]
        let fault = self
            .faults
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front();
        #[cfg(test)]
        if fault == Some(Fault::OpenFails) {
            return Attempt::Failed;
        }
        let Ok(file) = open_for_lock(path, true) else {
            return Attempt::Failed;
        };
        let locked = Locked::take(file);
        // Dropping it gives up a lock taken here.
        #[cfg(test)]
        let locked = match fault {
            Some(Fault::LockFails) => Err(TryLockError::Error(std::io::Error::other("injected"))),
            Some(Fault::Busy) => Err(TryLockError::WouldBlock),
            Some(Fault::OpenFails) | None => locked,
        };
        match locked {
            Ok(lock) if still_linked(&lock.0, path) => Attempt::Held(lock),
            Ok(_) => Attempt::Unlinked,
            Err(TryLockError::WouldBlock) => Attempt::Busy,
            Err(TryLockError::Error(_)) => Attempt::Failed,
        }
    }

    /// Make the next lock attempts of [`register`](Self::register) do `faults`, in order.
    #[cfg(test)]
    fn inject(&self, faults: &[Fault]) {
        self.faults
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(faults.iter().copied());
    }

    /// Whether the owner of a lease is alive, has ended, or cannot be told. Never creates or
    /// removes a file. An owner this store registered is alive, with its lock or without it.
    pub(crate) fn ended(&self, owner: &str) -> Liveness {
        let Some(path) = self.file(owner) else {
            return Liveness::Unknown;
        };
        if self.held().contains_key(owner) {
            return Liveness::Alive;
        }
        let Ok(file) = open_for_lock(&path, false) else {
            return Liveness::Unknown;
        };
        match Locked::take(file) {
            // Dropped, so unlocked, at once.
            Ok(_) => Liveness::Ended,
            Err(TryLockError::WouldBlock) => Liveness::Alive,
            Err(TryLockError::Error(_)) => Liveness::Unknown,
        }
    }

    /// Whether a store (of this or another process) holds the lock of any owner: a runtime is
    /// using the file. The files of this store count.
    pub(crate) fn any_alive(&self) -> bool {
        if !self.held().is_empty() {
            return true;
        }
        self.lock_files()
            .into_iter()
            .any(|(owner, _)| self.ended(&owner) == Liveness::Alive)
    }

    /// The lock files of the directory with their owners, at most [`MAX_SWEPT_FILES`].
    fn lock_files(&self) -> Vec<(String, PathBuf)> {
        let Some(dir) = self.dir.as_deref() else {
            return Vec::new();
        };
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        entries
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                let owner = name.strip_suffix(".lock")?;
                valid_name(owner).then(|| (owner.to_owned(), entry.path()))
            })
            .take(MAX_SWEPT_FILES)
            .collect()
    }

    /// Remove the files of ended owners for which `leases` says they hold no lease of an active
    /// run. The lock is held while the file is removed, so no store proves the owner alive or
    /// ended on a file that is going away.
    pub(crate) fn sweep(&self, leases: impl Fn(&str) -> bool) {
        for (owner, path) in self.lock_files() {
            if self.held().contains_key(&owner) {
                continue;
            }
            let Ok(file) = open_for_lock(&path, false) else {
                continue;
            };
            // Held until the file is removed.
            if let Ok(_lock) = Locked::take(file) {
                if !leases(&owner) {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
    }

    /// Give up every lock of this store (it is closing). The files of owners that hold no lease
    /// of an active run (`leases`) are removed first; the others stay, unlocked, so that other
    /// processes can prove the owner ended and take its leases over. A file at the path of an
    /// owner registered without its lock is not this store's, and stays.
    pub(crate) fn close(&self, leases: impl Fn(&str) -> bool) {
        let held: Vec<(String, Locked)> = self
            .held()
            .drain()
            .filter_map(|(owner, lock)| Some((owner, lock?)))
            .collect();
        for (owner, lock) in held {
            if !leases(&owner) {
                if let Some(path) = self.file(&owner) {
                    let _ = std::fs::remove_file(path);
                }
            }
            drop(lock);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_lower_case_names_of_at_most_64_characters_get_a_file() {
        for name in ["engine_0123456789abcdef", "a", "x-y_z", &"a".repeat(64)] {
            assert!(valid_name(name), "{name}");
        }
        for name in [
            "",
            &"a".repeat(65),
            "../x",
            "a/b",
            "a b",
            "Engine_A",
            "x.lock",
            "é",
            "a\0b",
            r"a\b",
        ] {
            assert!(!valid_name(name), "{name:?}");
        }
    }

    #[test]
    fn a_registered_owner_is_alive_and_a_closed_one_ended() {
        let dir = tempfile::TempDir::new().unwrap();
        let database = dir.path().join("runs.db");
        std::fs::write(&database, b"").unwrap();
        let one = Owners::new(&database);
        let two = Owners::new(&database);
        assert_eq!(
            one.dir().unwrap().file_name().unwrap(),
            "runs.db.owners",
            "the directory is named after the file"
        );
        assert_eq!(two.ended("engine_a"), Liveness::Unknown, "no file yet");
        one.register("engine_a").unwrap();
        assert_eq!(one.ended("engine_a"), Liveness::Alive, "its own owner");
        assert_eq!(two.ended("engine_a"), Liveness::Alive, "another store's");
        assert!(matches!(
            two.register("engine_a"),
            Err(StoreError::Rejected(_))
        ));
        // Closed while it still holds a lease: the file stays, unlocked.
        one.close(|_| true);
        assert_eq!(two.ended("engine_a"), Liveness::Ended);
        assert_eq!(
            two.ended("engine_a"),
            Liveness::Ended,
            "checking changes nothing"
        );
        // A sweep keeps it while the lease is there, and removes it once it is not.
        two.sweep(|_| true);
        assert_eq!(two.ended("engine_a"), Liveness::Ended);
        two.sweep(|_| false);
        assert_eq!(two.ended("engine_a"), Liveness::Unknown);
        // Closed without a lease: the file goes.
        two.register("engine_b").unwrap();
        assert!(two.dir().unwrap().join("engine_b.lock").exists());
        two.close(|_| false);
        assert!(!two.dir().unwrap().join("engine_b.lock").exists());
    }

    /// An owner has ended once its store is closed, also while a process that is being started
    /// still has the lock file (here a second handle on the same open file stands for it).
    /// Revert check: without the explicit unlock the owner still reads as alive.
    #[test]
    fn a_closed_owner_has_ended_although_a_child_still_has_its_file() {
        let (_dir, database) = database();
        let one = Owners::new(&database);
        let two = Owners::new(&database);
        one.register("engine_a").unwrap();
        let child = one.held()["engine_a"]
            .as_ref()
            .unwrap()
            .0
            .try_clone()
            .unwrap();
        assert_eq!(two.ended("engine_a"), Liveness::Alive);
        one.close(|_| true);
        assert_eq!(two.ended("engine_a"), Liveness::Ended);
        two.register("engine_a").unwrap();
        // The child's end does not take the new holder's lock away.
        drop(child);
        assert_eq!(one.ended("engine_a"), Liveness::Alive);
    }

    /// A database file in a new directory.
    fn database() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::TempDir::new().unwrap();
        let database = dir.path().join("runs.db");
        std::fs::write(&database, b"").unwrap();
        (dir, database)
    }

    /// Leave an unlocked file of `owner`, as a store of that owner that closed while it held a
    /// lease does.
    fn left_behind(database: &Path, owner: &str) {
        let earlier = Owners::new(database);
        earlier.register(owner).unwrap();
        earlier.close(|_| true);
    }

    // S8P2-ROBUST-04: every way of going on without the lock leaves no unlocked file of the
    // owner, which would prove to every other store that the owner ended while it holds leases.
    #[test]
    fn an_owner_registered_without_its_lock_never_reads_as_ended() {
        let (_dir, database) = database();
        let other = Owners::new(&database);
        for (index, (case, fault, earlier)) in [
            ("the lock fails", Fault::LockFails, false),
            (
                "the lock fails, over a file left behind",
                Fault::LockFails,
                true,
            ),
            (
                "the open fails, over a file left behind",
                Fault::OpenFails,
                true,
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let owner = format!("engine_{index}");
            if earlier {
                left_behind(&database, &owner);
                assert_eq!(other.ended(&owner), Liveness::Ended, "{case}: set up");
            }
            let store = Owners::new(&database);
            store.inject(&[fault]);
            store.register(&owner).unwrap();
            assert_eq!(other.ended(&owner), Liveness::Unknown, "{case}");
            assert_eq!(store.ended(&owner), Liveness::Alive, "{case}: its own");
            // The owner stays without its lock: registering again (before a later lease) makes
            // no file, which would be there, unlocked, until it is locked.
            store.register(&owner).unwrap();
            assert!(!store.dir().unwrap().join(format!("{owner}.lock")).exists());
            assert_eq!(other.ended(&owner), Liveness::Unknown, "{case}: again");
            store.close(|_| true);
            assert_eq!(other.ended(&owner), Liveness::Unknown, "{case}: closed");
        }
    }

    #[test]
    fn an_owner_beyond_the_table_removes_a_file_left_behind() {
        let (_dir, database) = database();
        let store = Owners::new(&database);
        store
            .held()
            .extend((0..MAX_HELD_OWNERS).map(|index| (format!("engine_{index}"), None)));
        left_behind(&database, "engine_late");
        let other = Owners::new(&database);
        assert_eq!(other.ended("engine_late"), Liveness::Ended);
        store.register("engine_late").unwrap();
        assert_eq!(other.ended("engine_late"), Liveness::Unknown);
        assert!(
            !store.held().contains_key("engine_late"),
            "the table is bounded"
        );
    }

    #[test]
    fn a_lock_held_for_a_moment_is_waited_for_and_one_held_throughout_is_refused() {
        let (_dir, database) = database();
        let store = Owners::new(&database);
        let other = Owners::new(&database);
        // Held at every attempt but the last (a check or a sweep of another store): the last
        // one takes it.
        store.inject(&vec![Fault::Busy; LOCK_ATTEMPTS as usize]);
        store.register("engine_a").unwrap();
        assert_eq!(other.ended("engine_a"), Liveness::Alive);
        // Held at every attempt: refused, and nothing is remembered.
        store.inject(&vec![Fault::Busy; LOCK_ATTEMPTS as usize + 1]);
        assert!(matches!(
            store.register("engine_b"),
            Err(StoreError::Rejected(_))
        ));
        store.register("engine_b").unwrap();
        assert_eq!(other.ended("engine_b"), Liveness::Alive);
    }
}
