//! Snapshots: a content-addressed object store and the manifests that name revisions.
//!
//! Every file content a workspace has had at a computed revision is kept once, under its SHA-256,
//! in the object store of its root's partition (`<state>/roots/<rk>/objects`); a revision is a
//! manifest (path → kind, digest, size) whose digest ([`revision_of`], the protocol-wide
//! [`tree_revision`]) is the revision identifier. Equal identifiers therefore denote identical
//! content, across every workspace, run and process, and the content of any revision of the
//! partition can be recovered to produce a diff.
//!
//! Each run that computes a revision also keeps a **use marker** of it, a copy of its manifest in
//! `<state>/runs/<run>/revisions/`: garbage collection keeps exactly what markers name. Writes go
//! to the partition first and to the marker last, under the partition's shared lock; reads look
//! in the partition first, then in the run's own markers and its legacy per-run `objects/`
//! (state directories written before the partitions keep working).
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use reins_core::workspace::{tree_revision, TreeKind};
use reins_protocol::ident::{Digest, RevisionId};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};

use crate::fsutil::{self, hex, temp_beside, FileLock, LockKind};

/// Files up to this size are hashed in memory; larger ones are streamed.
const IN_MEMORY: u64 = 1 << 20;

/// What a manifest entry is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    /// A regular file (git mode 100644).
    File,
    /// An executable file (git mode 100755).
    Exec,
    /// A symbolic link; the content is its target (git mode 120000).
    Link,
}

impl Kind {
    /// The git mode.
    pub fn mode(self) -> &'static str {
        match self {
            Kind::File => "100644",
            Kind::Exec => "100755",
            Kind::Link => "120000",
        }
    }

    /// The kind of a git mode.
    pub fn from_mode(mode: &str) -> Option<Kind> {
        match mode {
            "100644" | "100664" | "100600" => Some(Kind::File),
            "100755" => Some(Kind::Exec),
            "120000" => Some(Kind::Link),
            _ => None,
        }
    }

    /// The kind in core's terms.
    pub fn tree_kind(self) -> TreeKind {
        match self {
            Kind::File => TreeKind::File,
            Kind::Exec => TreeKind::Executable,
            Kind::Link => TreeKind::Link,
        }
    }

    fn from_code(code: &str) -> Option<Kind> {
        match TreeKind::from_code(code)? {
            TreeKind::File => Some(Kind::File),
            TreeKind::Executable => Some(Kind::Exec),
            TreeKind::Link => Some(Kind::Link),
        }
    }

    /// Permission bits for a new file of this kind.
    pub fn permissions(self) -> u32 {
        match self {
            Kind::Exec => 0o755,
            _ => 0o644,
        }
    }
}

/// One entry of a manifest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    /// What it is.
    pub kind: Kind,
    /// SHA-256 of the content (of the link target for a link), hexadecimal.
    pub hex: String,
    /// Size of the content in bytes.
    pub size: u64,
}

impl Item {
    /// The digest in the protocol's syntax.
    pub fn digest(&self) -> Digest {
        digest_of_hex(&self.hex)
    }
}

/// `sha256:<hex>` as a [`Digest`].
pub fn digest_of_hex(hex: &str) -> Digest {
    Digest::new(format!("sha256:{hex}")).expect("a SHA-256 digest")
}

/// The content of a revision: every path with its kind and digest.
pub type Manifest = BTreeMap<String, Item>;

/// The revision identifier of a manifest: [`tree_revision`] of its entries, `rev_` followed by
/// the SHA-256 of their canonical serialization (length-prefixed path, kind and digest of every
/// entry, in path order). Every provider that names revisions this way gives equal content an
/// equal identifier.
pub fn revision_of(manifest: &Manifest) -> RevisionId {
    tree_revision(
        manifest
            .iter()
            .map(|(path, item)| (path.as_str(), item.kind.tree_kind(), item.hex.as_str())),
    )
}

/// Whether `revision` has the form of the identifiers [`revision_of`] gives: `rev_` and 64
/// lowercase hexadecimal digits. No other identifier names anything in a store, so others are
/// never looked up.
pub(crate) fn is_tree_revision(revision: &str) -> bool {
    revision.strip_prefix("rev_").is_some_and(|digits| {
        digits.len() == 64
            && digits
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

type Observer = Arc<dyn Fn(usize, &'static str) + Send + Sync>;

/// A test seam: counts the file-system writes a provider makes to its state directory, names
/// each (`object`, `manifest`, `marker`, `root`, `meta`, `tree`, `tree_rename`, `tombstone`,
/// `remove_tree`, `trash`, `trash_remove`, `gc_manifest`, `gc_object`, and `undo`, the removal
/// of what an open that failed left), and fails every write from a chosen one on, as a process
/// that crashed just before it would, or a single one. Optionally an observer is called before
/// each write, to run something (garbage collection, the release of a run) at that exact point.
/// Not part of the API.
#[doc(hidden)]
#[derive(Clone, Default)]
pub struct FailAfter {
    inner: Arc<FailState>,
}

#[derive(Default)]
struct FailState {
    fails: Range<usize>,
    writes: Mutex<Vec<&'static str>>,
    observer: Mutex<Option<Observer>>,
}

impl std::fmt::Debug for FailAfter {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FailAfter")
            .field("fails", &self.inner.fails)
            .field("writes", &self.writes())
            .finish_non_exhaustive()
    }
}

impl FailAfter {
    /// Count the writes and fail none.
    pub fn counting() -> Self {
        Self::default()
    }

    /// Fail the write with index `index` (from 0, in the order of [`writes`](Self::writes)) and
    /// every write after it: they are not done, and their operations fail.
    pub fn from(index: usize) -> Self {
        Self::failing(index..usize::MAX)
    }

    /// Fail only the write with index `index`: what the failed operation does next works.
    pub fn once(index: usize) -> Self {
        Self::failing(index..index + 1)
    }

    fn failing(fails: Range<usize>) -> Self {
        Self {
            inner: Arc::new(FailState {
                fails,
                ..FailState::default()
            }),
        }
    }

    /// Call `observer` with the index and the name of every write, before it is done or failed.
    pub fn observe(&self, observer: impl Fn(usize, &'static str) + Send + Sync + 'static) {
        *self
            .inner
            .observer
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(observer));
    }

    /// The names of the writes so far, in order (failed ones included).
    pub fn writes(&self) -> Vec<&'static str> {
        self.inner
            .writes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Count the write `point`, which is about to be done; fails when it must not be.
    pub(crate) fn before(&self, point: &'static str) -> io::Result<()> {
        let index = {
            let mut writes = self
                .inner
                .writes
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            writes.push(point);
            writes.len() - 1
        };
        let observer = self
            .inner
            .observer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(observer) = observer {
            observer(index, point);
        }
        if self.inner.fails.contains(&index) {
            return Err(io::Error::other(format!(
                "injected failure of write {index} ({point})"
            )));
        }
        Ok(())
    }
}

/// [`FailAfter::before`] when there is a seam.
pub(crate) fn before(hook: Option<&FailAfter>, point: &'static str) -> io::Result<()> {
    hook.map_or(Ok(()), |hook| hook.before(point))
}

/// The objects and manifests of one partition of a state directory, as one run sees them.
#[derive(Clone, Debug)]
pub struct Objects {
    /// The partition: `objects/`, `revisions/` and `lock`.
    shared: PathBuf,
    /// The run's directory: its markers in `revisions/`, its legacy objects in `objects/`.
    run: Option<PathBuf>,
    hook: Option<FailAfter>,
}

impl Objects {
    /// A store of its own under `dir` (created on first write), without markers.
    pub fn new(dir: PathBuf) -> Self {
        Self {
            shared: dir,
            run: None,
            hook: None,
        }
    }

    /// The partition `shared` as the run whose directory is `run` sees it.
    pub(crate) fn partition(shared: PathBuf, run: PathBuf, hook: Option<FailAfter>) -> Self {
        Self {
            shared,
            run: Some(run),
            hook,
        }
    }

    fn object_path(&self, hex: &str) -> PathBuf {
        object_path(&self.shared, hex)
    }

    fn legacy_object_path(&self, hex: &str) -> Option<PathBuf> {
        self.run.as_ref().map(|run| object_path(run, hex))
    }

    fn manifest_path(&self, revision: &str) -> PathBuf {
        manifest_path(&self.shared, revision)
    }

    fn marker_path(&self, revision: &str) -> Option<PathBuf> {
        self.run.as_ref().map(|run| manifest_path(run, revision))
    }

    /// Take the partition's shared lock: garbage collection does not delete anything of the
    /// partition while it is held. Every snapshot holds it from its first object to its marker,
    /// and every read of a revision of the partition while it reads.
    pub(crate) fn lock_shared(&self) -> io::Result<FileLock> {
        fsutil::create_dirs(&self.shared)?;
        fsutil::lock_file(
            &self.shared.join(LOCK_FILE),
            LockKind::Shared,
            fsutil::LOCK_WAIT,
        )
    }

    /// Whether an object exists (in the partition or among the run's legacy objects).
    pub fn has(&self, hex: &str) -> bool {
        self.object_path(hex).is_file()
            || self
                .legacy_object_path(hex)
                .is_some_and(|path| path.is_file())
    }

    /// Store `bytes`; returns their hexadecimal SHA-256.
    pub fn put_bytes(&self, bytes: &[u8]) -> io::Result<String> {
        let hex = fsutil::sha256_hex(bytes);
        let path = self.object_path(&hex);
        if !path.is_file() {
            before(self.hook.as_ref(), "object")?;
            if let Some(parent) = path.parent() {
                fsutil::create_dirs(parent)?;
            }
            fsutil::atomic_write(&path, bytes, None)?;
        }
        Ok(hex)
    }

    /// Store the content of the regular file at `path`; returns its hexadecimal SHA-256 and
    /// size. The digest is that of exactly the bytes stored, even if the file changes meanwhile.
    /// Anything but a regular file (a named pipe, which would block the read) is refused with an
    /// `InvalidInput` error, reason "not a regular file", without being opened in a way that
    /// waits.
    pub fn put_file(&self, path: &Path) -> io::Result<(String, u64)> {
        let size = fs::metadata(path)?.len();
        if size <= IN_MEMORY {
            let bytes = fsutil::read_regular(path)?;
            let length = bytes.len() as u64;
            return Ok((self.put_bytes(&bytes)?, length));
        }
        let (hex, length) = fsutil::hash_file(path)?;
        if self.object_path(&hex).is_file() {
            return Ok((hex, length));
        }
        before(self.hook.as_ref(), "object")?;
        // Copy and hash in one pass, then name the object by what was copied.
        let staging = self.shared.join("objects");
        fsutil::create_dirs(&staging)?;
        let temp = temp_beside(&staging.join("x"));
        let copied = (|| {
            let (mut source, _) = fsutil::open_regular(path)?;
            let mut target = File::create(&temp)?;
            let mut hasher = Sha256::new();
            let mut buffer = vec![0u8; 64 * 1024];
            let mut total = 0u64;
            loop {
                let read = source.read(&mut buffer)?;
                if read == 0 {
                    break;
                }
                hasher.update(&buffer[..read]);
                target.write_all(&buffer[..read])?;
                total += read as u64;
            }
            target.sync_all()?;
            Ok::<_, io::Error>((hex_of(hasher), total))
        })();
        let (hex, total) = match copied {
            Ok(copied) => copied,
            Err(error) => {
                let _ = fs::remove_file(&temp);
                return Err(error);
            }
        };
        let final_path = self.object_path(&hex);
        if final_path.is_file() {
            let _ = fs::remove_file(&temp);
        } else {
            let parent = final_path.parent();
            if let Some(parent) = parent {
                fsutil::create_dirs(parent)?;
            }
            fsutil::rename_retrying(&temp, &final_path)?;
            if let Some(parent) = parent {
                fsutil::sync_dir(parent)?;
            }
        }
        Ok((hex, total))
    }

    /// The content of an object.
    pub fn get(&self, hex: &str) -> io::Result<Vec<u8>> {
        self.get_limited(hex, u64::MAX)
    }

    /// At most `limit` bytes from the start of an object.
    pub fn get_limited(&self, hex: &str, limit: u64) -> io::Result<Vec<u8>> {
        let file = match File::open(self.object_path(hex)) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match self.legacy_object_path(hex) {
                    Some(legacy) => File::open(legacy)?,
                    None => return Err(error),
                }
            }
            other => other?,
        };
        let mut content = Vec::new();
        file.take(limit).read_to_end(&mut content)?;
        Ok(content)
    }

    /// Copy the object `hex` into the file `target` (created; it must not exist), streaming it.
    pub(crate) fn copy_to(&self, hex: &str, target: &Path) -> io::Result<u64> {
        let mut source = match File::open(self.object_path(hex)) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match self.legacy_object_path(hex) {
                    Some(legacy) => File::open(legacy)?,
                    None => return Err(error),
                }
            }
            other => other?,
        };
        let mut file = File::create_new(target)?;
        io::copy(&mut source, &mut file)
    }

    /// Make sure the partition has the object `hex`, copying it from the run's legacy store
    /// when only that has it (the run's own directory is only read).
    pub(crate) fn import(&self, hex: &str) -> io::Result<()> {
        if self.object_path(hex).is_file() {
            return Ok(());
        }
        let legacy = self
            .legacy_object_path(hex)
            .filter(|path| path.is_file())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("the object {hex} is missing from the object store"),
                )
            })?;
        let (stored, _) = self.put_file(&legacy)?;
        if stored != hex {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("the object {hex} of the legacy store does not have that digest"),
            ));
        }
        Ok(())
    }

    /// Store a manifest under its revision identifier in the partition, then the run's marker
    /// of it (both idempotent); returns the identifier. Fails when the run's directory is gone: a
    /// scan that nobody waits for may end after the release of its run, and a marker that came
    /// back would keep the content for good.
    pub fn save(&self, manifest: &Manifest) -> io::Result<RevisionId> {
        let revision = revision_of(manifest);
        let document = || {
            let entries: Vec<Value> = manifest
                .iter()
                .map(|(path, item)| {
                    json!([path, item.kind.tree_kind().code(), item.hex, item.size])
                })
                .collect();
            json!({"version": 1, "entries": entries}).to_string()
        };
        let mut text = None;
        let mut write = |path: &Path| {
            let text = text.get_or_insert_with(document);
            fsutil::atomic_write(path, text.as_bytes(), None)
        };
        let shared = self.manifest_path(revision.as_str());
        if !shared.is_file() {
            before(self.hook.as_ref(), "manifest")?;
            if let Some(parent) = shared.parent() {
                fsutil::create_dirs(parent)?;
            }
            write(&shared)?;
        }
        let marker = self.marker_path(revision.as_str());
        if let Some(marker) = marker.filter(|marker| !marker.is_file()) {
            before(self.hook.as_ref(), "marker")?;
            if let Some(parent) = marker.parent() {
                fsutil::create_dir(parent)?;
            }
            write(&marker)?;
        }
        Ok(revision)
    }

    /// The manifest of a revision: from the partition, else from the run's own markers; `None`
    /// when neither has it.
    pub fn load(&self, revision: &RevisionId) -> io::Result<Option<Manifest>> {
        if !is_tree_revision(revision.as_str()) {
            return Ok(None);
        }
        let candidates = [
            Some(self.manifest_path(revision.as_str())),
            self.marker_path(revision.as_str()),
        ];
        for path in candidates.into_iter().flatten() {
            if let Some(manifest) = read_manifest(&path, Some(revision))? {
                return Ok(Some(manifest));
            }
        }
        Ok(None)
    }

    /// Whether the partition itself has the manifest of `revision` (not only the run's marker).
    pub(crate) fn in_partition(&self, revision: &RevisionId) -> bool {
        is_tree_revision(revision.as_str()) && self.manifest_path(revision.as_str()).is_file()
    }
}

/// The name of a partition's lock file.
pub(crate) const LOCK_FILE: &str = "lock";

/// Where a store under `dir` keeps the object `hex`.
pub(crate) fn object_path(dir: &Path, hex: &str) -> PathBuf {
    dir.join("objects").join(&hex[..2]).join(&hex[2..])
}

/// Where a store under `dir` keeps the manifest of `revision`.
pub(crate) fn manifest_path(dir: &Path, revision: &str) -> PathBuf {
    dir.join("revisions")
        .join(format!("{}.json", fsutil::encode_name(revision)))
}

/// The manifest in the file `path`; `None` when there is no such file. With `revision`, its
/// content must have that identifier.
pub(crate) fn read_manifest(
    path: &Path,
    revision: Option<&RevisionId>,
) -> io::Result<Option<Manifest>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let bad = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("corrupt manifest {}", path.display()),
        )
    };
    let document: Value = serde_json::from_str(&text).map_err(|_| bad())?;
    let mut manifest = Manifest::new();
    for entry in document["entries"].as_array().ok_or_else(bad)? {
        let path = entry[0].as_str().ok_or_else(bad)?;
        let kind = entry[1]
            .as_str()
            .and_then(Kind::from_code)
            .ok_or_else(bad)?;
        let hex = entry[2]
            .as_str()
            .filter(|hex| hex.len() == 64 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .ok_or_else(bad)?;
        let size = entry[3].as_u64().ok_or_else(bad)?;
        manifest.insert(
            path.to_owned(),
            Item {
                kind,
                hex: hex.to_owned(),
                size,
            },
        );
    }
    if revision.is_some_and(|revision| revision_of(&manifest) != *revision) {
        return Err(bad());
    }
    Ok(Some(manifest))
}

fn hex_of(hasher: Sha256) -> String {
    hex(&hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Objects and manifests reach the disk with the directories they were renamed into.
    #[cfg(unix)]
    #[test]
    fn objects_and_manifests_are_flushed_with_their_directories() {
        let dir = tempfile::tempdir().unwrap();
        let store = fs::canonicalize(dir.path()).unwrap();
        let objects = Objects::new(store.clone());
        let hex = objects.put_bytes(b"bytes\n").unwrap();
        let path = objects.object_path(&hex);
        assert!(fsutil::synced::contains(path.parent().unwrap()));
        assert!(fsutil::synced::contains(
            path.parent().unwrap().parent().unwrap()
        ));
        let source = store.join("source.txt");
        fs::write(&source, "from a file\n").unwrap();
        let (hex, _) = objects.put_file(&source).unwrap();
        assert!(fsutil::synced::contains(
            objects.object_path(&hex).parent().unwrap()
        ));
        let mut manifest = Manifest::new();
        manifest.insert(
            "a.txt".into(),
            Item {
                kind: Kind::File,
                hex,
                size: 12,
            },
        );
        let revision = objects.save(&manifest).unwrap();
        let path = objects.manifest_path(revision.as_str());
        assert!(fsutil::synced::contains(path.parent().unwrap()));
    }

    #[test]
    fn manifests_round_trip_and_name_their_content() {
        let dir = tempfile::tempdir().unwrap();
        let objects = Objects::new(dir.path().to_path_buf());
        let hex = objects.put_bytes(b"hello\n").unwrap();
        assert_eq!(objects.get(&hex).unwrap(), b"hello\n");
        let mut manifest = Manifest::new();
        manifest.insert(
            "a.txt".into(),
            Item {
                kind: Kind::File,
                hex: hex.clone(),
                size: 6,
            },
        );
        let revision = objects.save(&manifest).unwrap();
        assert_eq!(objects.load(&revision).unwrap().unwrap(), manifest);
        manifest.get_mut("a.txt").unwrap().kind = Kind::Exec;
        assert_ne!(revision_of(&manifest), revision, "the mode is content");
        let big = dir.path().join("big.bin");
        let content: Vec<u8> = (0..(3 << 20)).map(|i| (i % 251) as u8).collect();
        fs::write(&big, &content).unwrap();
        let (big_hex, size) = objects.put_file(&big).unwrap();
        assert_eq!(size, content.len() as u64);
        assert_eq!(big_hex, fsutil::sha256_hex(&content));
        assert_eq!(objects.get(&big_hex).unwrap(), content);
    }
}
