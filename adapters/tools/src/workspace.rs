//! Workspaces on real directories: `local` (in place) and `disposable` (a private copy).
//!
//! [`DirWorkspaces`] implements core's `WorkspaceProvider` for the two kinds version 1 defines;
//! [`DirWorkspace`] implements `Workspace`.
//!
//! * **Content** is what [`crate::filter`] admits under the root: `.gitignore` and the default
//!   ignore list apply, `.git` never counts. Files git tracks count even when an ignore rule
//!   matches them: when the root is a git repository, opening a workspace adds them to the
//!   option `keep` (from `git ls-files`). A change that would make a file stop counting (writing
//!   an ignored path, or an ignore rule that excludes existing files) is undone and refused.
//! * **Revisions** are content-addressed ([`crate::objects`]): `rev_<sha256 of the manifest>`,
//!   so equal identifiers denote identical content, across workspaces, runs and processes.
//!   They are computed incrementally: a file is hashed again only when its size, times, inode
//!   or mode changed, or when it was modified so recently that a later change could keep the
//!   same timestamps.
//! * **Snapshots**: the content of every revision a workspace computed is kept in the object
//!   store of the provider's state directory, one partition per root
//!   (`<state>/roots/<key>`, shared by every run over that root), and the run marks the
//!   revisions it uses (`<state>/runs/<run>/revisions`). So `diff`, `read_at` and
//!   `list_entries` work from any earlier revision of the run, or of another run over the same
//!   root, also after a restart; a revision of another root is `not_found`. This costs disk
//!   space equal to the distinct content seen: [`DirWorkspaces::remove_run`] releases a run
//!   (through `<state>/trash`) and [`DirWorkspaces::collect_garbage`] then deletes what no run
//!   marks any more, under the partition's lock.
//! * **Revision sources**: a workspace opened with `OpenWorkspace::source` starts from a
//!   revision of another run over the same root: the opening run marks the revision first, then
//!   the content is written from the store into a temporary directory renamed into place.
//! * **Discards** ([`WorkspaceProvider::discard`]) store a tombstone, then delete the copy;
//!   a discarded workspace reopens as a `DiscardedWorkspace`.
//! * **Changes** go through [`Workspace::write`], [`Workspace::apply_diff`] and
//!   [`Workspace::revert`]: paths are confined ([`crate::path`]), base hashes are checked first
//!   (`stale_revision`, nothing changed), every new file is written to a temporary file and
//!   renamed into place. A change names the paths it writes exactly (never through a symbolic
//!   link), and links it creates must resolve inside the root against the result of the change.
//! * **Disposable** workspaces copy the content into `<state>/runs/<run>/workspaces/<id>/tree`.
//!   The original is never written. When the root has a `.git` directory and `git` is
//!   available, the copy gets its own clone of the repository (`git clone --local
//!   --no-checkout`, its `origin` remote removed, the index reset to `HEAD`), so the read-only
//!   git tools see the same history and the same uncommitted changes; otherwise it has no git
//!   data. Ignored files (build output, `node_modules`) are not copied unless the
//!   specification sets `options.copy_ignored`; tracked files and entries skipped for their
//!   names ([`DirWorkspace::skipped`]) are copied all the same. Symbolic links that point into
//!   the original are rewritten to point into the copy.
//! * **Forks** ([`Workspace::fork`]) are disposable copies of the current content.
//! * **Opens** that put content in place hold a lock file of the workspace until its metadata is
//!   stored; a [claim](WorkspaceProvider::claim) is a lock file of the run. Both exclude other
//!   processes too, are waited for without a thread and only for seconds, and an open that fails
//!   or is given up removes what it placed before its lock goes.
//!
//! Workspace specification options (`task.workspace.options`): `ignore` (array of extra
//! `.gitignore` lines), `default_ignores` (bool), `gitignore` (bool), `copy_ignored` (bool),
//! `git` (`"clone"` or `"none"`), `keep` (array of paths that count despite the ignore
//! rules). They are stored with the workspace, so a reopened workspace computes revisions under
//! the same rules.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io;
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use reins_core::call::CancelToken;
use reins_core::error::errors;
use reins_core::workspace::{
    in_prefix, listing_prefix, ConfirmFork, Diff, DiscardedWorkspace, EntryInfo, Listing,
    OpenWorkspace, RevisionSource, RunClaim, TreeKind, Workspace, WorkspaceProvider,
};
use reins_protocol::common::{BaseHashes, EffectClasses, WorkspaceKind, WorkspaceSpec};
use reins_protocol::ident::{Digest, RevisionId, RunId, WorkspaceId};
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::{json, Map, Value};

use crate::error;
use crate::exec::{Command, Executor};
use crate::filter::{self, EntryKind, Rules, TEMP_PREFIX};
use crate::fsutil::{self, FileLock, LockKind};
use crate::objects::{self, digest_of_hex, FailAfter, Item, Kind, Manifest, Objects};
use crate::path::{self, Access};
pub use crate::retention::GcReport;
use crate::retention::{self, valid_root_key, NO_ROOT, OPENING_DIR, ROOTS_DIR, ROOT_FILE};
use crate::vdiff::{self, Node, Tree};

/// How a disposable workspace gets git data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GitMode {
    /// Clone the root's repository into the copy when the root has a `.git` directory.
    Clone,
    /// Never copy git data.
    None,
}

/// Settings of a directory workspace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceOptions {
    /// Ignore rules (what counts as content).
    pub rules: Rules,
    /// Copy ignored files into a disposable workspace too (build caches, dependencies).
    pub copy_ignored: bool,
    /// Git data of disposable workspaces.
    pub git: GitMode,
}

impl Default for WorkspaceOptions {
    fn default() -> Self {
        Self {
            rules: Rules::default(),
            copy_ignored: false,
            git: GitMode::Clone,
        }
    }
}

impl WorkspaceOptions {
    /// These options with the members of a specification's `options` applied.
    pub fn merged(&self, options: Option<&Map<String, Value>>) -> Result<Self, ErrorObject> {
        let mut merged = self.clone();
        let Some(options) = options else {
            return Ok(merged);
        };
        let flag = |name: &str, value: &Value| {
            value
                .as_bool()
                .ok_or_else(|| error::config(format!("workspace option {name} must be a boolean")))
        };
        for (name, value) in options {
            match name.as_str() {
                "ignore" => {
                    let lines = value.as_array().ok_or_else(|| {
                        error::config("workspace option ignore must be an array of strings")
                    })?;
                    for line in lines {
                        let line = line.as_str().ok_or_else(|| {
                            error::config("workspace option ignore must be an array of strings")
                        })?;
                        merged.rules.extra.push(line.to_owned());
                    }
                }
                "keep" => {
                    let paths = value.as_array().ok_or_else(|| {
                        error::config("workspace option keep must be an array of paths")
                    })?;
                    for item in paths {
                        let path = item
                            .as_str()
                            .and_then(|text| path::normalize(text).ok())
                            .ok_or_else(|| {
                                error::config("workspace option keep must be an array of paths")
                            })?;
                        if !merged.rules.keep.contains(&path) {
                            merged.rules.keep.push(path);
                        }
                    }
                }
                "default_ignores" => merged.rules.default_ignores = flag(name, value)?,
                "gitignore" => merged.rules.gitignore = flag(name, value)?,
                "copy_ignored" => merged.copy_ignored = flag(name, value)?,
                "git" => {
                    merged.git = match value.as_str() {
                        Some("clone") => GitMode::Clone,
                        Some("none") => GitMode::None,
                        _ => {
                            return Err(error::config(
                                "workspace option git must be \"clone\" or \"none\"",
                            ))
                        }
                    }
                }
                other => return Err(error::config(format!("unknown workspace option {other:?}"))),
            }
        }
        Ok(merged)
    }

    fn to_json(&self) -> Value {
        json!({
            "ignore": self.rules.extra,
            "keep": self.rules.keep,
            "default_ignores": self.rules.default_ignores,
            "gitignore": self.rules.gitignore,
            "copy_ignored": self.copy_ignored,
            "git": match self.git { GitMode::Clone => "clone", GitMode::None => "none" },
        })
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What a file's metadata must still say for its cached digest to be trusted: size and
/// modification time everywhere; on Unix also the change time, the inode and the mode; on
/// Windows the creation time and the file attributes (the file index, Windows' inode, needs an
/// unstable API). What the key misses, the racy-time rehash and the reconciliation by content
/// catch.
#[derive(Clone, Debug, PartialEq, Eq)]
struct StatKey {
    size: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    ctime: (i64, i64),
    #[cfg(unix)]
    inode: (u64, u64),
    #[cfg(unix)]
    mode: u32,
    #[cfg(windows)]
    created: u64,
    #[cfg(windows)]
    attributes: u32,
}

impl StatKey {
    fn of(meta: &fs::Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        #[cfg(windows)]
        use std::os::windows::fs::MetadataExt;
        Self {
            size: meta.len(),
            modified: meta.modified().ok(),
            #[cfg(unix)]
            ctime: (meta.ctime(), meta.ctime_nsec()),
            #[cfg(unix)]
            inode: (meta.dev(), meta.ino()),
            #[cfg(unix)]
            mode: meta.mode(),
            #[cfg(windows)]
            created: meta.creation_time(),
            #[cfg(windows)]
            attributes: meta.file_attributes(),
        }
    }
}

/// A file modified less than this before it was hashed is hashed again next time: a change in
/// the same timestamp tick could otherwise go unnoticed.
const RACY: Duration = Duration::from_secs(2);

struct Cached {
    key: StatKey,
    hex: String,
    size: u64,
    racy: bool,
}

/// The blocking half of a directory workspace.
struct Core {
    root: PathBuf,
    rules: Rules,
    objects: Objects,
    cache: Mutex<HashMap<String, Cached>>,
    /// What the last scan left out of the content (names a diff cannot carry, special files).
    skipped: Mutex<Vec<String>>,
    /// Serializes scans and changes.
    op: Mutex<()>,
    /// The platform's rules.
    platform: PlatformRules,
    /// Whether the root's file system folds names (probed at open, or set by `platform`).
    folding: bool,
    /// With [`PlatformRules::manifest_modes`]: the paths whose last known kind is executable
    /// (from the manifest the workspace started from, every scan and every change).
    exec: Mutex<BTreeSet<String>>,
    /// With [`PlatformRules::manifest_modes`]: where `exec` is kept for a reopened workspace
    /// ([`MODES_FILE`] in the workspace's state directory), written after every change that
    /// changes it.
    modes: Option<PathBuf>,
    /// What `modes` held when it was last read or written here: a scan changes `exec` without
    /// writing it, so only a file that holds something else has news from another process.
    stored: Mutex<Option<BTreeSet<String>>>,
}

/// The file in a workspace's state directory that keeps, where modes come from the manifests,
/// the paths that are executable (a JSON array), so that a workspace reopened after a restart
/// computes the same revisions.
const MODES_FILE: &str = "modes.json";

/// The executable paths kept in `file`: `None` when there is no such file (or it is not a JSON
/// array of strings).
fn load_modes(file: &Path) -> Option<BTreeSet<String>> {
    let text = fs::read_to_string(file).ok()?;
    serde_json::from_str::<BTreeSet<String>>(&text).ok()
}

/// How a workspace treats what differs between platforms. [`PlatformRules::native`] (the
/// default) is this platform's; tests run the Windows rules on any platform with
/// [`PlatformRules::windows`] ([`DirWorkspacesBuilder::platform`]).
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlatformRules {
    /// Refuse paths with names Windows cannot hold (`validation_failed`, `data.reason`
    /// `windows_name`).
    pub windows_names: bool,
    /// Whether the file system folds names; `None` probes it when a workspace is opened.
    pub name_folding: Option<bool>,
    /// File modes come from the manifests, not from the file system (which has no mode bits): a
    /// file keeps the kind it last had in the workspace, a new file is not executable.
    pub manifest_modes: bool,
    /// Changes may create symbolic links (otherwise `validation_failed`, `data.reason`
    /// `links_unsupported`).
    pub links: bool,
}

impl PlatformRules {
    /// The rules of the platform this is compiled for: on Windows names are checked, modes come
    /// from the manifests and links are not created; folding is probed everywhere.
    pub fn native() -> Self {
        Self {
            windows_names: cfg!(windows),
            name_folding: None,
            manifest_modes: !cfg!(unix),
            links: cfg!(unix),
        }
    }

    /// The rules of Windows on NTFS (folding names), whatever the platform.
    pub fn windows() -> Self {
        Self {
            windows_names: true,
            name_folding: Some(true),
            manifest_modes: true,
            links: false,
        }
    }
}

impl Default for PlatformRules {
    fn default() -> Self {
        Self::native()
    }
}

/// Whether `error` is the refusal of a path that names an entry spelled differently on a file
/// system that folds names.
fn collided(error: &ErrorObject) -> bool {
    error.code == ErrorCode::ValidationFailed
        && error.data_member("reason").and_then(Value::as_str) == Some(error::NAME_COLLISION_REASON)
}

fn io_error(what: &str) -> impl Fn(io::Error) -> ErrorObject + '_ {
    move |error| error::io(what, &error)
}

/// The content of `path` at a revision is missing from the object store.
fn missing_snapshot(path: &str, error: &io::Error) -> ErrorObject {
    errors::internal(format!(
        "the snapshot of {path} is missing from the object store: {error}"
    ))
}

/// A failed read of the workspace path `rel`: `Ok` when there is no file (it was removed
/// meanwhile), `validation_failed` when it is not a regular file, `internal` otherwise.
fn read_failure(rel: &str, error: &io::Error) -> Result<(), ErrorObject> {
    if error.kind() == io::ErrorKind::NotFound {
        Ok(())
    } else if fsutil::is_not_regular(error) {
        Err(error::not_regular(rel))
    } else {
        Err(error::io(&format!("reading {rel}"), error))
    }
}

impl Core {
    fn rel(&self, path: &str) -> Result<String, ErrorObject> {
        let rel = path::normalize(path).map_err(|reason| error::bad_path(path, reason))?;
        if path::in_git_dir(&rel) {
            return Err(error::bad_path(
                path,
                "lies inside .git; use the git tools for repository data",
            ));
        }
        Ok(rel)
    }

    fn resolve(&self, rel: &str, access: Access) -> Result<PathBuf, ErrorObject> {
        self.platform_check(rel)?;
        path::resolve(&self.root, rel, access).map_err(|reason| error::bad_path(rel, reason))
    }

    /// The location of `rel` itself: parents are resolved (links followed inside the root),
    /// the last component is not followed.
    fn locate(&self, rel: &str) -> Result<PathBuf, ErrorObject> {
        self.platform_check(rel)?;
        let (parent, name) = match rel.rsplit_once('/') {
            Some((parent, name)) => (Some(parent), name),
            None => (None, rel),
        };
        let dir = match parent {
            Some(parent) => path::resolve(&self.root, parent, Access::Read)
                .map_err(|reason| error::bad_path(parent, reason))?,
            None => self.root.clone(),
        };
        Ok(dir.join(name))
    }

    /// The checks of the platform's rules on a normalized path: names Windows cannot hold, and on
    /// a file system that folds names, the exact on-disk spelling of every existing component.
    fn platform_check(&self, rel: &str) -> Result<(), ErrorObject> {
        if self.platform.windows_names {
            path::windows_names(rel).map_err(|reason| error::bad_path(rel, reason))?;
        }
        if self.folding {
            path::spelling(&self.root, rel, &mut path::Listings::new())
                .map_err(|collision| error::name_collision(&collision))?;
        }
        Ok(())
    }

    /// The kind of the regular file `rel` with metadata `meta`: from the mode bits, or with
    /// [`PlatformRules::manifest_modes`] the kind the workspace last recorded for the path.
    fn file_kind(&self, rel: &str, meta: &fs::Metadata) -> Kind {
        let executable = if self.platform.manifest_modes {
            lock(&self.exec).contains(rel)
        } else {
            fsutil::is_executable(meta)
        };
        if executable {
            Kind::Exec
        } else {
            Kind::File
        }
    }

    /// Record the kinds of a manifest (with [`PlatformRules::manifest_modes`]).
    fn record_kinds<'a>(&self, executable: impl Iterator<Item = &'a String>) {
        if self.platform.manifest_modes {
            *lock(&self.exec) = executable.cloned().collect();
        }
    }

    /// Take over the kinds another process stored since this one last read or wrote them (with
    /// [`PlatformRules::manifest_modes`]).
    fn reload_kinds(&self) {
        let _op = lock(&self.op);
        let Some(kept) = self.modes.as_deref().and_then(load_modes) else {
            return;
        };
        let news = lock(&self.stored).as_ref() != Some(&kept);
        if news {
            lock(&self.exec).clone_from(&kept);
            *lock(&self.stored) = Some(kept);
        }
    }

    fn scan(&self) -> Result<(RevisionId, Manifest), ErrorObject> {
        let _op = lock(&self.op);
        self.scan_locked()
    }

    /// Take the shared lock of the workspace's partition of the object store: garbage
    /// collection deletes nothing of it while the lock is held.
    fn lock_store(&self) -> Result<FileLock, ErrorObject> {
        self.objects
            .lock_shared()
            .map_err(io_error("locking the object store"))
    }

    /// A scan, with [`Core::op`] held: the partition's shared lock is held from the first object
    /// it stores to the marker of its revision, so that garbage collection cannot delete a fresh
    /// object that no marker names yet.
    fn scan_locked(&self) -> Result<(RevisionId, Manifest), ErrorObject> {
        let _store = self.lock_store()?;
        let scanned = self.scan_objects();
        if scanned.is_err() {
            // Digests cached for objects whose revision got no marker are not trusted: garbage
            // collection may delete those objects.
            lock(&self.cache).clear();
        }
        scanned
    }

    fn scan_objects(&self) -> Result<(RevisionId, Manifest), ErrorObject> {
        let walk = filter::walk(&self.root, &self.rules).map_err(errors::internal)?;
        *lock(&self.skipped) = walk
            .skipped
            .iter()
            .map(|skipped| skipped.path.clone())
            .collect();
        let now = SystemTime::now();
        let mut cache = lock(&self.cache);
        let mut manifest = Manifest::new();
        for entry in walk.entries {
            let item = match entry.kind {
                EntryKind::Link => {
                    let target = match fs::read_link(&entry.full) {
                        Ok(target) => target,
                        Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                        Err(error) => return Err(error::io("reading a link", &error)),
                    };
                    let bytes = fsutil::link_bytes(&target);
                    let hex = self
                        .objects
                        .put_bytes(&bytes)
                        .map_err(io_error("storing a snapshot"))?;
                    Item {
                        kind: Kind::Link,
                        hex,
                        size: bytes.len() as u64,
                    }
                }
                EntryKind::File => {
                    let meta = match fs::symlink_metadata(&entry.full) {
                        Ok(meta) => meta,
                        Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                        Err(error) => return Err(error::io("reading file metadata", &error)),
                    };
                    // Replaced by something else since the walk (a named pipe would block the
                    // read): left out, as the walk leaves special files out.
                    if !meta.is_file() {
                        lock(&self.skipped).push(entry.path.clone());
                        continue;
                    }
                    let kind = self.file_kind(&entry.path, &meta);
                    let key = StatKey::of(&meta);
                    let known = cache
                        .get(&entry.path)
                        .filter(|cached| cached.key == key && !cached.racy)
                        .map(|cached| (cached.hex.clone(), cached.size));
                    let (hex, size) = match known {
                        Some(known) => known,
                        None => {
                            let (hex, size) = match self.objects.put_file(&entry.full) {
                                Ok(stored) => stored,
                                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                                Err(error) if fsutil::is_not_regular(&error) => {
                                    lock(&self.skipped).push(entry.path.clone());
                                    continue;
                                }
                                Err(error) => {
                                    return Err(error::io(
                                        &format!("reading {}", entry.path),
                                        &error,
                                    ))
                                }
                            };
                            let after = fs::symlink_metadata(&entry.full)
                                .map(|meta| StatKey::of(&meta))
                                .ok();
                            let recent = meta
                                .modified()
                                .ok()
                                .and_then(|modified| now.duration_since(modified).ok())
                                .is_none_or(|age| age < RACY);
                            cache.insert(
                                entry.path.clone(),
                                Cached {
                                    key: after.clone().unwrap_or(key.clone()),
                                    hex: hex.clone(),
                                    size,
                                    racy: recent || after.as_ref() != Some(&key),
                                },
                            );
                            (hex, size)
                        }
                    };
                    Item { kind, hex, size }
                }
                EntryKind::Dir => continue,
            };
            manifest.insert(entry.path, item);
        }
        cache.retain(|path, _| manifest.contains_key(path));
        drop(cache);
        self.record_kinds(
            manifest
                .iter()
                .filter(|(_, item)| item.kind == Kind::Exec)
                .map(|(path, _)| path),
        );
        let revision = self
            .objects
            .save(&manifest)
            .map_err(io_error("storing a revision"))?;
        Ok((revision, manifest))
    }

    /// [`Core::resolve`] for a read: a path that names an entry spelled differently on a file
    /// system that folds names reads as absent (`None`), as it is absent from the manifest.
    fn resolve_read(&self, rel: &str) -> Result<Option<PathBuf>, ErrorObject> {
        match self.resolve(rel, Access::Read) {
            Err(error) if collided(&error) => Ok(None),
            other => other.map(Some),
        }
    }

    fn read(&self, path: &str) -> Result<Option<Vec<u8>>, ErrorObject> {
        let rel = self.rel(path)?;
        let Some(full) = self.resolve_read(&rel)? else {
            return Ok(None);
        };
        match fs::metadata(&full) {
            Ok(meta) if meta.is_dir() => return Ok(None),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error::io(&format!("reading {rel}"), &error)),
        }
        match fsutil::read_regular(&full) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) => read_failure(&rel, &error).map(|()| None),
        }
    }

    fn read_limited(&self, path: &str, limit: u64) -> Result<Option<(Vec<u8>, u64)>, ErrorObject> {
        use std::io::Read as _;
        let rel = self.rel(path)?;
        let Some(full) = self.resolve_read(&rel)? else {
            return Ok(None);
        };
        match fs::metadata(&full) {
            Ok(meta) if meta.is_dir() => return Ok(None),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error::io(&format!("reading {rel}"), &error)),
        }
        let (file, meta) = match fsutil::open_regular(&full) {
            Ok(opened) => opened,
            Err(error) => return read_failure(&rel, &error).map(|()| None),
        };
        let mut content = Vec::with_capacity(usize::try_from(meta.len().min(limit)).unwrap_or(0));
        file.take(limit)
            .read_to_end(&mut content)
            .map_err(|error| error::io(&format!("reading {rel}"), &error))?;
        Ok(Some((content, meta.len())))
    }

    /// The digest of the entry at `path` itself, as revisions and diffs see it: a symbolic link
    /// is hashed as its target (the bytes of the link), not as the file it points to, so the
    /// base and result digests of a change to a link are those of the link.
    fn hash(&self, path: &str) -> Result<Option<Digest>, ErrorObject> {
        let rel = self.rel(path)?;
        let full = match self.locate(&rel) {
            Err(error) if collided(&error) => return Ok(None),
            other => other?,
        };
        match fs::symlink_metadata(&full) {
            Ok(meta) if meta.is_dir() => return Ok(None),
            Ok(meta) if meta.file_type().is_symlink() => {
                let target = fs::read_link(&full).map_err(io_error("reading a link"))?;
                return Ok(Some(digest_of_hex(&fsutil::sha256_hex(
                    &fsutil::link_bytes(&target),
                ))));
            }
            Ok(meta) if !meta.is_file() => return Err(error::not_regular(&rel)),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error::io(&format!("reading {rel}"), &error)),
        }
        match fsutil::hash_file(&full) {
            Ok((hex, _)) => Ok(Some(digest_of_hex(&hex))),
            Err(error) => read_failure(&rel, &error).map(|()| None),
        }
    }

    fn list(&self) -> Result<Vec<String>, ErrorObject> {
        let walk = filter::walk(&self.root, &self.rules).map_err(errors::internal)?;
        Ok(walk.entries.into_iter().map(|entry| entry.path).collect())
    }

    /// The entries of the current content under `prefix` (checked), at most `limit`: kinds and
    /// sizes come from the entries' metadata (a link's size is that of its target), so no file
    /// is opened. The walk itself is complete (it sorts the whole content); only the listed
    /// entries are looked at.
    fn list_entries_now(&self, prefix: &str, limit: usize) -> Result<Listing, ErrorObject> {
        let walk = filter::walk(&self.root, &self.rules).map_err(errors::internal)?;
        let mut entries = Vec::new();
        let mut truncated = false;
        for entry in walk.entries {
            if entry.kind == EntryKind::Dir || !in_prefix(&entry.path, prefix) {
                continue;
            }
            let failed = |error: io::Error| error::io(&format!("reading {}", entry.path), &error);
            let meta = match fs::symlink_metadata(&entry.full) {
                Ok(meta) => meta,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(failed(error)),
            };
            let (kind, size) = if meta.file_type().is_symlink() {
                match fs::read_link(&entry.full) {
                    Ok(target) => (TreeKind::Link, fsutil::link_bytes(&target).len() as u64),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(failed(error)),
                }
            } else if meta.is_file() {
                (self.file_kind(&entry.path, &meta).tree_kind(), meta.len())
            } else {
                // Replaced by a special file since the walk: left out, as the walk leaves
                // special files out.
                continue;
            };
            if entries.len() == limit {
                truncated = true;
                break;
            }
            entries.push(EntryInfo::new(entry.path, kind, size));
        }
        Ok(Listing::new(entries, truncated))
    }

    /// The manifest of `revision` as this workspace reaches it: from its root's partition (any
    /// run of the state directory that worked on the same root), or from its own run's markers;
    /// `not_found` with `data.revision` otherwise. Call it with [`Core::lock_store`] held.
    fn manifest_at(&self, revision: &RevisionId) -> Result<Manifest, ErrorObject> {
        self.objects
            .load(revision)
            .map_err(io_error("reading a revision"))?
            .ok_or_else(|| errors::not_found("revision", "revision", revision.as_str()))
    }

    /// The entries of `revision` under `prefix` (checked), at most `limit`, from its manifest.
    fn list_entries_at(
        &self,
        revision: &RevisionId,
        prefix: &str,
        limit: usize,
    ) -> Result<Listing, ErrorObject> {
        let _store = self.lock_store()?;
        let manifest = self.manifest_at(revision)?;
        let mut entries = Vec::new();
        let mut truncated = false;
        // Every path under the prefix starts with it, and those are adjacent in byte order.
        let range = manifest.range::<str, _>((Bound::Included(prefix), Bound::Unbounded));
        for (path, item) in range.take_while(|(path, _)| path.starts_with(prefix)) {
            if !in_prefix(path, prefix) {
                continue;
            }
            if entries.len() == limit {
                truncated = true;
                break;
            }
            entries.push(EntryInfo::new(
                path.clone(),
                item.kind.tree_kind(),
                item.size,
            ));
        }
        Ok(Listing::new(entries, truncated))
    }

    /// At most `limit` bytes of `path` as it was at `revision`, with its whole size.
    fn read_at(
        &self,
        revision: &RevisionId,
        path: &str,
        limit: usize,
    ) -> Result<Option<(Vec<u8>, u64)>, ErrorObject> {
        let rel = self.rel(path)?;
        let _store = self.lock_store()?;
        let manifest = self.manifest_at(revision)?;
        let Some(item) = manifest.get(&rel) else {
            return Ok(None);
        };
        let content = self
            .objects
            .get_limited(&item.hex, u64::try_from(limit).unwrap_or(u64::MAX))
            .map_err(|error| missing_snapshot(&rel, &error))?;
        Ok(Some((content, item.size)))
    }

    /// The digest of `path` as it was at `revision` (from its manifest; no content is read).
    fn hash_at(&self, revision: &RevisionId, path: &str) -> Result<Option<Digest>, ErrorObject> {
        let rel = self.rel(path)?;
        let _store = self.lock_store()?;
        let manifest = self.manifest_at(revision)?;
        Ok(manifest.get(&rel).map(|item| digest_of_hex(&item.hex)))
    }

    /// The entry at `rel` itself (a link is not followed).
    fn node(&self, rel: &str) -> Result<Option<Node>, ErrorObject> {
        let full = self.locate(rel)?;
        let meta = match fs::symlink_metadata(&full) {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error::io(&format!("reading {rel}"), &error)),
        };
        if meta.file_type().is_symlink() {
            let target = fs::read_link(&full).map_err(io_error("reading a link"))?;
            return Ok(Some(Node {
                kind: Kind::Link,
                content: fsutil::link_bytes(&target),
            }));
        }
        if meta.is_dir() {
            return Err(error::bad_path(rel, "is a directory"));
        }
        if !meta.is_file() {
            return Err(error::not_regular(rel));
        }
        let content = match fsutil::read_regular(&full) {
            Ok(content) => content,
            Err(error) => return read_failure(rel, &error).map(|()| None),
        };
        Ok(Some(Node {
            kind: self.file_kind(rel, &meta),
            content,
        }))
    }

    fn write(&self, path: &str, content: Option<Vec<u8>>) -> Result<(), ErrorObject> {
        let rel = self.rel(path)?;
        let _op = lock(&self.op);
        let current = self.node(&rel)?;
        let mut tree = Tree::new();
        tree.insert(rel.clone(), current.clone());
        let next = content.map(|content| Node {
            kind: match &current {
                Some(node) if node.kind == Kind::Exec => Kind::Exec,
                _ => Kind::File,
            },
            content,
        });
        if matches!(
            current,
            Some(Node {
                kind: Kind::Link,
                ..
            })
        ) {
            return Err(error::bad_path(
                &rel,
                "is a symbolic link; change the file it points to instead",
            ));
        }
        let mut after = Tree::new();
        after.insert(rel, next);
        commit(self, &tree, &after)
    }

    /// Apply (or with `reverse`, undo) a diff after checking `expected` and the diff's own
    /// verification lines.
    fn apply(&self, text: &str, expected: &BaseHashes, reverse: bool) -> Result<(), ErrorObject> {
        let parsed = vdiff::parse(text).map_err(error::invalid)?;
        let parsed = if reverse {
            parsed.reversed().map_err(error::invalid)?
        } else {
            parsed
        };
        let _op = lock(&self.op);
        let mut stale = Vec::new();
        for (path, digest) in expected {
            let rel = self.rel(path)?;
            if self.hash(&rel)? != *digest {
                stale.push(rel);
            }
        }
        let mut before = Tree::new();
        for rel in parsed.paths() {
            if path::in_git_dir(&rel) {
                return Err(error::bad_path(&rel, "lies inside .git"));
            }
            let node = self.node(&rel)?;
            before.insert(rel, node);
        }
        if let Some(meta) = &parsed.meta {
            for file in &meta.files {
                let node = match before.get(&file.path) {
                    Some(node) => node.clone(),
                    None => self.node(&file.path)?,
                };
                let actual = node.as_ref().map(|node| fsutil::sha256_hex(&node.content));
                if actual != file.base && !stale.contains(&file.path) {
                    stale.push(file.path.clone());
                }
            }
        }
        if !stale.is_empty() {
            let (revision, _) = self.scan_locked()?;
            return Err(error::stale(stale, Some(&revision)));
        }
        let mut after = before.clone();
        vdiff::apply(&parsed, &mut after).map_err(error::invalid)?;
        if let Some(meta) = &parsed.meta {
            for file in &meta.files {
                let produced = after
                    .get(&file.path)
                    .cloned()
                    .flatten()
                    .map(|node| fsutil::sha256_hex(&node.content));
                if produced != file.result {
                    return Err(error::invalid(format!(
                        "the diff does not produce the content its verification line states for {}",
                        file.path
                    )));
                }
            }
        }
        commit(self, &before, &after)
    }

    fn diff(&self, from: &RevisionId) -> Result<Diff, ErrorObject> {
        let _store = self.lock_store()?;
        let base = self.manifest_at(from)?;
        let (revision, current) = self.scan()?;
        let mut old = BTreeMap::new();
        let mut new = BTreeMap::new();
        let paths: std::collections::BTreeSet<&String> =
            base.keys().chain(current.keys()).collect();
        for path in paths {
            let (before, after) = (base.get(path), current.get(path));
            if before == after {
                continue;
            }
            for (side, item) in [(&mut old, before), (&mut new, after)] {
                if let Some(item) = item {
                    let content = self
                        .objects
                        .get(&item.hex)
                        .map_err(|error| missing_snapshot(path, &error))?;
                    side.insert(
                        path.clone(),
                        Node {
                            kind: item.kind,
                            content,
                        },
                    );
                }
            }
        }
        let (text, files) =
            vdiff::produce(&old, &new, Some(from.as_str()), Some(revision.as_str()))
                .map_err(errors::internal)?;
        Ok(Diff {
            base_revision: from.clone(),
            revision,
            text,
            files,
        })
    }
}

/// Write the difference between `before` and `after` under `core`'s root: every new content is
/// staged in a temporary file first, then renamed into place; deletions come last. A failure
/// while staging changes nothing.
///
/// A change must not hide anything from the workspace's content: every file it writes must
/// count as content afterwards (not be excluded by the ignore rules), and every file that
/// counted before and that the change does not delete must still count (a `.gitignore` edit
/// may not exclude existing files). Otherwise the revision and the diff would miss state that
/// checks still see. Such a change is undone and refused with `validation_failed`.
fn commit(core: &Core, before: &Tree, after: &Tree) -> Result<(), ErrorObject> {
    let listed = |core: &Core| -> Result<std::collections::BTreeSet<String>, ErrorObject> {
        Ok(filter::walk(&core.root, &core.rules)
            .map_err(errors::internal)?
            .entries
            .into_iter()
            .map(|entry| entry.path)
            .collect())
    };
    let counted = listed(core)?;
    write_tree(
        &core.root,
        before,
        after,
        |rel| core.locate(rel),
        Links::Checked {
            create: core.platform.links,
        },
    )?;
    let counts = listed(core)?;
    let mut hidden: Vec<String> = Vec::new();
    for (rel, next) in after {
        let changed = before.get(rel).cloned().flatten().as_ref() != next.as_ref();
        if changed && next.is_some() && !counts.contains(rel) {
            hidden.push(rel.clone());
        }
    }
    for rel in &counted {
        let deleted = matches!(after.get(rel), Some(None));
        if !deleted && !counts.contains(rel) && !hidden.contains(rel) {
            hidden.push(rel.clone());
        }
    }
    if hidden.is_empty() {
        if core.platform.manifest_modes {
            let mut exec = lock(&core.exec);
            let mut changed = false;
            for (rel, next) in after {
                changed |= match next {
                    Some(node) if node.kind == Kind::Exec => exec.insert(rel.clone()),
                    _ => exec.remove(rel),
                };
            }
            if let (true, Some(file)) = (changed, &core.modes) {
                let text = serde_json::to_vec(&*exec).map_err(|error| {
                    errors::internal(format!("encoding the workspace's file modes: {error}"))
                })?;
                fsutil::atomic_write(file, &text, None)
                    .map_err(io_error("storing the workspace's file modes"))?;
                *lock(&core.stored) = Some(exec.clone());
            }
        }
        return Ok(());
    }
    write_tree(
        &core.root,
        after,
        before,
        |rel| core.locate(rel),
        Links::AsBefore,
    )
    .map_err(|error| {
        errors::internal(format!(
            "a change that hides files from the workspace's content could not be undone: {}",
            error.message
        ))
    })?;
    Err(errors::validation_failed(
        "input",
        format!(
            "the change would hide files from the workspace's content (excluded by its ignore \
             rules, so missing from revisions and diffs while commands still see them): {}",
            hidden.join(", ")
        ),
    )
    .with_data("files", hidden))
}

/// One entry a change writes or deletes.
struct Change<'a> {
    rel: &'a str,
    location: PathBuf,
    previous: Option<Node>,
    next: Option<&'a Node>,
}

/// The shared writer of [`commit`] and of the host's `apply_to`.
///
/// Before anything is written, every entry is located (its directories resolved without
/// leaving `root`) and the change as a whole is checked: no two entries may land on the same
/// location, no entry may replace a directory or lie beneath a file or link of the same change,
/// and every link it creates must have a relative target that leads inside `root` in the tree
/// as it will be afterwards ([`path::resolve_link`] with the change as its plan), so that links
/// created together cannot combine into a way out. While staging, each directory a file is
/// written into is checked again after it was created.
///
/// Where the platform's workspaces do not create symbolic links (Windows), a change that would
/// create one is refused with `links_unsupported` before anything is written.
pub(crate) fn apply_tree(
    root: &Path,
    before: &Tree,
    after: &Tree,
    locate: impl Fn(&str) -> Result<PathBuf, ErrorObject>,
) -> Result<(), ErrorObject> {
    write_tree(
        root,
        before,
        after,
        locate,
        Links::Checked {
            create: PlatformRules::native().links,
        },
    )
}

/// How [`write_tree`] treats the symbolic links a change creates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Links {
    /// Their targets must lead inside the root; with `create` false a change that creates one is
    /// refused (`links_unsupported`).
    Checked { create: bool },
    /// Put back exactly what was there before, links of the repository included, unchecked.
    AsBefore,
}

/// [`apply_tree`] with the treatment of links given.
fn write_tree(
    root: &Path,
    before: &Tree,
    after: &Tree,
    locate: impl Fn(&str) -> Result<PathBuf, ErrorObject>,
    links: Links,
) -> Result<(), ErrorObject> {
    let check_links = links != Links::AsBefore;
    let mut changes: Vec<Change<'_>> = Vec::new();
    for (rel, next) in after {
        let previous = before.get(rel).cloned().flatten();
        if previous.as_ref() == next.as_ref() {
            continue;
        }
        let location = locate(rel)?;
        // A change writes exactly the paths it names: through a directory link the path
        // policy and approvals saw would not be the path written.
        if location.strip_prefix(root).ok() != Some(Path::new(rel)) {
            return Err(error::bad_path(
                rel,
                "goes through a symbolic link; name the path it leads to instead",
            ));
        }
        changes.push(Change {
            rel,
            location,
            previous,
            next: next.as_ref(),
        });
    }
    let mut plan = path::Plan::new();
    for change in &changes {
        let planned = match change.next {
            None => path::Planned::Absent,
            Some(node) if node.kind == Kind::Link => {
                path::Planned::Link(fsutil::link_target(&node.content))
            }
            Some(_) => path::Planned::File,
        };
        if plan.insert(change.location.clone(), planned).is_some() {
            return Err(error::bad_path(
                change.rel,
                "names the same file as another path of the change",
            ));
        }
    }
    for change in &changes {
        let Some(node) = change.next else { continue };
        if let Ok(meta) = fs::symlink_metadata(&change.location) {
            if meta.is_dir() {
                return Err(error::bad_path(change.rel, "is a directory"));
            }
        }
        for ancestor in change.location.ancestors().skip(1) {
            if !ancestor.starts_with(root) || ancestor == root {
                break;
            }
            if matches!(
                plan.get(ancestor),
                Some(path::Planned::Link(_) | path::Planned::File)
            ) {
                return Err(error::bad_path(
                    change.rel,
                    "lies beneath a file or link the same change creates",
                ));
            }
        }
        if node.kind == Kind::Link && links == (Links::Checked { create: false }) {
            return Err(error::links_unsupported(change.rel));
        }
        if node.kind == Kind::Link && check_links {
            let target = fsutil::link_target(&node.content);
            if target.is_absolute() || target.as_os_str().is_empty() {
                return Err(error::bad_path(
                    change.rel,
                    "would become a symbolic link with an absolute or empty target",
                ));
            }
            let dir = change
                .location
                .parent()
                .ok_or_else(|| errors::internal("a file without a directory"))?;
            path::resolve_link(root, dir, &target, &plan).map_err(|reason| {
                error::bad_path(
                    change.rel,
                    format!("would become a symbolic link whose target {reason}"),
                )
            })?;
        }
    }

    let mut staged: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut deletions: Vec<PathBuf> = Vec::new();
    let cleanup = |staged: &[(PathBuf, PathBuf)]| {
        for (temp, _) in staged {
            let _ = fs::remove_file(temp);
        }
    };
    for change in &changes {
        let (rel, location) = (change.rel, &change.location);
        let Some(node) = change.next else {
            deletions.push(location.clone());
            continue;
        };
        let staged_one = (|| -> Result<PathBuf, ErrorObject> {
            let parent = location
                .parent()
                .ok_or_else(|| errors::internal("a file without a directory"))?;
            // Never the root itself: when it is gone, its run was released, and nobody would remove
            // what came back.
            let mut dir = root.to_path_buf();
            for name in Path::new(rel).parent().into_iter().flatten() {
                dir.push(name);
                fsutil::create_dir(&dir)
                    .map_err(|error| error::bad_path(rel, format!("cannot be created: {error}")))?;
            }
            // The directories were resolved without links; a link swapped in since then by
            // another process must not take the write elsewhere.
            let real = fs::canonicalize(parent)
                .map_err(|error| error::bad_path(rel, format!("cannot be created: {error}")))?;
            path::confined(root, &real).map_err(|reason| {
                error::bad_path(
                    rel,
                    format!("{reason}: its directory changed while the change was written"),
                )
            })?;
            if node.kind == Kind::Link {
                let target = fsutil::link_target(&node.content);
                let temp = fsutil::temp_beside(location);
                fsutil::symlink(&target, &temp).map_err(io_error("creating a link"))?;
                return Ok(temp);
            }
            // Keep the permission bits of a file whose kind does not change.
            let mode = match (&change.previous, fs::symlink_metadata(location)) {
                (Some(old), Ok(meta)) if old.kind == node.kind && meta.is_file() => {
                    permissions(&meta)
                }
                _ => node.kind.permissions(),
            };
            fsutil::stage(location, &node.content, Some(mode)).map_err(io_error("staging a file"))
        })();
        match staged_one {
            Ok(temp) => staged.push((temp, location.clone())),
            Err(error) => {
                cleanup(&staged);
                return Err(error);
            }
        }
    }
    for (index, (temp, location)) in staged.iter().enumerate() {
        if let Ok(meta) = fs::symlink_metadata(location) {
            if meta.is_dir() {
                cleanup(&staged[index..]);
                return Err(errors::internal(format!(
                    "{} became a directory while the change was written",
                    location.display()
                )));
            }
        }
        if let Err(error) = fsutil::rename_retrying(temp, location) {
            cleanup(&staged[index..]);
            return Err(errors::internal(format!(
                "the change was only partly written ({} of {} files): {error}",
                index,
                staged.len()
            )));
        }
    }
    for location in &deletions {
        match fs::remove_file(location) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(errors::internal(format!(
                    "the change was only partly written: cannot delete {}: {error}",
                    location.display()
                )))
            }
        }
        if let Some(parent) = location.parent() {
            fsutil::remove_empty_parents(root, parent.to_path_buf());
        }
    }
    // The renames and removals reach the disk with their directories (a directory that empty
    // parents removed is flushed through the nearest one that is left).
    let mut dirs: BTreeSet<PathBuf> = BTreeSet::new();
    for location in staged
        .iter()
        .map(|(_, location)| location)
        .chain(&deletions)
    {
        let mut dir = location.parent();
        while let Some(current) = dir {
            if current.is_dir() || !current.starts_with(root) {
                break;
            }
            dir = current.parent();
        }
        if let Some(dir) = dir.filter(|dir| dir.starts_with(root)) {
            dirs.insert(dir.to_path_buf());
        }
    }
    for dir in dirs {
        fsutil::sync_dir(&dir).map_err(|error| {
            errors::internal(format!(
                "the change was written but {} cannot be flushed to disk: {error}",
                dir.display()
            ))
        })?;
    }
    Ok(())
}

#[cfg(unix)]
fn permissions(meta: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o7777
}

#[cfg(not(unix))]
fn permissions(_meta: &fs::Metadata) -> u32 {
    0o644
}

/// State shared by a provider and every workspace it opened.
struct Shared {
    state: PathBuf,
    executor: Arc<Executor>,
    defaults: WorkspaceOptions,
    open: Mutex<HashMap<(String, String), Arc<DirWorkspace>>>,
    fallback: Option<Arc<dyn WorkspaceProvider>>,
    git_timeout: Duration,
    platform: PlatformRules,
    /// The test seam that counts and fails writes to the state directory.
    hook: Option<FailAfter>,
    /// Whether a garbage collection may find something to delete: from the start (what crashes
    /// and other processes left), after every release of a run, and after a collection that
    /// failed or found a partition busy.
    garbage: AtomicBool,
}

/// The key of the partition of the object store used by the workspaces over the canonical
/// directory `root`: the first 32 hexadecimal digits of the SHA-256 of its path.
fn root_key(root: &Path) -> String {
    fsutil::sha256_hex(root.as_os_str().as_encoded_bytes())[..32].to_owned()
}

impl Shared {
    fn run_dir(&self, run: &RunId) -> PathBuf {
        self.state
            .join(retention::RUNS_DIR)
            .join(fsutil::encode_name(run.as_str()))
    }

    /// The partition `rk` of the object store.
    fn partition(&self, rk: &str) -> PathBuf {
        self.state.join(ROOTS_DIR).join(rk)
    }

    /// The partition `rk` as the run `run` sees it.
    fn objects(&self, run: &RunId, rk: &str) -> Objects {
        Objects::partition(self.partition(rk), self.run_dir(run), self.hook.clone())
    }

    /// Count the write `point` (the test seam).
    fn before(&self, point: &'static str) -> io::Result<()> {
        objects::before(self.hook.as_ref(), point)
    }

    /// The partition key recorded for `run` (`<run>/root`), if any.
    fn run_root(&self, run: &RunId) -> Option<String> {
        let text = fs::read_to_string(self.run_dir(run).join(ROOT_FILE)).ok()?;
        let key = text.trim();
        valid_root_key(key).then(|| key.to_owned())
    }

    /// Record `rk` as the partition of `run`, at its first open (a later one keeps it).
    fn write_run_root(&self, run: &RunId, rk: &str) -> io::Result<()> {
        let dir = self.run_dir(run);
        let file = dir.join(ROOT_FILE);
        if file.is_file() {
            return Ok(());
        }
        self.before("root")?;
        fsutil::create_dirs(&dir)?;
        fsutil::atomic_write(&file, rk.as_bytes(), None)
    }

    /// The stored metadata of workspace `id` of `run`; `None` when there is none. Metadata of
    /// another run or workspace is refused ([`check_owner`]).
    fn read_meta(&self, run: &RunId, id: &WorkspaceId) -> Result<Option<Value>, ErrorObject> {
        let Some(stored) = self.stored_meta(run, id)? else {
            return Ok(None);
        };
        let meta = serde_json::from_slice(&stored)
            .map_err(|_| errors::internal(format!("the metadata of workspace {id} is corrupt")))?;
        check_owner(run, id, &meta)?;
        Ok(Some(meta))
    }

    fn stored_meta(&self, run: &RunId, id: &WorkspaceId) -> Result<Option<Vec<u8>>, ErrorObject> {
        match fs::read(self.workspace_dir(run, id).join("meta.json")) {
            Ok(stored) => Ok(Some(stored)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error::io("reading workspace metadata", &error)),
        }
    }

    /// The partition key of the workspace whose metadata is `meta`: as recorded, or for a
    /// workspace opened before partitions existed, its parent's (a fork), its root's (`local`),
    /// its origin's (a disposable copy), the run's, or [`NO_ROOT`].
    fn meta_root_key(&self, run: &RunId, meta: &Value) -> String {
        let mut meta = meta.clone();
        // A fork of a fork of ...: bounded, in case the metadata names a cycle.
        for _ in 0..64 {
            if let Some(key) = meta["root_key"].as_str().filter(|key| valid_root_key(key)) {
                return key.to_owned();
            }
            let parent = meta["parent"]
                .as_str()
                .and_then(|parent| WorkspaceId::new(parent).ok())
                .and_then(|parent| self.read_meta(run, &parent).ok().flatten());
            match parent {
                Some(parent) => meta = parent,
                None => break,
            }
        }
        let path = match meta["kind"].as_str() {
            Some("local") => meta["root"].as_str(),
            _ => meta["origin"].as_str(),
        };
        path.map(|path| root_key(Path::new(path)))
            .or_else(|| self.run_root(run))
            .unwrap_or_else(|| NO_ROOT.to_owned())
    }

    fn workspace_dir(&self, run: &RunId, id: &WorkspaceId) -> PathBuf {
        self.run_dir(run)
            .join("workspaces")
            .join(fsutil::encode_name(id.as_str()))
    }

    /// Take the lock under which workspace `id` of `run` gets its content, waiting a few seconds
    /// while another open of it (in this process or another) holds it. An open that puts content
    /// in place first clears what an interrupted one left, so two at once would delete each
    /// other's work. The lock file is beside the workspaces, not in the directory that is cleared,
    /// and goes with the run.
    async fn opening(
        self: &Arc<Self>,
        run: &RunId,
        id: &WorkspaceId,
    ) -> Result<Arc<Opening>, ErrorObject> {
        let dir = self.run_dir(run).join(OPENING_DIR);
        let name = fsutil::encode_name(id.as_str());
        let lock = fsutil::lock_soon(|| try_lock_in(&dir, &name))
            .await
            .map_err(not_locked(&format!("opening workspace {id} of run {run}")))?;
        Ok(Arc::new(Opening {
            shared: self.clone(),
            run: run.clone(),
            id: id.clone(),
            unfinished: AtomicBool::new(false),
            first: AtomicBool::new(false),
            lock,
        }))
    }

    /// The end of an open that put content in place: the workspace is kept as the open one of its
    /// key, or what the open placed is removed before its failure is returned. The lock goes last.
    async fn opened(
        &self,
        opening: Arc<Opening>,
        placed: Result<Arc<DirWorkspace>, ErrorObject>,
    ) -> Result<Arc<DirWorkspace>, ErrorObject> {
        match placed {
            Ok(workspace) => {
                let key = (opening.run.to_string(), opening.id.to_string());
                Ok(self.keep(key, workspace))
            }
            Err(error) => {
                let _ = tokio::task::spawn_blocking(move || drop(opening)).await;
                Err(error)
            }
        }
    }

    /// Keep `workspace` as the open one of its key, unless another open kept one meanwhile:
    /// then that one, so that everyone in this process shares it.
    fn keep(&self, key: (String, String), workspace: Arc<DirWorkspace>) -> Arc<DirWorkspace> {
        lock(&self.open).entry(key).or_insert(workspace).clone()
    }

    fn rules(&self, options: &WorkspaceOptions) -> Rules {
        let mut rules = options.rules.clone();
        rules.exclude_dirs = vec![self.state.clone()];
        rules
    }

    /// Run git for the copy that `opening` places; whether it succeeded. It runs to its end, and
    /// holds `opening` until then, also when the open is given up: another open of the workspace
    /// must not touch what git still writes.
    async fn git(&self, argv: &[&str], cwd: &Path, opening: &Arc<Opening>) -> bool {
        let mut full = vec![
            "git".to_owned(),
            "-c".to_owned(),
            "core.fsmonitor=false".to_owned(),
            "-c".to_owned(),
            "core.hooksPath=/dev/null".to_owned(),
        ];
        full.extend(argv.iter().map(|arg| (*arg).to_owned()));
        let command = Command::new(full, cwd)
            .timeout(self.git_timeout)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_CONFIG_NOSYSTEM", "1");
        let (executor, opening) = (self.executor.clone(), opening.clone());
        let step = tokio::spawn(async move {
            let output = executor.run(command, &CancelToken::new()).await;
            // The last to hold it removes the copy, which takes a while.
            let _ = tokio::task::spawn_blocking(move || drop(opening)).await;
            matches!(output, Ok(output) if output.success())
        });
        step.await.unwrap_or(false)
    }

    /// The files git tracks under `root` (the top directory of a repository) that `rules`
    /// leave out of the content: they count after all ([`Rules::keep`]), because git's ignore
    /// rules never apply to tracked files. Empty when git is not available or fails.
    async fn tracked_ignored(&self, root: &Path, rules: &Rules) -> Vec<String> {
        // Path lists of large repositories exceed the default output cap.
        let Ok(executor) = Executor::with_config(crate::exec::ExecConfig {
            max_output_bytes: 1 << 30,
            ..self.executor.config().clone()
        }) else {
            return Vec::new();
        };
        let safe = format!("safe.directory={}", path::for_git(root));
        let argv = [
            "git",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            &safe,
            "ls-files",
            "-z",
            "--cached",
        ];
        let command = Command::new(argv.iter().map(|arg| (*arg).to_owned()).collect(), root)
            .timeout(self.git_timeout)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");
        let output = match executor.run(command, &CancelToken::new()).await {
            Ok(output) if output.success() && !output.stdout.truncated() => output,
            _ => return Vec::new(),
        };
        let listed = output.stdout.bytes();
        let tracked: Vec<String> = listed
            .split(|byte| *byte == 0)
            .filter_map(|raw| std::str::from_utf8(raw).ok())
            .filter(|text| !text.is_empty())
            .filter(|text| path::normalize(text).ok().as_deref() == Some(*text))
            .map(str::to_owned)
            .collect();
        let (root, rules) = (root.to_path_buf(), rules.clone());
        tokio::task::spawn_blocking(move || {
            let Ok(walk) = filter::walk(&root, &rules) else {
                return Vec::new();
            };
            let counted: std::collections::HashSet<String> =
                walk.entries.into_iter().map(|entry| entry.path).collect();
            tracked
                .into_iter()
                .filter(|path| !counted.contains(path) && !path::in_git_dir(path))
                .filter(|path| {
                    fs::symlink_metadata(root.join(path))
                        .is_ok_and(|meta| meta.is_file() || meta.file_type().is_symlink())
                })
                .collect()
        })
        .await
        .unwrap_or_default()
    }

    /// Make `dst` a disposable copy of `src` (canonical): git data first, then the content, for
    /// the open `opening`. Whether the copy has git data.
    async fn copy(
        &self,
        src: &Path,
        dst: &Path,
        options: &WorkspaceOptions,
        opening: &Arc<Opening>,
    ) -> Result<bool, ErrorObject> {
        fsutil::remove_tree(dst).map_err(io_error("clearing a workspace"))?;
        let parent = dst
            .parent()
            .ok_or_else(|| errors::internal("a workspace without a directory"))?;
        fs::create_dir_all(parent).map_err(io_error("creating the state directory"))?;
        let mut cloned = false;
        if options.git == GitMode::Clone && src.join(".git").is_dir() {
            let (source, target) = (path::for_programs(src), path::for_programs(dst));
            let (source, target) = (source.to_string_lossy(), target.to_string_lossy());
            cloned = self
                .git(
                    &[
                        "clone",
                        "--quiet",
                        "--local",
                        "--no-checkout",
                        "--",
                        &source,
                        &target,
                    ],
                    parent,
                    opening,
                )
                .await;
            if cloned {
                self.git(
                    &["-C", &target, "remote", "remove", "origin"],
                    parent,
                    opening,
                )
                .await;
            } else {
                fsutil::remove_tree(dst).map_err(io_error("clearing a workspace"))?;
            }
        }
        fs::create_dir_all(dst).map_err(io_error("creating a workspace"))?;
        let (source, target) = (src.to_path_buf(), dst.to_path_buf());
        let rules = self.rules(options);
        let include_ignored = options.copy_ignored;
        let held = opening.clone();
        tokio::task::spawn_blocking(move || {
            let _held = held;
            copy_tree(&source, &target, &rules, include_ignored)
        })
        .await
        .map_err(|error| errors::internal(format!("copying the workspace failed: {error}")))?
        .map_err(|reason| errors::internal(format!("copying the workspace failed: {reason}")))?;
        if cloned {
            let target = path::for_programs(dst);
            let target = target.to_string_lossy();
            self.git(&["-C", &target, "reset", "--quiet"], parent, opening)
                .await;
        }
        Ok(cloned)
    }
}

/// Refuse the metadata `meta`, found where workspace `id` of `run` is kept, when it is another
/// workspace's: its directory is not cleared, reused or reopened for a run that did not make it.
fn check_owner(run: &RunId, id: &WorkspaceId, meta: &Value) -> Result<(), ErrorObject> {
    let named = |member: &str, name: &str| meta[member].as_str().unwrap_or(name).to_owned();
    let (owner, workspace) = (named("run", run.as_str()), named("id", id.as_str()));
    if owner != run.as_str() || workspace != id.as_str() {
        return Err(errors::internal(format!(
            "the directory of workspace {id} of run {run} holds workspace {workspace} of run {owner}"
        )));
    }
    Ok(())
}

/// Attempt to lock the file `name` in `dir`, both created when missing.
fn try_lock_in(dir: &Path, name: &str) -> io::Result<Option<FileLock>> {
    let taken = fsutil::create_dirs(dir)
        .and_then(|()| fsutil::try_lock_file(&dir.join(name), LockKind::Exclusive));
    match taken {
        // Its holder is removing the file, or a release the directory: free in a moment.
        Err(error)
            if error.kind() == io::ErrorKind::NotFound
                || cfg!(windows) && error.kind() == io::ErrorKind::PermissionDenied =>
        {
            Ok(None)
        }
        other => other,
    }
}

/// The error of a lock that was not taken: worth repeating when somebody else held it.
fn not_locked(what: &str) -> impl Fn(io::Error) -> ErrorObject + '_ {
    move |error| {
        let held = error.kind() == io::ErrorKind::WouldBlock;
        let error = error::io(what, &error);
        if held {
            error.with_retryable(true)
        } else {
            error
        }
    }
}

/// A workspace whose content is being put in place. Every step that can outlast a caller who goes
/// away (a git process, a copy, a scan) holds it, and whoever lets it go last ends it: when the
/// workspace was not finished, what was placed is removed, and only then the lock is released.
struct Opening {
    shared: Arc<Shared>,
    run: RunId,
    id: WorkspaceId,
    /// Whether the workspace's directory holds content of this open that is not a workspace yet.
    unfinished: AtomicBool,
    /// Whether this puts the first workspace of a run in place, which nobody has stored.
    first: AtomicBool,
    lock: FileLock,
}

impl Opening {
    /// Begin: an empty directory for the workspace. What is there was left by an open that did not
    /// finish, or by a run that was interrupted before it recorded the workspace.
    fn clear(&self) -> Result<PathBuf, ErrorObject> {
        let found = self.shared.stored_meta(&self.run, &self.id)?;
        if let Some(meta) = found.and_then(|stored| serde_json::from_slice(&stored).ok()) {
            check_owner(&self.run, &self.id, &meta)?;
        }
        lock(&self.shared.open).remove(&(self.run.to_string(), self.id.to_string()));
        self.unfinished.store(true, Ordering::SeqCst);
        let dir = self.shared.workspace_dir(&self.run, &self.id);
        fsutil::remove_tree(&dir).map_err(io_error("clearing a workspace"))?;
        fsutil::create_dirs(&dir).map_err(io_error("creating the state directory"))?;
        Ok(dir)
    }

    /// The metadata is stored: what was placed is a workspace.
    fn finish(&self) {
        self.unfinished.store(false, Ordering::SeqCst);
    }
}

impl Drop for Opening {
    fn drop(&mut self) {
        let run_dir = self.shared.run_dir(&self.run);
        let file = run_dir
            .join(OPENING_DIR)
            .join(fsutil::encode_name(self.id.as_str()));
        // A release waits for this. When somebody else took the run's directory away, the lock file
        // went with it: what is there now belongs to another open.
        if !*self.unfinished.get_mut() || !self.lock.is_at(&file) {
            return;
        }
        if self.shared.before("undo").is_err() {
            return;
        }
        let _ = fsutil::remove_tree(&self.shared.workspace_dir(&self.run, &self.id));
        // Perhaps nobody ever comes back to the run. Its use markers would keep the content of
        // the snapshot for good, so they go as well. The directory itself stays: the sandbox of a
        // worker that another start of the run opened may show it.
        if *self.first.get_mut() && fs::remove_dir(run_dir.join("workspaces")).is_ok() {
            let _ = fsutil::remove_tree(&run_dir.join("revisions"));
            let _ = fs::remove_file(run_dir.join(ROOT_FILE));
            self.shared.garbage.store(true, Ordering::SeqCst);
        }
    }
}

/// The lock file of a claimed run. It goes with the claim, so that a state directory does not
/// collect one for every run there ever was: whoever waits for it notices, and creates the next.
struct Claim {
    path: PathBuf,
    lock: Option<FileLock>,
}

impl Drop for Claim {
    fn drop(&mut self) {
        // Windows removes no file that is open, and refuses when the next claimant has it already.
        // Elsewhere the file goes while it is locked, or it could be the next claimant's.
        if cfg!(windows) {
            self.lock = None;
        }
        let _ = fs::remove_file(&self.path);
    }
}

/// Copy the content of `src` into `dst` (see the module documentation). Files and links the
/// walk leaves out of the content only for their names (a diff cannot carry them) are copied
/// too, so that commands see the same tree; they are not content of either side.
fn copy_tree(src: &Path, dst: &Path, rules: &Rules, include_ignored: bool) -> Result<(), String> {
    let walk = filter::walk_tree(src, rules, include_ignored)?;
    let skipped = walk.skipped.into_iter().filter_map(|skipped| {
        let relative = skipped.full.strip_prefix(src).ok()?.to_path_buf();
        Some((relative, skipped.kind?, skipped.full))
    });
    let entries = walk
        .entries
        .into_iter()
        .map(|entry| (PathBuf::from(&entry.path), entry.kind, entry.full));
    for (relative, kind, full) in entries.chain(skipped) {
        let target = dst.join(&relative);
        let parent = target.parent().unwrap_or(dst);
        let named = |error: io::Error| format!("{}: {error}", relative.display());
        match kind {
            EntryKind::Dir => fs::create_dir_all(&target).map_err(named)?,
            EntryKind::File => {
                fs::create_dir_all(parent).map_err(named)?;
                match fsutil::copy_regular(&full, &target) {
                    Ok(_) => {}
                    // No longer a regular file (a named pipe swapped in since the walk): left
                    // out, as the walk leaves special files out.
                    Err(error) if fsutil::is_not_regular(&error) => {}
                    Err(error) => return Err(named(error)),
                }
            }
            EntryKind::Link => {
                fs::create_dir_all(parent).map_err(named)?;
                let link = fs::read_link(&full).map_err(named)?;
                let retargeted = retarget(src, dst, &relative, &link);
                fsutil::symlink(&retargeted, &target).map_err(named)?;
            }
        }
    }
    Ok(())
}

/// Where a link of the original must point in the copy: links into the original point into
/// the copy instead, links elsewhere keep pointing where they pointed.
fn retarget(src: &Path, dst: &Path, link: &Path, target: &Path) -> PathBuf {
    let dir = link.parent().unwrap_or(Path::new(""));
    let resolved = if target.is_absolute() {
        path::lexical(target)
    } else {
        path::lexical(&src.join(dir).join(target))
    };
    if !target.is_absolute() {
        let in_copy = path::lexical(&dst.join(dir).join(target));
        if let (Ok(original), Ok(copied)) = (resolved.strip_prefix(src), in_copy.strip_prefix(dst))
        {
            if original == copied {
                return target.to_path_buf();
            }
        }
    }
    let canonical = fs::canonicalize(&resolved).unwrap_or_else(|_| resolved.clone());
    for candidate in [&resolved, &canonical] {
        if let Ok(inside) = candidate.strip_prefix(src) {
            return path::relative(&dst.join(dir), &dst.join(inside));
        }
    }
    resolved
}

/// A provider of `local` and `disposable` workspaces (other kinds go to an optional fallback
/// provider, or fail with `isolation_unavailable`).
///
/// It keeps its state under one directory:
///
/// * `roots/<rk>/`: the object store and manifests of every workspace over one root (`rk`, the
///   first 32 hexadecimal digits of the SHA-256 of the root's canonical path; a fork shares its
///   parent's), and the partition's `lock`;
/// * `runs/<run>/`: per run, `root` (its partition key), its use markers in `revisions/`, and per
///   workspace `workspaces/<id>/` with its metadata and (for disposable workspaces and forks)
///   its copy, and in `opening/` the lock files of the opens; run and workspace identifiers are
///   encoded as one file name each (`%XX` for everything but lowercase letters, digits, `_` and
///   `-`), a long one as `%%` and its SHA-256;
/// * `claims/<run>`: the lock file of a claimed run, outside the directory a release removes;
/// * `trash/`: released runs on their way out.
///
/// Engines in other processes reopen a run's workspaces through a provider over the same state
/// directory; the locks are those of one host (a state directory on a network file system shared
/// by several hosts is not supported).
#[derive(Clone)]
pub struct DirWorkspaces {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for DirWorkspaces {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DirWorkspaces")
            .field("state", &self.shared.state)
            .finish_non_exhaustive()
    }
}

/// Settings for [`DirWorkspaces`].
pub struct DirWorkspacesBuilder {
    state: PathBuf,
    executor: Arc<Executor>,
    defaults: WorkspaceOptions,
    fallback: Option<Arc<dyn WorkspaceProvider>>,
    git_timeout: Duration,
    platform: PlatformRules,
    hook: Option<FailAfter>,
}

impl DirWorkspacesBuilder {
    /// The executor used for `git` while copying repositories (default: a new [`Executor`]).
    #[must_use]
    pub fn executor(mut self, executor: Arc<Executor>) -> Self {
        self.executor = executor;
        self
    }

    /// Options every workspace starts from; a specification's `options` refine them.
    #[must_use]
    pub fn defaults(mut self, defaults: WorkspaceOptions) -> Self {
        self.defaults = defaults;
        self
    }

    /// A provider for every other workspace kind (for example `MemoryWorkspaces` for
    /// `x_memory`).
    #[must_use]
    pub fn fallback(mut self, fallback: Arc<dyn WorkspaceProvider>) -> Self {
        self.fallback = Some(fallback);
        self
    }

    /// How long cloning a repository into a disposable workspace may take (default 10 min).
    #[must_use]
    pub fn git_timeout(mut self, timeout: Duration) -> Self {
        self.git_timeout = timeout;
        self
    }

    /// The platform rules of every workspace (default [`PlatformRules::native`]); a test seam
    /// that runs another platform's rules here.
    #[doc(hidden)]
    #[must_use]
    pub fn platform(mut self, rules: PlatformRules) -> Self {
        self.platform = rules;
        self
    }

    /// A test seam that counts the writes to the state directory and fails them from a chosen
    /// one on ([`FailAfter`]).
    #[doc(hidden)]
    #[must_use]
    pub fn fail_after(mut self, hook: FailAfter) -> Self {
        self.hook = Some(hook);
        self
    }

    /// The provider. Creates the state directory, and empties its trash (runs whose release a
    /// crash interrupted).
    pub fn build(self) -> io::Result<DirWorkspaces> {
        fsutil::create_dirs(&self.state)?;
        let state = fs::canonicalize(&self.state)?;
        retention::empty_trash(&state);
        Ok(DirWorkspaces {
            shared: Arc::new(Shared {
                state,
                executor: self.executor,
                defaults: self.defaults,
                open: Mutex::new(HashMap::new()),
                fallback: self.fallback,
                git_timeout: self.git_timeout,
                platform: self.platform,
                hook: self.hook,
                garbage: AtomicBool::new(true),
            }),
        })
    }
}

impl DirWorkspaces {
    /// Settings for a provider that keeps its state under `state`.
    pub fn builder(state: impl Into<PathBuf>) -> DirWorkspacesBuilder {
        DirWorkspacesBuilder {
            state: state.into(),
            executor: Arc::new(Executor::new()),
            defaults: WorkspaceOptions::default(),
            fallback: None,
            git_timeout: Duration::from_secs(600),
            platform: PlatformRules::native(),
            hook: None,
        }
    }

    /// A provider with default settings that keeps its state under `state`.
    pub fn new(state: impl Into<PathBuf>) -> io::Result<Self> {
        Self::builder(state).build()
    }

    /// The state directory.
    pub fn state_dir(&self) -> &Path {
        &self.shared.state
    }

    /// The directory of `run` (`<state>/runs/<run>`, the run's identifier encoded as one file
    /// name): its workspace copies, use markers and metadata. It may not exist yet; whatever
    /// creates it ahead of the run's first workspace leaves the provider working as before.
    pub fn run_dir(&self, run: &RunId) -> PathBuf {
        self.shared.run_dir(run)
    }

    /// A workspace of a run, when this provider has it open.
    pub fn get(&self, run: &RunId, id: &WorkspaceId) -> Option<Arc<DirWorkspace>> {
        lock(&self.shared.open)
            .get(&(run.to_string(), id.to_string()))
            .cloned()
    }

    /// Delete every workspace copy, use marker and piece of metadata of a run (what
    /// [`WorkspaceProvider::release_run`] does): its directory is moved into the trash, then
    /// removed. The root of a `local` workspace is never touched. The objects and manifests the
    /// run used stay in their partition until [`collect_garbage`](Self::collect_garbage) finds
    /// no other run using them. Releasing a released run succeeds. `Ok(true)` when the run had a
    /// directory here, `Ok(false)` when there was nothing to release. While an open of one of its
    /// workspaces holds its lock, also one that was given up, the run is not released: the error's
    /// kind is `WouldBlock`, and a later call succeeds. A snapshot, which holds none, does not
    /// bring the run back.
    pub fn remove_run(&self, run: &RunId) -> io::Result<bool> {
        lock(&self.shared.open).retain(|(owner, _), _| owner != run.as_str());
        let released = retention::release(
            &self.shared.state,
            &self.shared.run_dir(run),
            self.shared.hook.as_ref(),
        );
        // After the release, so that a collection that starts later sees its markers gone.
        if !matches!(released, Ok(false)) {
            self.shared.garbage.store(true, Ordering::SeqCst);
        }
        released
    }

    /// Delete the objects and manifests no run uses any more, and empty the trash. A partition
    /// a snapshot or a read holds at the time is skipped ([`GcReport::busy`]); nothing a live
    /// run uses is ever deleted. The markers are read with no lock held, and each partition is
    /// locked only while it is swept, so a snapshot waits at most for one partition. Blocking:
    /// from async code call it through `tokio::task::spawn_blocking`.
    pub fn collect_garbage(&self) -> io::Result<GcReport> {
        self.shared.garbage.store(false, Ordering::SeqCst);
        let report = retention::collect(&self.shared.state, self.shared.hook.as_ref());
        if report.as_ref().map_or(true, |report| report.busy > 0) {
            self.shared.garbage.store(true, Ordering::SeqCst);
        }
        report
    }

    /// [`collect_garbage`](Self::collect_garbage) when this provider may have garbage to
    /// collect, `Ok(None)` otherwise: a provider has some from its creation (what crashes and
    /// other processes left), after each [`remove_run`](Self::remove_run) that removed
    /// something, and after a collection that failed or found a partition busy. What a run
    /// released by another process sharing the state directory leaves is collected by that
    /// process, or here after the next release or restart. A sweeper calls this, so that a
    /// state directory where nothing was released is not read again and again.
    pub fn collect_garbage_if_pending(&self) -> io::Result<Option<GcReport>> {
        if !self.shared.garbage.load(Ordering::SeqCst) {
            return Ok(None);
        }
        self.collect_garbage().map(Some)
    }

    /// A specification for a workspace of `kind` (`local` or `disposable`) over `root`.
    pub fn spec(kind: WorkspaceKind, root: &Path, grants: EffectClasses) -> WorkspaceSpec {
        WorkspaceSpec {
            kind,
            root: Some(root.to_string_lossy().into_owned()),
            grants: Some(grants),
            options: None,
        }
    }

    /// Open a workspace directly (what the engine does through [`WorkspaceProvider::open`]). A
    /// discarded workspace fails with `not_found` (`data.workspace`); the provider's `open`
    /// returns a `DiscardedWorkspace` for it instead.
    pub async fn open_dir(&self, request: OpenWorkspace) -> Result<Arc<DirWorkspace>, ErrorObject> {
        match self.open_any(request).await? {
            Opened::Dir(workspace) => Ok(workspace),
            Opened::Discarded(discarded) => Err(gone(discarded.id())),
        }
    }

    async fn open_any(&self, request: OpenWorkspace) -> Result<Opened, ErrorObject> {
        let key = (request.run.to_string(), request.id.to_string());
        if request.reopen || request.source.is_some() {
            let open = lock(&self.shared.open).get(&key).cloned();
            if let Some(open) = open {
                if self.shared.platform.manifest_modes {
                    blocking(open.core.clone(), |core| {
                        core.reload_kinds();
                        Ok(())
                    })
                    .await?;
                }
                return Ok(Opened::Dir(open));
            }
            // The run has the workspace already: it opens with its own current content (also
            // when it was opened from a source).
            match self.shared.read_meta(&request.run, &request.id)? {
                Some(meta) => return self.open_stored(&request, &meta),
                None if request.source.is_some() => {}
                None => {
                    return Err(error::config(format!(
                        "workspace {} of run {} no longer exists",
                        request.id, request.run
                    )))
                }
            }
        }
        if let Some(source) = &request.source {
            return self.open_source(&request, source).await;
        }
        if request.parent.is_some() {
            return Err(error::config(
                "a fork is created by Workspace::fork, not opened from a specification",
            ));
        }
        let spec = &request.spec;
        let root = spec
            .root
            .as_deref()
            .ok_or_else(|| error::config(format!("a {} workspace needs a root", spec.kind)))?;
        let root = Path::new(root);
        if !root.is_absolute() {
            return Err(error::config(format!(
                "the workspace root {} is not an absolute path",
                root.display()
            )));
        }
        let root = fs::canonicalize(root).map_err(|error| {
            error::config(format!(
                "the workspace root {} cannot be opened: {error}",
                root.display()
            ))
        })?;
        if !root.is_dir() {
            return Err(error::config(format!(
                "the workspace root {} is not a directory",
                root.display()
            )));
        }
        if root.starts_with(&self.shared.state) {
            return Err(error::config(
                "the workspace root lies inside the provider's state directory",
            ));
        }
        let mut options = self.shared.defaults.merged(spec.options.as_ref())?;
        if options.git == GitMode::Clone && root.join(".git").exists() {
            let rules = self.shared.rules(&options);
            for path in self.shared.tracked_ignored(&root, &rules).await {
                if !options.rules.keep.contains(&path) {
                    options.rules.keep.push(path);
                }
            }
        }
        let opening = self.shared.opening(&request.run, &request.id).await?;
        opening.first.store(true, Ordering::SeqCst);
        let placed = async {
            let dir = opening.clear()?;
            let (working, origin, git) = match spec.kind {
                WorkspaceKind::Local => (root.clone(), None, root.join(".git").is_dir()),
                _ => {
                    let tree = dir.join("tree");
                    let cloned = self.shared.copy(&root, &tree, &options, &opening).await?;
                    let tree = fs::canonicalize(&tree).map_err(io_error("opening the copy"))?;
                    (tree, Some(root.clone()), cloned)
                }
            };
            let created = Created {
                run: request.run.clone(),
                id: request.id.clone(),
                kind: spec.kind.clone(),
                root: working,
                origin,
                parent: None,
                grants: spec.grants.clone().unwrap_or_default(),
                options,
                git,
                expected: None,
                root_key: root_key(&root),
                source: None,
            };
            DirWorkspace::create(&self.shared, created, &opening).await
        }
        .await;
        let opened = self.shared.opened(opening, placed).await;
        if opened.is_err() {
            self.release_unused(&request.run).await;
        }
        opened.map(Opened::Dir)
    }

    /// Release `run`, whose first workspace could not be opened, unless it has another one. The
    /// caller has claimed the run and will not store it, so nothing else would ever remove what
    /// the open recorded, and its use markers would keep content alive. Best effort.
    async fn release_unused(&self, run: &RunId) {
        let (provider, run) = (self.clone(), run.clone());
        let _ = tokio::task::spawn_blocking(move || {
            let workspaces = provider.run_dir(&run).join("workspaces");
            let used = fs::read_dir(workspaces).is_ok_and(|mut found| found.next().is_some());
            if !used {
                let _ = provider.remove_run(&run);
            }
        })
        .await;
    }

    /// Open a workspace whose metadata is stored, with its own current content.
    fn open_stored(&self, request: &OpenWorkspace, meta: &Value) -> Result<Opened, ErrorObject> {
        let opened = DirWorkspace::from_meta(&self.shared, &request.run, &request.id, meta)?;
        Ok(match opened {
            Opened::Dir(workspace) => {
                let key = (request.run.to_string(), request.id.to_string());
                Opened::Dir(self.shared.keep(key, workspace))
            }
            discarded => discarded,
        })
    }

    /// Open workspace `request.id` of `request.run` from `source` (the run does not have it
    /// yet): the opener's partition key and use marker of the revision first, so that garbage
    /// collection keeps the objects; then the content, materialized into a temporary directory
    /// renamed into place; the metadata last. For all of it the open holds the workspace's lock,
    /// and one that waited for it finds the workspace there and opens it with its
    /// current content. The source run's directory is only read, and the root of a `local` source
    /// is never read.
    async fn open_source(
        &self,
        request: &OpenWorkspace,
        source: &RevisionSource,
    ) -> Result<Opened, ErrorObject> {
        let failed = |error: tokio::task::JoinError| {
            errors::internal(format!(
                "opening a workspace from a revision failed: {error}"
            ))
        };
        let opening = self.shared.opening(&request.run, &request.id).await?;
        if let Some(meta) = self.shared.read_meta(&request.run, &request.id)? {
            return self.open_stored(request, &meta);
        }
        let placed = async {
            let (held, origin) = (opening.clone(), source.clone());
            let located =
                tokio::task::spawn_blocking(move || locate(&held.shared, &held.run, &origin))
                    .await
                    .map_err(failed)??;
            let (held, spec) = (opening.clone(), request.spec.clone());
            let materialized =
                tokio::task::spawn_blocking(move || materialize(&held, located, &spec))
                    .await
                    .map_err(failed)??;
            let created = Created {
                run: request.run.clone(),
                id: request.id.clone(),
                kind: WorkspaceKind::Disposable,
                root: materialized.tree,
                origin: None,
                parent: None,
                grants: request.spec.grants.clone().unwrap_or_default(),
                options: materialized.options,
                git: false,
                expected: Some(source.revision.clone()),
                root_key: materialized.root_key,
                source: Some(source.clone()),
            };
            DirWorkspace::create(&self.shared, created, &opening).await
        }
        .await;
        let opened = self.shared.opened(opening, placed).await;
        opened.map(Opened::Dir)
    }

    /// Discard workspace `id` of `run` (see [`WorkspaceProvider::discard`]): its metadata is
    /// rewritten as a tombstone (with the revision it had), then its copy is removed (never the
    /// root of a `local` workspace). Discarding a discarded workspace finishes the removal.
    async fn discard_dir(&self, run: &RunId, id: &WorkspaceId) -> Result<(), ErrorObject> {
        let key = (run.to_string(), id.to_string());
        let Some(mut meta) = self.shared.read_meta(run, id)? else {
            return Err(errors::not_found("workspace", "workspace", id.as_str()));
        };
        let open = lock(&self.shared.open).get(&key).cloned();
        if !meta["discarded"].as_bool().unwrap_or(false) {
            let workspace = match &open {
                Some(open) => Some(open.clone()),
                None => match DirWorkspace::from_meta(&self.shared, run, id, &meta) {
                    Ok(Opened::Dir(workspace)) => Some(workspace),
                    _ => None,
                },
            };
            let revision = match &workspace {
                Some(workspace) => workspace.revision().await.ok(),
                None => None,
            };
            let revision = revision.or_else(|| {
                meta["base_revision"]
                    .as_str()
                    .and_then(|revision| RevisionId::new(revision).ok())
            });
            meta["discarded"] = json!(true);
            meta["revision"] = json!(revision);
            let path = self.shared.workspace_dir(run, id).join("meta.json");
            let text = meta.to_string();
            let shared = self.shared.clone();
            tokio::task::spawn_blocking(move || {
                shared.before("tombstone")?;
                fsutil::atomic_write(&path, text.as_bytes(), None)
            })
            .await
            .map_err(|error| errors::internal(format!("discarding a workspace failed: {error}")))?
            .map_err(io_error("storing the tombstone of a workspace"))?;
            if let (Some(workspace), Some(revision)) = (&workspace, revision) {
                *lock(&workspace.discarded) = Some(revision);
            }
        }
        if let Some(open) = lock(&self.shared.open).remove(&key) {
            if lock(&open.discarded).is_none() {
                *lock(&open.discarded) = Some(open.base_revision.clone());
            }
        }
        // The copy, when the workspace has one under its state directory.
        let dir = self.shared.workspace_dir(run, id);
        let copied = meta["root"]
            .as_str()
            .is_some_and(|root| Path::new(root).starts_with(&dir));
        let tree = dir.join("tree");
        if copied && fs::symlink_metadata(&tree).is_ok() {
            let shared = self.shared.clone();
            tokio::task::spawn_blocking(move || {
                shared.before("remove_tree")?;
                fsutil::remove_tree(&tree)
            })
            .await
            .map_err(|error| errors::internal(format!("discarding a workspace failed: {error}")))?
            .map_err(io_error("removing a discarded workspace"))?;
        }
        Ok(())
    }
}

/// What an open found: a workspace, or what is left of a discarded one.
enum Opened {
    Dir(Arc<DirWorkspace>),
    Discarded(DiscardedWorkspace),
}

/// The refusal of an operation on a discarded workspace.
fn gone(id: &WorkspaceId) -> ErrorObject {
    ErrorObject::new(
        ErrorCode::NotFound,
        format!("the workspace {id} was discarded"),
    )
    .with_data("workspace", id.as_str())
}

/// The revision a workspace is opened from, found and marked as used by the opener's run.
struct Located {
    /// The object store as the opener sees it.
    objects: Objects,
    root_key: String,
    manifest: Manifest,
    /// The options of the source workspace, when it is still there.
    options: Option<Map<String, Value>>,
}

/// What [`materialize`] leaves for the metadata of a workspace opened from a revision.
struct Materialized {
    root_key: String,
    tree: PathBuf,
    options: WorkspaceOptions,
}

/// The first blocking part of [`DirWorkspaces::open_source`]: locate the revision and write the
/// opener's `root` and marker.
fn locate(shared: &Shared, run: &RunId, source: &RevisionSource) -> Result<Located, ErrorObject> {
    let missing = || {
        ErrorObject::new(
            ErrorCode::NotFound,
            format!(
                "there is no revision {} of the run {} here",
                source.revision, source.run
            ),
        )
        .with_data("revision", source.revision.as_str())
        .with_data("run", source.run.as_str())
    };
    if !objects::is_tree_revision(source.revision.as_str()) {
        return Err(missing());
    }
    let revision = source.revision.as_str();
    // The source run must have used the revision, or the opener already does (an open that was
    // interrupted after its marker, after the source run was released).
    let used_by =
        |owner: &RunId| objects::manifest_path(&shared.run_dir(owner), revision).is_file();
    let source_meta = shared
        .read_meta(&source.run, &source.workspace)
        .ok()
        .flatten();
    let (reader_run, root_key) = if used_by(&source.run) {
        let key = source_meta
            .as_ref()
            .map(|meta| shared.meta_root_key(&source.run, meta))
            .filter(|key| key != NO_ROOT)
            .or_else(|| shared.run_root(&source.run));
        (&source.run, key)
    } else if used_by(run) {
        (run, shared.run_root(run))
    } else {
        return Err(missing());
    };
    let root_key = root_key.ok_or_else(missing)?;
    let failed = |what: &'static str| move |error: io::Error| error::io(what, &error);
    let reader = Objects::partition(
        shared.partition(&root_key),
        shared.run_dir(reader_run),
        shared.hook.clone(),
    );
    let objects = shared.objects(run, &root_key);
    let _store = reader
        .lock_shared()
        .map_err(failed("locking the object store"))?;
    let manifest = reader
        .load(&source.revision)
        .map_err(failed("reading a revision"))?
        .ok_or_else(missing)?;
    if !reader.in_partition(&source.revision) {
        // Kept the old way, in the run's own store: the objects join the partition.
        for item in manifest.values() {
            reader
                .import(&item.hex)
                .map_err(failed("copying a revision into the object store"))?;
        }
    }
    // First the opener's root and marker: from here on garbage collection keeps the
    // revision, whatever happens to the source run.
    shared
        .write_run_root(run, &root_key)
        .map_err(failed("recording the run's root"))?;
    objects
        .save(&manifest)
        .map_err(failed("recording the use of a revision"))?;
    Ok(Located {
        objects,
        root_key,
        manifest,
        options: source_meta.and_then(|meta| meta["options"].as_object().cloned()),
    })
}

/// The second blocking part of [`DirWorkspaces::open_source`]: materialize the content as
/// `<workspace>/tree`.
fn materialize(
    opening: &Opening,
    located: Located,
    spec: &WorkspaceSpec,
) -> Result<Materialized, ErrorObject> {
    let shared = &opening.shared;
    let Located {
        objects,
        root_key,
        manifest,
        options,
    } = located;
    let failed = |what: &'static str| move |error: io::Error| error::io(what, &error);
    let dir = opening.clear()?;
    let temp = dir.join(format!("{TEMP_PREFIX}{}", fsutil::unique()));
    fs::create_dir(&temp).map_err(failed("creating a workspace"))?;
    write_manifest_tree(shared, &objects, &manifest, &temp)?;
    let tree = dir.join("tree");
    shared
        .before("tree_rename")
        .and_then(|()| fsutil::rename_retrying(&temp, &tree))
        .and_then(|()| fsutil::sync_dir(&dir))
        .map_err(failed("placing a workspace"))?;
    let tree = fs::canonicalize(&tree).map_err(failed("opening a workspace"))?;
    // The rules: the source workspace's, so that the same files count; every path of the
    // revision counts in any case.
    let mut options = match &options {
        Some(stored) => stored_options(stored)?,
        None => shared.defaults.merged(spec.options.as_ref())?,
    };
    let counted: HashSet<String> = filter::walk(&tree, &shared.rules(&options))
        .map_err(errors::internal)?
        .entries
        .into_iter()
        .map(|entry| entry.path)
        .collect();
    for path in manifest.keys() {
        if !counted.contains(path) && !options.rules.keep.contains(path) {
            options.rules.keep.push(path.clone());
        }
    }
    Ok(Materialized {
        root_key,
        tree,
        options,
    })
}

/// Write the content of `manifest` into the empty directory `dir`: files from the object store
/// with the permission bits of their kind, links with their targets.
fn write_manifest_tree(
    shared: &Shared,
    objects: &Objects,
    manifest: &Manifest,
    dir: &Path,
) -> Result<(), ErrorObject> {
    let corrupt = |rel: &str| {
        errors::internal(format!(
            "the revision names a path that cannot be materialized: {rel}"
        ))
    };
    for (rel, item) in manifest {
        // Only confined, normalized paths, never beneath another entry (a link would lead the
        // write elsewhere).
        let under_entry = rel
            .match_indices('/')
            .any(|(at, _)| manifest.contains_key(&rel[..at]));
        if path::normalize(rel).ok().as_deref() != Some(rel.as_str())
            || path::in_git_dir(rel)
            || under_entry
        {
            return Err(corrupt(rel));
        }
        if item.kind == Kind::Link && !shared.platform.links {
            return Err(error::links_unsupported(rel));
        }
        shared
            .before("tree")
            .map_err(|error| error::io("writing a workspace", &error))?;
        let target = dir.join(rel);
        let written = (|| {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            if item.kind == Kind::Link {
                let bytes = objects.get(&item.hex)?;
                fsutil::symlink(&fsutil::link_target(&bytes), &target)
            } else {
                objects.copy_to(&item.hex, &target)?;
                fsutil::set_mode(&target, item.kind.permissions())
            }
        })();
        written.map_err(|error| error::io(&format!("writing {rel}"), &error))?;
    }
    Ok(())
}

/// The options stored in a workspace's metadata.
fn stored_options(stored: &Map<String, Value>) -> Result<WorkspaceOptions, ErrorObject> {
    let base = WorkspaceOptions {
        rules: Rules {
            extra: Vec::new(),
            ..Rules::default()
        },
        ..WorkspaceOptions::default()
    };
    base.merged(Some(stored))
}

#[async_trait]
impl WorkspaceProvider for DirWorkspaces {
    async fn open(&self, request: OpenWorkspace) -> Result<Arc<dyn Workspace>, ErrorObject> {
        match request.spec.kind {
            WorkspaceKind::Local | WorkspaceKind::Disposable => {}
            _ if request.reopen && self.get(&request.run, &request.id).is_some() => {}
            _ => {
                if let Some(fallback) = &self.shared.fallback {
                    return fallback.open(request).await;
                }
                // `data.reason` `workspace` (sections 4.3 and 8.3, revision 1.4): the kind of
                // workspace is what is unavailable, not an isolation level.
                return Err(reins_core::error::errors::workspace_unavailable(format!(
                    "workspaces of kind {} are not available here",
                    request.spec.kind
                )));
            }
        }
        Ok(match self.open_any(request).await? {
            Opened::Dir(workspace) => workspace,
            Opened::Discarded(discarded) => Arc::new(discarded),
        })
    }

    async fn discard(&self, run: &RunId, id: &WorkspaceId) -> Result<(), ErrorObject> {
        let ours = self.get(run, id).is_some() || self.shared.read_meta(run, id)?.is_some();
        match &self.shared.fallback {
            Some(fallback) if !ours => fallback.discard(run, id).await,
            _ => self.discard_dir(run, id).await,
        }
    }

    /// The lock file of a claim is beside the runs: a release of the run leaves the claim alone. A
    /// workspace of a claimed run may also be the fallback provider's, which claims the run too.
    async fn claim(&self, run: &RunId) -> Result<RunClaim, ErrorObject> {
        let fallback = match &self.shared.fallback {
            Some(fallback) => Some(fallback.claim(run).await?),
            None => None,
        };
        let dir = self.shared.state.join(retention::CLAIMS_DIR);
        let name = fsutil::encode_name(run.as_str());
        let lock = fsutil::lock_soon(|| try_lock_in(&dir, &name))
            .await
            .map_err(not_locked(&format!("claiming run {run}")))?;
        let claim = Claim {
            path: dir.join(name),
            lock: Some(lock),
        };
        Ok(RunClaim::new((claim, fallback)))
    }

    async fn release_run(&self, run: &RunId) -> Result<bool, ErrorObject> {
        let mut released = false;
        if let Some(fallback) = &self.shared.fallback {
            released = fallback.release_run(run).await?;
        }
        let (provider, run) = (self.clone(), run.clone());
        let here = tokio::task::spawn_blocking(move || provider.remove_run(&run))
            .await
            .map_err(|error| errors::internal(format!("releasing a run failed: {error}")))?
            .map_err(not_locked("releasing a run"))?;
        Ok(released || here)
    }
}

struct Created {
    run: RunId,
    id: WorkspaceId,
    kind: WorkspaceKind,
    root: PathBuf,
    origin: Option<PathBuf>,
    parent: Option<WorkspaceId>,
    grants: EffectClasses,
    options: WorkspaceOptions,
    git: bool,
    /// For a fork or a workspace opened from a revision: the revision the copy must have.
    expected: Option<RevisionId>,
    /// The partition key.
    root_key: String,
    /// The revision of another run it was opened from.
    source: Option<RevisionSource>,
}

/// A workspace on a directory: `local` (in place) or `disposable` (a private copy).
pub struct DirWorkspace {
    id: WorkspaceId,
    run: RunId,
    kind: WorkspaceKind,
    grants: EffectClasses,
    base_revision: RevisionId,
    options: WorkspaceOptions,
    origin: Option<PathBuf>,
    parent: Option<WorkspaceId>,
    git: bool,
    root_key: String,
    source: Option<RevisionSource>,
    /// Set when the workspace was discarded through its provider: the revision it had.
    discarded: Mutex<Option<RevisionId>>,
    core: Arc<Core>,
    shared: Arc<Shared>,
}

impl std::fmt::Debug for DirWorkspace {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DirWorkspace")
            .field("id", &self.id)
            .field("kind", &self.kind)
            .field("root", &self.core.root)
            .finish_non_exhaustive()
    }
}

fn kind_json(kind: &WorkspaceKind) -> &str {
    kind.as_str()
}

impl DirWorkspace {
    /// The core of workspace `id` of `run` over `root`. When modes come from the manifests, the
    /// files start with the kinds kept for the workspace ([`MODES_FILE`], when reopened after a
    /// change), else with those of the manifest `kinds` (the base revision when reopened, the
    /// parent's revision for a fork), else as plain files.
    fn core(
        shared: &Arc<Shared>,
        (run, id, rk): (&RunId, &WorkspaceId, &str),
        root: PathBuf,
        options: &WorkspaceOptions,
        kinds: Option<&RevisionId>,
    ) -> Result<Arc<Core>, ErrorObject> {
        let platform = shared.platform;
        let dir = shared.workspace_dir(run, id);
        let folding = platform
            .name_folding
            .unwrap_or_else(|| fsutil::name_folding(&root, &dir));
        let objects = shared.objects(run, rk);
        let modes = platform.manifest_modes.then(|| dir.join(MODES_FILE));
        let stored = modes.as_deref().and_then(load_modes);
        let mut exec = BTreeSet::new();
        if let Some(kept) = &stored {
            exec.clone_from(kept);
        } else if let (true, Some(revision)) = (platform.manifest_modes, kinds) {
            if let Some(manifest) = objects
                .load(revision)
                .map_err(io_error("reading a revision"))?
            {
                exec = manifest
                    .into_iter()
                    .filter(|(_, item)| item.kind == Kind::Exec)
                    .map(|(path, _)| path)
                    .collect();
            }
        }
        Ok(Arc::new(Core {
            root,
            rules: shared.rules(options),
            objects,
            cache: Mutex::new(HashMap::new()),
            skipped: Mutex::new(Vec::new()),
            op: Mutex::new(()),
            platform,
            folding,
            exec: Mutex::new(exec),
            modes,
            stored: Mutex::new(stored),
        }))
    }

    /// The workspace whose content `opening` placed: its base revision, then its metadata, which
    /// finishes the open.
    async fn create(
        shared: &Arc<Shared>,
        created: Created,
        opening: &Arc<Opening>,
    ) -> Result<Arc<DirWorkspace>, ErrorObject> {
        shared
            .write_run_root(&created.run, &created.root_key)
            .map_err(io_error("recording the run's root"))?;
        let core = Self::core(
            shared,
            (&created.run, &created.id, &created.root_key),
            created.root.clone(),
            &created.options,
            created.expected.as_ref(),
        )?;
        let held = opening.clone();
        let (base_revision, _) = blocking(core.clone(), move |core| {
            let _held = held;
            core.scan()
        })
        .await?;
        if let Some(expected) = &created.expected {
            if *expected != base_revision {
                return Err(match &created.source {
                    Some(source) => errors::internal(format!(
                        "the content materialized from revision {} has revision {base_revision}",
                        source.revision
                    )),
                    None => error::tool_failed(
                        "the workspace changed while it was being forked; try again",
                    ),
                });
            }
        }
        let meta = json!({
            "version": 1,
            "run": created.run,
            "id": created.id,
            "kind": kind_json(&created.kind),
            "root": created.root.to_string_lossy(),
            "origin": created.origin.as_ref().map(|origin| origin.to_string_lossy().into_owned()),
            "parent": created.parent,
            "base_revision": base_revision,
            "grants": created.grants,
            "options": created.options.to_json(),
            "git": created.git,
            "root_key": created.root_key,
            "source": created.source,
        });
        let path = shared
            .workspace_dir(&created.run, &created.id)
            .join("meta.json");
        shared
            .before("meta")
            .and_then(|()| fsutil::atomic_write(&path, meta.to_string().as_bytes(), None))
            .map_err(io_error("storing workspace metadata"))?;
        opening.finish();
        Ok(Arc::new(DirWorkspace {
            id: created.id,
            run: created.run,
            kind: created.kind,
            grants: created.grants,
            base_revision,
            options: created.options,
            origin: created.origin,
            parent: created.parent,
            git: created.git,
            root_key: created.root_key,
            source: created.source,
            discarded: Mutex::new(None),
            core,
            shared: shared.clone(),
        }))
    }

    /// The workspace whose stored metadata is `meta`, or what is left of it when it was
    /// discarded.
    fn from_meta(
        shared: &Arc<Shared>,
        run: &RunId,
        id: &WorkspaceId,
        meta: &Value,
    ) -> Result<Opened, ErrorObject> {
        let gone = || error::config(format!("workspace {id} of run {run} no longer exists"));
        let bad = || errors::internal(format!("the metadata of workspace {id} is corrupt"));
        let kind: WorkspaceKind = meta["kind"]
            .as_str()
            .and_then(|kind| kind.parse().ok())
            .ok_or_else(bad)?;
        let grants: EffectClasses =
            serde_json::from_value(meta["grants"].clone()).map_err(|_| bad())?;
        let base_revision = meta["base_revision"]
            .as_str()
            .and_then(|revision| RevisionId::new(revision).ok())
            .ok_or_else(bad)?;
        if meta["discarded"].as_bool().unwrap_or(false) {
            let revision = meta["revision"]
                .as_str()
                .and_then(|revision| RevisionId::new(revision).ok())
                .unwrap_or_else(|| base_revision.clone());
            return Ok(Opened::Discarded(
                DiscardedWorkspace::new(id.clone(), kind, base_revision, revision)
                    .with_grants(grants),
            ));
        }
        let root = PathBuf::from(meta["root"].as_str().ok_or_else(bad)?);
        if !root.is_dir() {
            return Err(gone());
        }
        let options = match meta["options"].as_object() {
            Some(stored) => stored_options(stored)?,
            None => stored_options(&Map::new())?,
        };
        let parent = meta["parent"]
            .as_str()
            .and_then(|parent| WorkspaceId::new(parent).ok());
        let origin = meta["origin"].as_str().map(PathBuf::from);
        let source: Option<RevisionSource> = serde_json::from_value(meta["source"].clone())
            .ok()
            .flatten();
        let rk = shared.meta_root_key(run, meta);
        let core = Self::core(shared, (run, id, &rk), root, &options, Some(&base_revision))?;
        Ok(Opened::Dir(Arc::new(DirWorkspace {
            id: id.clone(),
            run: run.clone(),
            kind,
            grants,
            base_revision,
            options,
            origin,
            parent,
            git: meta["git"].as_bool().unwrap_or(false),
            root_key: rk,
            source,
            discarded: Mutex::new(None),
            core,
            shared: shared.clone(),
        })))
    }

    /// The working directory, canonical: on Windows with the verbatim prefix, which many programs
    /// do not understand ([`path::for_programs`] and [`Workspace::root`] are without it).
    pub fn path(&self) -> &Path {
        &self.core.root
    }

    /// For a disposable workspace: the directory it was copied from.
    pub fn origin(&self) -> Option<&Path> {
        self.origin.as_deref()
    }

    /// For a fork: the workspace it was forked from.
    pub fn parent(&self) -> Option<&WorkspaceId> {
        self.parent.as_ref()
    }

    /// The run it belongs to.
    pub fn run(&self) -> &RunId {
        &self.run
    }

    /// The key of its partition of the object store (`<state>/roots/<key>`): the first 32
    /// hexadecimal digits of the SHA-256 of its root's canonical path (the original directory
    /// of a disposable copy; a fork's and a workspace opened from a revision are their
    /// origin's). Revisions of other runs are reachable only within the partition.
    pub fn root_key(&self) -> &str {
        &self.root_key
    }

    /// For a workspace opened from a revision of another run: that revision.
    pub fn source(&self) -> Option<&RevisionSource> {
        self.source.as_ref()
    }

    /// The digest of the file `path` as it was at `revision` (of this run, or of another run
    /// over the same root), `None` when it did not exist there; it comes from the revision's
    /// manifest, so no content is read. A revision it cannot reach is `not_found` with
    /// `data.revision`.
    pub async fn hash_at(
        &self,
        revision: &RevisionId,
        path: &str,
    ) -> Result<Option<Digest>, ErrorObject> {
        self.alive()?;
        let (revision, path) = (revision.clone(), path.to_owned());
        blocking(self.core.clone(), move |core| {
            core.hash_at(&revision, &path)
        })
        .await
    }

    /// The options it was opened with.
    pub fn options(&self) -> &WorkspaceOptions {
        &self.options
    }

    /// Whether the working directory has git data (a local repository, or the clone made for
    /// a disposable copy).
    pub fn has_git(&self) -> bool {
        self.git
    }

    /// Whether the working directory's file system folds names (case-insensitive, as NTFS and
    /// APFS are by default). Then a path must name an existing entry with its exact on-disk
    /// spelling: a change to `A.txt` where `a.txt` exists fails with `validation_failed`,
    /// `data.reason` `name_collision` and `data.existing`, and a read of `A.txt` finds nothing.
    pub fn name_folding(&self) -> bool {
        self.core.folding
    }

    /// What the last scan left out of the content although it is under the root and not
    /// ignored: entries whose names a unified diff cannot carry (not UTF-8, control
    /// characters, trailing white space) and special files (sockets, FIFOs, devices). Their
    /// paths are lossy text. A disposable copy contains such files and links all the same, so
    /// commands see them, but no tool reads or changes them and no revision or diff includes
    /// them.
    pub fn skipped(&self) -> Vec<String> {
        lock(&self.core.skipped).clone()
    }

    /// The entry at `path` itself, as diffs see it: a file or executable with its bytes, or a
    /// symbolic link with its target (the link is not followed); `None` when absent.
    pub async fn entry(&self, path: &str) -> Result<Option<Node>, ErrorObject> {
        let path = path.to_owned();
        blocking(self.core.clone(), move |core| {
            let rel = core.rel(&path)?;
            core.node(&rel)
        })
        .await
    }

    /// The current revision and its manifest: path → (kind, digest).
    pub async fn manifest(
        &self,
    ) -> Result<(RevisionId, BTreeMap<String, (Kind, Digest)>), ErrorObject> {
        let (revision, manifest) = blocking(self.core.clone(), |core| core.scan()).await?;
        Ok((
            revision,
            manifest
                .into_iter()
                .map(|(path, item)| {
                    let digest = item.digest();
                    (path, (item.kind, digest))
                })
                .collect(),
        ))
    }
}

async fn blocking<T: Send + 'static>(
    core: Arc<Core>,
    work: impl FnOnce(&Core) -> Result<T, ErrorObject> + Send + 'static,
) -> Result<T, ErrorObject> {
    tokio::task::spawn_blocking(move || work(&core))
        .await
        .map_err(|error| errors::internal(format!("a workspace operation failed: {error}")))?
}

impl DirWorkspace {
    /// Fails with `not_found` (`data.workspace`) once the workspace was discarded.
    fn alive(&self) -> Result<(), ErrorObject> {
        if lock(&self.discarded).is_some() {
            return Err(gone(&self.id));
        }
        Ok(())
    }
}

#[async_trait]
impl Workspace for DirWorkspace {
    fn id(&self) -> &WorkspaceId {
        &self.id
    }

    fn kind(&self) -> WorkspaceKind {
        self.kind.clone()
    }

    fn root(&self) -> Option<String> {
        let root = path::for_programs(&self.core.root);
        Some(root.to_string_lossy().into_owned())
    }

    fn grants(&self) -> EffectClasses {
        self.grants.clone()
    }

    fn base_revision(&self) -> RevisionId {
        self.base_revision.clone()
    }

    async fn revision(&self) -> Result<RevisionId, ErrorObject> {
        if let Some(revision) = lock(&self.discarded).clone() {
            return Ok(revision);
        }
        Ok(blocking(self.core.clone(), |core| core.scan()).await?.0)
    }

    async fn read(&self, path: &str) -> Result<Option<Vec<u8>>, ErrorObject> {
        self.alive()?;
        let path = path.to_owned();
        blocking(self.core.clone(), move |core| core.read(&path)).await
    }

    async fn read_limited(
        &self,
        path: &str,
        limit: u64,
    ) -> Result<Option<(Vec<u8>, u64)>, ErrorObject> {
        self.alive()?;
        let path = path.to_owned();
        blocking(self.core.clone(), move |core| {
            core.read_limited(&path, limit)
        })
        .await
    }

    async fn list(&self) -> Result<Vec<String>, ErrorObject> {
        self.alive()?;
        blocking(self.core.clone(), |core| core.list()).await
    }

    /// At `None` the current content is walked and only the listed entries' metadata is read
    /// (no file is opened); at a revision the entries come from its manifest, which may be one of
    /// another run of the same state directory over the same root.
    async fn list_entries(
        &self,
        at: Option<&RevisionId>,
        prefix: &str,
        limit: usize,
    ) -> Result<Listing, ErrorObject> {
        self.alive()?;
        let prefix = listing_prefix(prefix, limit)?.to_owned();
        let at = at.cloned();
        blocking(self.core.clone(), move |core| match &at {
            None => core.list_entries_now(&prefix, limit),
            Some(revision) => core.list_entries_at(revision, &prefix, limit),
        })
        .await
    }

    /// The content comes from the object store, as `revision` (of this run, or of another run
    /// over the same root) had it.
    async fn read_at(
        &self,
        revision: &RevisionId,
        path: &str,
        limit: usize,
    ) -> Result<Option<(Vec<u8>, u64)>, ErrorObject> {
        self.alive()?;
        let (revision, path) = (revision.clone(), path.to_owned());
        blocking(self.core.clone(), move |core| {
            core.read_at(&revision, &path, limit)
        })
        .await
    }

    async fn hash(&self, path: &str) -> Result<Option<Digest>, ErrorObject> {
        self.alive()?;
        let path = path.to_owned();
        blocking(self.core.clone(), move |core| core.hash(&path)).await
    }

    async fn write(&self, path: &str, content: Option<Vec<u8>>) -> Result<RevisionId, ErrorObject> {
        self.alive()?;
        let path = path.to_owned();
        blocking(self.core.clone(), move |core| {
            core.write(&path, content)?;
            Ok(core.scan()?.0)
        })
        .await
    }

    async fn apply_diff(
        &self,
        diff: &str,
        expected: &BaseHashes,
    ) -> Result<RevisionId, ErrorObject> {
        self.alive()?;
        let (text, expected) = (diff.to_owned(), expected.clone());
        blocking(self.core.clone(), move |core| {
            core.apply(&text, &expected, false)?;
            Ok(core.scan()?.0)
        })
        .await
    }

    async fn revert(&self, diff: &str, expected: &BaseHashes) -> Result<RevisionId, ErrorObject> {
        self.alive()?;
        let (text, expected) = (diff.to_owned(), expected.clone());
        blocking(self.core.clone(), move |core| {
            core.apply(&text, &expected, true)?;
            Ok(core.scan()?.0)
        })
        .await
    }

    /// `from` may be a revision of this run or of another run of the same state directory over
    /// the same root; any other is `not_found` with `data.revision`.
    async fn diff(&self, from: &RevisionId) -> Result<Diff, ErrorObject> {
        self.alive()?;
        let from = from.clone();
        blocking(self.core.clone(), move |core| core.diff(&from)).await
    }

    fn as_any(&self) -> Option<&(dyn std::any::Any + Send + Sync)> {
        Some(self)
    }

    async fn fork(&self, id: WorkspaceId) -> Result<Arc<dyn Workspace>, ErrorObject> {
        let confirm: ConfirmFork = Arc::new(|| Box::pin(async { Ok(()) }));
        self.fork_confirmed(id, &confirm).await
    }

    async fn fork_confirmed(
        &self,
        id: WorkspaceId,
        confirm: &ConfirmFork,
    ) -> Result<Arc<dyn Workspace>, ErrorObject> {
        self.alive()?;
        confirm().await?;
        let (revision, _) = blocking(self.core.clone(), |core| core.scan()).await?;
        let shared = &self.shared;
        let opening = shared.opening(&self.run, &id).await?;
        // Under the lock, and after the scan, which may take long: from here on no other owner of
        // the run finishes a fork of this name, so the one that is cleared is not in use.
        confirm().await?;
        let placed = async {
            let tree = opening.clear()?.join("tree");
            let cloned = shared
                .copy(&self.core.root, &tree, &self.options, &opening)
                .await?;
            let tree = fs::canonicalize(&tree).map_err(io_error("opening the copy"))?;
            let created = Created {
                run: self.run.clone(),
                id: id.clone(),
                kind: WorkspaceKind::Disposable,
                root: tree,
                origin: Some(self.core.root.clone()),
                parent: Some(self.id.clone()),
                grants: self.grants.clone(),
                options: self.options.clone(),
                git: cloned,
                expected: Some(revision),
                root_key: self.root_key.clone(),
                source: None,
            };
            DirWorkspace::create(shared, created, &opening).await
        }
        .await;
        let forked = shared.opened(opening, placed).await?;
        Ok(forked)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn node(content: &str) -> Option<Node> {
        Some(Node {
            kind: Kind::File,
            content: content.as_bytes().to_vec(),
        })
    }

    /// Review finding: the files a change renamed into place, the directories it created and the
    /// files it removed reached the disk only when the operating system got round to it. Every
    /// directory the change touched is now flushed (a removed one through the nearest that is
    /// left).
    #[test]
    fn a_change_reaches_the_disk_with_its_directories() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        for (path, content) in [
            ("old/gone.txt", "x"),
            ("kept/gone.txt", "x"),
            ("kept/keep.txt", "x"),
        ] {
            fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
            fs::write(root.join(path), content).unwrap();
        }
        let before: Tree = [
            ("old/gone.txt".to_owned(), node("x")),
            ("kept/gone.txt".to_owned(), node("x")),
            ("new/dir/file.txt".to_owned(), None),
        ]
        .into_iter()
        .collect();
        let after: Tree = [
            ("old/gone.txt".to_owned(), None),
            ("kept/gone.txt".to_owned(), None),
            ("new/dir/file.txt".to_owned(), node("y")),
        ]
        .into_iter()
        .collect();
        apply_tree(&root, &before, &after, |rel| Ok(root.join(rel))).unwrap();
        assert_eq!(fs::read(root.join("new/dir/file.txt")).unwrap(), b"y");
        assert!(!root.join("old").exists());
        assert!(!root.join("kept/gone.txt").exists());
        for flushed in ["new/dir", "new", "kept"] {
            assert!(fsutil::synced::contains(&root.join(flushed)), "{flushed}");
        }
        assert!(
            fsutil::synced::contains(&root),
            "the root, for new/ and old/"
        );
    }

    /// A change that nobody waits for goes on after its run was released: it fails, and does not
    /// make the directory again.
    #[test]
    fn a_change_does_not_bring_its_root_back() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap().join("run/tree");
        fs::create_dir_all(&root).unwrap();
        for rel in ["new.txt", "new/dir/file.txt"] {
            fs::create_dir_all(&root).unwrap();
            let before: Tree = [(rel.to_owned(), None)].into_iter().collect();
            let after: Tree = [(rel.to_owned(), node("y"))].into_iter().collect();
            let released = |rel: &str| {
                fs::remove_dir_all(root.parent().unwrap()).unwrap();
                Ok(root.join(rel))
            };
            apply_tree(&root, &before, &after, released).unwrap_err();
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0, "{rel}");
        }
    }
}
