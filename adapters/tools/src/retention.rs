//! Retention of a state directory: releasing a run's workspaces through the trash, and
//! garbage collection of the shared object store (contracts P7, section 10.3).
//!
//! * **Release.** A run's directory is renamed into `<state>/trash` (atomic, both directories
//!   flushed), then removed. A removal a crash interrupted is finished by the next start of a
//!   provider or the next collection, which empty the trash first.
//! * **Collection.** For every partition `<state>/roots/<rk>` whose lock it can take exclusively
//!   (a partition held by a snapshot or a read is skipped and counted busy), it reads every use
//!   marker of every run (`<state>/runs/*/revisions/*.json`) after taking the locks, then deletes
//!   the manifests no marker names, the objects no marker names and the temporary files of
//!   interrupted writes. Writers hold the shared lock from their first object to their marker,
//!   so nothing a live run or a source open uses is ever deleted. A crash during the deletions
//!   leaves some orphans, which the next collection deletes.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::filter::TEMP_PREFIX;
use crate::fsutil::{self, FileLock, LockKind};
use crate::objects::{self, FailAfter, LOCK_FILE};

/// The directory of a state directory that holds the partitions of the object store.
pub(crate) const ROOTS_DIR: &str = "roots";

/// The directory of a state directory that holds the runs.
pub(crate) const RUNS_DIR: &str = "runs";

/// The directory of a state directory that released runs pass through.
pub(crate) const TRASH_DIR: &str = "trash";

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

/// Move the directory `dir` of a run into the trash, then remove it. `Ok` when there is no
/// such directory.
pub(crate) fn release(state: &Path, dir: &Path, hook: Option<&FailAfter>) -> io::Result<()> {
    match fs::symlink_metadata(dir) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
        Ok(_) => {}
    }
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
        Err(_) if !entry.exists() => Ok(()),
        other => other,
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
    let mut held: Vec<(PathBuf, FileLock)> = Vec::new();
    let entries = match fs::read_dir(state.join(ROOTS_DIR)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(report),
        other => other?,
    };
    for entry in entries {
        let entry = entry?;
        let is_partition =
            entry.file_type()?.is_dir() && entry.file_name().to_str().is_some_and(valid_root_key);
        if !is_partition {
            continue;
        }
        match fsutil::try_lock_file(&entry.path().join(LOCK_FILE), LockKind::Exclusive) {
            Ok(Some(lock)) => held.push((entry.path(), lock)),
            // Held by a snapshot or a read, or locks are not available on this file system:
            // nothing is deleted there.
            Ok(None) | Err(_) => report.busy += 1,
        }
    }
    if held.is_empty() {
        return Ok(report);
    }
    // Only now, with the locks held: a marker written before them is seen, and no writer of a
    // held partition can write one until they are released.
    let live = live(state)?;
    for (partition, _lock) in &held {
        sweep(partition, &live, hook, &mut report)?;
        report.partitions += 1;
    }
    Ok(report)
}

/// The manifests and objects the markers of every run name.
fn live(state: &Path) -> io::Result<Live> {
    let mut live = Live::default();
    let runs = match fs::read_dir(state.join(RUNS_DIR)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(live),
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
            if name.starts_with(TEMP_PREFIX) || !name.ends_with(".json") {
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
    Ok(live)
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
