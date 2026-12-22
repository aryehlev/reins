//! Retention of a state directory: releasing a run's workspaces through the trash, and
//! garbage collection of the shared object store (contracts P7, section 10.3).
//!
//! * **Release.** A run's directory is renamed into `<state>/trash` (atomic, both directories
//!   flushed), then removed. A removal a crash interrupted is finished by the next start of a
//!   provider or the next collection, which empty the trash first. A run is not released
//!   while an open of one of its workspaces holds its lock.
//! * **Collection.** First, holding no lock, it reads every use marker of every run
//!   (`<state>/runs/*/revisions/*.json`) once. A marker is named by its revision, and a revision
//!   identifier is the digest of its content, so a marker of a given name always names the same
//!   manifest and objects: what was read stays true. Then it takes the partitions
//!   `<state>/roots/<rk>` one at a time: with a partition's lock held exclusively (a partition held
//!   by a snapshot or a read is skipped and counted busy), it lists the markers again, reads only
//!   those whose names it has not seen (written since), and deletes from that partition the
//!   manifests no marker names, the objects no marker names and the temporary files of
//!   interrupted writes; then it releases the lock before the next partition. Writers hold the
//!   shared lock from their first object to their marker, so nothing a live run or a source open
//!   uses is ever deleted, and a snapshot of one partition waits at most for the collection of
//!   that one partition, never for the reading of the markers. A crash during the deletions
//!   leaves some orphans, which the next collection deletes.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::Path;

use crate::filter::TEMP_PREFIX;
use crate::fsutil::{self, LockKind};
use crate::objects::{self, FailAfter, LOCK_FILE};

/// The directory of a state directory that holds the partitions of the object store.
pub(crate) const ROOTS_DIR: &str = "roots";

/// The directory of a state directory that holds the runs.
pub(crate) const RUNS_DIR: &str = "runs";

/// The directory of a state directory that holds the lock files of claimed runs: beside the runs,
/// because a release moves a run's directory away while its identifier is claimed.
pub(crate) const CLAIMS_DIR: &str = "claims";

/// The directory of a state directory that released runs pass through.
pub(crate) const TRASH_DIR: &str = "trash";

/// The directory of a run's directory that holds the lock files of its workspaces' opens.
pub(crate) const OPENING_DIR: &str = "opening";

/// The file of a run's directory that names the partition of its first workspace.
pub(crate) const ROOT_FILE: &str = "root";

/// The partition key of workspaces without a root.
pub(crate) const NO_ROOT: &str = "none";

/// Whether `key` is a partition key: 32 lowercase hexadecimal digits, or [`NO_ROOT`].
pub(crate) fn valid_root_key(key: &str) -> bool {
    key == NO_ROOT
        || (key.len() == 32
            && key
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
}

/// What [`DirWorkspaces::collect_garbage`](crate::workspace::DirWorkspaces::collect_garbage)
/// did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct GcReport {
    /// Partitions collected.
    pub partitions: usize,
    /// Partitions skipped because a snapshot or a read held them (or their lock could not be
    /// taken); the next collection tries them again.
    pub busy: usize,
    /// Manifests deleted.
    pub manifests: usize,
    /// Objects deleted.
    pub objects: usize,
    /// Temporary files of interrupted writes deleted.
    pub temporaries: usize,
    /// Entries removed from the trash.
    pub trash: usize,
}

/// Remove what released runs left in the trash; returns how many entries went. Best effort:
/// an entry that cannot be removed now stays for the next time.
pub(crate) fn empty_trash(state: &Path) -> usize {
    let Ok(entries) = fs::read_dir(state.join(TRASH_DIR)) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let gone = match entry.file_type() {
            Ok(kind) if kind.is_dir() => fsutil::remove_tree(&path),
            _ => fs::remove_file(&path),
        };
        if gone.is_ok() || !path.exists() {
            removed += 1;
        }
    }
    removed
}

/// Fail with `WouldBlock` while an open is at work below `dir`, the directory of a run. One that
/// nobody waits for any more goes on to the end of its step (a copy, a scan), and what it writes
/// after the run's directory is gone would come back under the run's name, with nobody to remove
/// it. The locks are only tried, not kept: a run can have more workspaces than a process may have
/// files open, and who releases a run opens none of it at the same time. A sandboxed worker may
/// write in the run's directory: what no open left there (a link, a directory, a file nobody may
/// open) is passed over, or the run could never be released.
fn check_opens_ended(dir: &Path) -> io::Result<()> {
    use io::ErrorKind::{NotFound, PermissionDenied};
    let opening = dir.join(OPENING_DIR);
    if !fs::symlink_metadata(&opening).is_ok_and(|found| found.is_dir()) {
        return Ok(());
    }
    let files = match fs::read_dir(&opening) {
        Err(error) if matches!(error.kind(), NotFound | PermissionDenied) => return Ok(()),
        other => other?,
    };
    for file in files {
        let file = file?;
        if !file.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        match fsutil::try_lock_file(&file.path(), LockKind::Exclusive) {
            Ok(Some(_ended)) => {}
            Ok(None) => {
                let reason = "a workspace of it is still being opened";
                return Err(io::Error::new(io::ErrorKind::WouldBlock, reason));
            }
            // `NotFound`: somebody else released the run meanwhile.
            Err(error) if matches!(error.kind(), NotFound | PermissionDenied) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Move the directory `dir` of a run into the trash, then remove it. `Ok(true)` when it was
/// moved, `Ok(false)` when there is no such directory (nothing to release); `WouldBlock` while
/// an open is at work there.
pub(crate) fn release(state: &Path, dir: &Path, hook: Option<&FailAfter>) -> io::Result<bool> {
    match fs::symlink_metadata(dir) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
        Ok(_) => {}
    }
    check_opens_ended(dir)?;
    let trash = state.join(TRASH_DIR);
    fsutil::create_dirs(&trash)?;
    // Named apart from the run: an encoded run identifier can fill a whole file name.
    let entry = trash.join(fsutil::unique());
    objects::before(hook, "trash")?;
    fsutil::rename_retrying(dir, &entry)?;
    if let Some(runs) = dir.parent() {
        fsutil::sync_dir(runs)?;
    }
    fsutil::sync_dir(&trash)?;
    objects::before(hook, "trash_remove")?;
    match fsutil::remove_tree(&entry) {
        // Another process emptied the trash meanwhile.
        Err(_) if !entry.exists() => Ok(true),
        other => other.map(|()| true),
    }
}

/// What the markers of every run name.
#[derive(Default)]
struct Live {
    /// Manifest file names (`<encoded revision>.json`).
    manifests: HashSet<String>,
    /// Object digests (hexadecimal).
    objects: HashSet<String>,
}

/// Collect the garbage of the object store under `state` (see the module documentation).
pub(crate) fn collect(state: &Path, hook: Option<&FailAfter>) -> io::Result<GcReport> {
    let mut report = GcReport {
        trash: empty_trash(state),
        ..GcReport::default()
    };
    let entries = match fs::read_dir(state.join(ROOTS_DIR)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(report),
        other => other?,
    };
    let mut partitions = Vec::new();
    for entry in entries {
        let entry = entry?;
        let is_partition =
            entry.file_type()?.is_dir() && entry.file_name().to_str().is_some_and(valid_root_key);
        if is_partition {
            partitions.push(entry.path());
        }
    }
    if partitions.is_empty() {
        return Ok(report);
    }
    // Every marker, read with no lock held: the long part of a collection never makes a
    // snapshot wait.
    let mut live = Live::default();
    read_markers(state, &mut live)?;
    for partition in partitions {
        let _lock = match fsutil::try_lock_file(&partition.join(LOCK_FILE), LockKind::Exclusive) {
            Ok(Some(lock)) => lock,
            // Held by a snapshot or a read, or locks are not available on this file system:
            // nothing is deleted there.
            Ok(None) | Err(_) => {
                report.busy += 1;
                continue;
            }
        };
        // Only now, with the lock held: a marker written before it is seen, and no writer of
        // this partition can write one until it is released. Markers already read are not read
        // again (a name always names the same manifest).
        read_markers(state, &mut live)?;
        sweep(&partition, &live, hook, &mut report)?;
        report.partitions += 1;
    }
    Ok(report)
}

/// Add to `live` what the markers of every run name, reading only the markers whose names it
/// does not hold yet.
fn read_markers(state: &Path, live: &mut Live) -> io::Result<()> {
    let runs = match fs::read_dir(state.join(RUNS_DIR)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        other => other?,
    };
    for run in runs {
        let run = run?;
        let markers = match fs::read_dir(run.path().join("revisions")) {
            Ok(markers) => markers,
            // No markers, or a run released meanwhile: it uses nothing.
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) if error.kind() == io::ErrorKind::NotADirectory => continue,
            Err(error) => return Err(error),
        };
        for marker in markers {
            let marker = match marker {
                Ok(marker) => marker,
                Err(error) if error.kind() == io::ErrorKind::NotFound => break,
                Err(error) => return Err(error),
            };
            let name = marker.file_name().to_string_lossy().into_owned();
            if name.starts_with(TEMP_PREFIX)
                || !name.ends_with(".json")
                || live.manifests.contains(&name)
            {
                continue;
            }
            let manifest = objects::read_manifest(&marker.path(), None).map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!(
                        "garbage collection stopped: the marker {} cannot be read: {error}",
                        marker.path().display()
                    ),
                )
            })?;
            if let Some(manifest) = manifest {
                live.objects
                    .extend(manifest.into_values().map(|item| item.hex));
                live.manifests.insert(name);
            }
        }
    }
    Ok(())
}

/// Delete what no marker names from one partition, manifests first.
fn sweep(
    partition: &Path,
    live: &Live,
    hook: Option<&FailAfter>,
    report: &mut GcReport,
) -> io::Result<()> {
    for entry in read_dir_if_any(&partition.join("revisions"))? {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(TEMP_PREFIX) {
            remove_file(&entry.path(), &mut report.temporaries)?;
        } else if !live.manifests.contains(&name) {
            objects::before(hook, "gc_manifest")?;
            remove_file(&entry.path(), &mut report.manifests)?;
        }
    }
    for fan in read_dir_if_any(&partition.join("objects"))? {
        let prefix = fan.file_name().to_string_lossy().into_owned();
        if !fan.file_type()?.is_dir() {
            if prefix.starts_with(TEMP_PREFIX) {
                remove_file(&fan.path(), &mut report.temporaries)?;
            }
            continue;
        }
        for entry in read_dir_if_any(&fan.path())? {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(TEMP_PREFIX) {
                remove_file(&entry.path(), &mut report.temporaries)?;
            } else if !live.objects.contains(&format!("{prefix}{name}")) {
                objects::before(hook, "gc_object")?;
                remove_file(&entry.path(), &mut report.objects)?;
            }
        }
        // Only when it is empty.
        let _ = fs::remove_dir(fan.path());
    }
    Ok(())
}

fn read_dir_if_any(dir: &Path) -> io::Result<Vec<fs::DirEntry>> {
    match fs::read_dir(dir) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        other => other?.collect(),
    }
}

fn remove_file(path: &Path, count: &mut usize) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => {
            *count += 1;
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}
