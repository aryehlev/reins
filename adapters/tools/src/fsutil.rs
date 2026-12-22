//! File-system helpers: atomic writes, unique names, modes, hashing and base64.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sha2::{Digest as _, Sha256};

use crate::filter::TEMP_PREFIX;

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// A suffix no other call of this process (or, practically, of another process) produces.
pub(crate) fn unique() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    format!(
        "{}.{}.{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed),
        nanos % 1_000_000_000_000
    )
}

/// A temporary path next to `path`, in the same directory (so that a rename is atomic).
pub(crate) fn temp_beside(path: &Path) -> PathBuf {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    dir.join(format!("{TEMP_PREFIX}{}", unique()))
}

/// Lowercase hexadecimal.
pub(crate) fn hex(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        text.push(char::from_digit(u32::from(byte >> 4), 16).unwrap_or('0'));
        text.push(char::from_digit(u32::from(byte & 0x0f), 16).unwrap_or('0'));
    }
    text
}

/// The SHA-256 of `bytes` in hexadecimal.
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

/// The reason given for a path that is not a regular file (`data.reason` of the error).
pub(crate) const NOT_REGULAR: &str = "not a regular file";

/// The error of [`open_regular`] for a path that is not a regular file.
#[derive(Debug)]
struct NotRegular;

impl std::fmt::Display for NotRegular {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(NOT_REGULAR)
    }
}

impl std::error::Error for NotRegular {}

fn not_regular() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, NotRegular)
}

/// Whether `error` is the refusal of [`open_regular`] (and of the functions built on it).
pub(crate) fn is_not_regular(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.is::<NotRegular>())
}

/// Open the regular file at `path` (links followed) for reading, without ever blocking, and
/// return it with its metadata.
///
/// Opening a named pipe for reading waits until a writer opens it, and opening a device can do
/// things of its own, so anything but a regular file (a directory, a pipe, a socket, a device) is
/// refused before it is opened ([`is_not_regular`]). The check and the open are separate system
/// calls, so on Unix the file is opened with `O_NONBLOCK` (a pipe swapped in meanwhile opens at
/// once instead of waiting) and what was opened is checked again; the flag is cleared before the
/// file is returned.
pub(crate) fn open_regular(path: &Path) -> io::Result<(File, fs::Metadata)> {
    if !fs::metadata(path)?.is_file() {
        return Err(not_regular());
    }
    let file = open_nonblocking(path, true)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(not_regular());
    }
    clear_nonblocking(&file)?;
    Ok((file, meta))
}

/// The content of the rules file at `path` (a `.gitignore`) when it is a regular file of at most
/// `limit` bytes that is not a symbolic link; `None` when it is absent, a link, a directory, a
/// pipe, a socket or a device, larger than `limit` or unreadable. Never blocks: the file is
/// checked before it is opened, opened without following a link and without blocking (Unix), and
/// checked again.
pub(crate) fn read_rules_file(path: &Path, limit: u64) -> Option<Vec<u8>> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > limit {
        return None;
    }
    let file = open_nonblocking(path, false).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > limit {
        return None;
    }
    clear_nonblocking(&file).ok()?;
    let mut content = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    file.take(limit.saturating_add(1))
        .read_to_end(&mut content)
        .ok()?;
    (content.len() as u64 <= limit).then_some(content)
}

#[cfg(unix)]
fn open_nonblocking(path: &Path, follow: bool) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut flags = rustix::fs::OFlags::NONBLOCK;
    if !follow {
        flags |= rustix::fs::OFlags::NOFOLLOW;
    }
    let flag =
        i32::try_from(flags.bits()).map_err(|_| io::Error::other("the open flags do not fit"))?;
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(flag)
        .open(path)
}

#[cfg(not(unix))]
fn open_nonblocking(path: &Path, _follow: bool) -> io::Result<File> {
    File::open(path)
}

#[cfg(unix)]
fn clear_nonblocking(file: &File) -> io::Result<()> {
    use rustix::fs::{fcntl_getfl, fcntl_setfl, OFlags};
    let flags = fcntl_getfl(file)?;
    fcntl_setfl(file, flags.difference(OFlags::NONBLOCK))?;
    Ok(())
}

#[cfg(not(unix))]
fn clear_nonblocking(_file: &File) -> io::Result<()> {
    Ok(())
}

/// The whole content of the regular file at `path` ([`open_regular`]).
pub(crate) fn read_regular(path: &Path) -> io::Result<Vec<u8>> {
    let (mut file, meta) = open_regular(path)?;
    let mut content = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    file.read_to_end(&mut content)?;
    Ok(content)
}

/// Copy the regular file at `src` ([`open_regular`]) to a new file at `dst`, with its permission
/// bits, as `fs::copy` would (which opens the source without these checks). Returns the size.
pub(crate) fn copy_regular(src: &Path, dst: &Path) -> io::Result<u64> {
    let (mut source, meta) = open_regular(src)?;
    let mut target = File::create(dst)?;
    let size = io::copy(&mut source, &mut target)?;
    drop(target);
    fs::set_permissions(dst, meta.permissions())?;
    Ok(size)
}

/// The SHA-256 of a regular file's content in hexadecimal, read in chunks, and its size.
pub(crate) fn hash_file(path: &Path) -> io::Result<(String, u64)> {
    let (mut file, _) = open_regular(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    let mut size = 0u64;
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        size += read as u64;
        hasher.update(&buffer[..read]);
    }
    Ok((hex(&hasher.finalize()), size))
}

/// Flush the entries of the directory `dir` to disk, so that a rename, creation or removal in it
/// survives a crash of the operating system or a power cut, not only a crash of the process. A
/// file system that cannot flush a directory is accepted as it is.
///
/// On Unix the directory is opened and `fsync`ed (`F_FULLFSYNC` on Apple targets, which
/// `sync_all` uses there). On Windows it is opened with `FILE_FLAG_BACKUP_SEMANTICS` (the only way
/// to open a directory) and flushed with `FlushFileBuffers` (`sync_all`); `ERROR_ACCESS_DENIED`
/// and `ERROR_INVALID_FUNCTION` mean the file system does not flush directories. Elsewhere it is
/// a no-op.
pub(crate) fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(test)]
    synced::record(dir);
    match open_dir_for_sync(dir)?.map(|file| file.sync_all()) {
        Some(Err(error)) if cannot_flush_dirs(&error) => Ok(()),
        Some(result) => result,
        None => Ok(()),
    }
}

#[cfg(unix)]
fn open_dir_for_sync(dir: &Path) -> io::Result<Option<File>> {
    File::open(dir).map(Some)
}

#[cfg(windows)]
fn open_dir_for_sync(dir: &Path) -> io::Result<Option<File>> {
    use std::os::windows::fs::OpenOptionsExt;
    /// `FILE_FLAG_BACKUP_SEMANTICS`: required to open a directory.
    const BACKUP_SEMANTICS: u32 = 0x0200_0000;
    match fs::OpenOptions::new()
        .write(true)
        .custom_flags(BACKUP_SEMANTICS)
        .open(dir)
    {
        Ok(file) => Ok(Some(file)),
        Err(error) if cannot_flush_dirs(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(not(any(unix, windows)))]
fn open_dir_for_sync(_dir: &Path) -> io::Result<Option<File>> {
    Ok(None)
}

/// Whether `error` from opening or flushing a directory means the file system does not flush
/// directories: `EINVAL` or `ENOTSUP` on Unix, `ERROR_ACCESS_DENIED` (5) or
/// `ERROR_INVALID_FUNCTION` (1) on Windows.
fn cannot_flush_dirs(error: &io::Error) -> bool {
    if cfg!(windows) {
        matches!(error.raw_os_error(), Some(1 | 5))
    } else {
        matches!(
            error.kind(),
            io::ErrorKind::InvalidInput | io::ErrorKind::Unsupported
        )
    }
}

/// How long [`rename_retrying`] waits before each retry: 10 ms doubling up to 250 ms, ten
/// retries, 1.56 s in all.
pub(crate) const RENAME_RETRY_DELAYS_MS: [u64; 10] = [10, 20, 40, 80, 160, 250, 250, 250, 250, 250];

/// Whether a failed rename may succeed when retried: on Windows another process (an indexer, a
/// virus scanner, an editor) can hold the file for a moment without `FILE_SHARE_DELETE`, which
/// fails the rename with `ERROR_ACCESS_DENIED` (5) or `ERROR_SHARING_VIOLATION` (32).
pub(crate) fn rename_may_succeed_later(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::PermissionDenied
        || (cfg!(windows) && matches!(error.raw_os_error(), Some(5 | 32)))
}

/// Run `rename` and retry it after each delay of `delays` (through `sleep`) while it fails with
/// an error `retryable` accepts; the last error is returned when the delays run out. Returns the
/// number of attempts with the result, for the tests.
pub(crate) fn retry_rename(
    mut rename: impl FnMut() -> io::Result<()>,
    retryable: impl Fn(&io::Error) -> bool,
    delays: &[u64],
    mut sleep: impl FnMut(std::time::Duration),
) -> (usize, io::Result<()>) {
    let mut attempts = 0;
    let mut delays = delays.iter();
    loop {
        attempts += 1;
        match rename() {
            Err(error) if retryable(&error) => match delays.next() {
                Some(delay) => sleep(std::time::Duration::from_millis(*delay)),
                None => return (attempts, Err(error)),
            },
            result => return (attempts, result),
        }
    }
}

/// `fs::rename`; on Windows a rename that fails because another process holds the file for a
/// moment is retried ([`RENAME_RETRY_DELAYS_MS`]). A temporary file left beside the target by a
/// crash during the retries is removed like any other temporary file.
pub(crate) fn rename_retrying(from: &Path, to: &Path) -> io::Result<()> {
    if cfg!(windows) {
        retry_rename(
            || fs::rename(from, to),
            rename_may_succeed_later,
            &RENAME_RETRY_DELAYS_MS,
            std::thread::sleep,
        )
        .1
    } else {
        fs::rename(from, to)
    }
}

/// The directories [`sync_dir`] flushed, for the crate's tests.
#[cfg(test)]
pub(crate) mod synced {
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, PoisonError};

    static DIRS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

    pub(crate) fn record(dir: &Path) {
        DIRS.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(dir.to_path_buf());
    }

    /// Whether `dir` was flushed since the process started.
    pub(crate) fn contains(dir: &Path) -> bool {
        DIRS.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|synced| synced == dir)
    }
}

/// `fs::create_dir_all`, with each directory it creates flushed into its parent ([`sync_dir`]).
pub(crate) fn create_dirs(dir: &Path) -> io::Result<()> {
    let mut missing = Vec::new();
    let mut current = dir;
    while !current.is_dir() {
        missing.push(current.to_path_buf());
        match current.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => current = parent,
            _ => break,
        }
    }
    fs::create_dir_all(dir)?;
    for created in &missing {
        if let Some(parent) = created
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            sync_dir(parent)?;
        }
    }
    Ok(())
}

/// Create `dir` durably, unless it exists, in its parent, which must exist (`NotFound`).
pub(crate) fn create_dir(dir: &Path) -> io::Result<()> {
    match fs::create_dir(dir) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
        Ok(()) => dir.parent().map_or(Ok(()), sync_dir),
    }
}

/// Write `content` to `path` atomically and durably: a temporary file in the same directory,
/// flushed to disk, renamed over `path`, and the directory flushed ([`sync_dir`]). With `mode`
/// the file gets those permission bits (Unix).
pub(crate) fn atomic_write(path: &Path, content: &[u8], mode: Option<u32>) -> io::Result<()> {
    let temp = temp_beside(path);
    let result = (|| {
        let mut file = File::create(&temp)?;
        file.write_all(content)?;
        file.sync_all()?;
        drop(file);
        if let Some(mode) = mode {
            set_mode(&temp, mode)?;
        }
        rename_retrying(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result?;
    match path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        Some(parent) => sync_dir(parent),
        None => Ok(()),
    }
}

/// Write `content` to a new temporary file beside `path`, flushed to disk, and return its
/// location; the caller renames it into place (or removes it) and flushes the directory
/// ([`sync_dir`]).
pub(crate) fn stage(path: &Path, content: &[u8], mode: Option<u32>) -> io::Result<PathBuf> {
    let temp = temp_beside(path);
    let result = (|| {
        let mut file = File::create(&temp)?;
        file.write_all(content)?;
        file.sync_all()?;
        drop(file);
        if let Some(mode) = mode {
            set_mode(&temp, mode)?;
        }
        Ok(())
    })();
    match result {
        Ok(()) => Ok(temp),
        Err(error) => {
            let _ = fs::remove_file(&temp);
            Err(error)
        }
    }
}

/// Set the permission bits of a file (Unix; a no-op elsewhere).
#[cfg(unix)]
pub(crate) fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

/// Set the permission bits of a file (Unix; a no-op elsewhere).
#[cfg(not(unix))]
pub(crate) fn set_mode(_path: &Path, _mode: u32) -> io::Result<()> {
    Ok(())
}

/// Whether metadata says the file is executable by its owner (Unix; never elsewhere).
#[cfg(unix)]
pub(crate) fn is_executable(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o100 != 0
}

/// Whether metadata says the file is executable by its owner (Unix; never elsewhere).
#[cfg(not(unix))]
pub(crate) fn is_executable(_meta: &fs::Metadata) -> bool {
    false
}

/// Create a symbolic link (Unix; an error elsewhere).
#[cfg(unix)]
pub(crate) fn symlink(target: &Path, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

/// Create a symbolic link (Unix; an error elsewhere).
#[cfg(not(unix))]
pub(crate) fn symlink(_target: &Path, _link: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "symbolic links are only supported on Unix",
    ))
}

/// The bytes of a link target as stored in a manifest.
#[cfg(unix)]
pub(crate) fn link_bytes(target: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    target.as_os_str().as_bytes().to_vec()
}

/// The bytes of a link target as stored in a manifest.
#[cfg(not(unix))]
pub(crate) fn link_bytes(target: &Path) -> Vec<u8> {
    target.to_string_lossy().into_owned().into_bytes()
}

/// A link target from manifest bytes.
#[cfg(unix)]
pub(crate) fn link_target(bytes: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
}

/// A link target from manifest bytes.
#[cfg(not(unix))]
pub(crate) fn link_target(bytes: &[u8]) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
}

/// Remove `dir` and its empty parents up to (not including) `root`.
pub(crate) fn remove_empty_parents(root: &Path, mut dir: PathBuf) {
    while dir.starts_with(root) && dir != root {
        if fs::remove_dir(&dir).is_err() {
            return;
        }
        if !dir.pop() {
            return;
        }
    }
}

/// Remove a directory tree if it exists. On Windows a removal refused because of read-only
/// entries (git marks its object files read-only there) clears their read-only attribute and is
/// tried once more.
pub(crate) fn remove_tree(path: &Path) -> io::Result<()> {
    remove_tree_with(path, cfg!(windows)).0
}

/// [`remove_tree`]; `clear_read_only` turns the retry on. Also returns whether the retry ran.
pub(crate) fn remove_tree_with(path: &Path, clear_read_only: bool) -> (io::Result<()>, bool) {
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => (Ok(()), false),
        Err(error) if clear_read_only && error.kind() == io::ErrorKind::PermissionDenied => {
            clear_read_only_below(path);
            match fs::remove_dir_all(path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => (Ok(()), true),
                other => (other, true),
            }
        }
        other => (other, false),
    }
}

/// Clear the read-only attribute of every file and directory under `path` (links are not
/// followed). Failures are left to the removal that follows.
fn clear_read_only_below(path: &Path) {
    let mut pending = vec![path.to_path_buf()];
    while let Some(current) = pending.pop() {
        let Ok(meta) = fs::symlink_metadata(&current) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.permissions().readonly() {
            let _ = make_writable(&current, meta.permissions());
        }
        if meta.is_dir() {
            if let Ok(entries) = fs::read_dir(&current) {
                pending.extend(entries.filter_map(|entry| entry.ok().map(|entry| entry.path())));
            }
        }
    }
}

/// Clear the read-only attribute (Windows: `FILE_ATTRIBUTE_READONLY`; on Unix, the owner's write
/// bit only).
fn make_writable(path: &Path, permissions: fs::Permissions) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = permissions;
        let mode = fs::symlink_metadata(path)?.permissions().mode();
        fs::set_permissions(path, fs::Permissions::from_mode(mode | 0o200))
    }
    #[cfg(not(unix))]
    {
        let mut permissions = permissions;
        // On Windows this clears exactly the read-only attribute, which is what is wanted.
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        fs::set_permissions(path, permissions)
    }
}

/// At most this many names of a root are read to probe it without writing ([`name_folding`]).
const PROBE_LISTING: usize = 4096;

/// Whether the file system holding `root` folds names (looks them up ignoring letter case, as
/// NTFS and APFS do by default).
///
/// Without writing anything into `root`: a name of `root` with an ASCII letter is looked up with
/// the case of its letters swapped, a spelling no entry of `root` has; finding it means the file
/// system folds. When `root` has no such name (or more than 4096 entries), a probe file is
/// created in `scratch` (a directory of the provider's state, normally on the same file system)
/// in lower case, looked up in upper case and removed; `false` when even that is not possible.
pub(crate) fn name_folding(root: &Path, scratch: &Path) -> bool {
    if let Some(folds) = probe_without_writing(root) {
        return folds;
    }
    let name = format!("{TEMP_PREFIX}probe.{}", unique());
    let lower = scratch.join(&name);
    if File::create_new(&lower).is_err() {
        return false;
    }
    let folds = fs::symlink_metadata(scratch.join(name.to_uppercase())).is_ok();
    let _ = fs::remove_file(&lower);
    folds
}

fn probe_without_writing(root: &Path) -> Option<bool> {
    let mut names = std::collections::HashSet::new();
    for entry in fs::read_dir(root).ok()? {
        names.insert(entry.ok()?.file_name());
        if names.len() > PROBE_LISTING {
            return None;
        }
    }
    let swap = |name: &str| -> String {
        name.chars()
            .map(|c| {
                if c.is_ascii_lowercase() {
                    c.to_ascii_uppercase()
                } else {
                    c.to_ascii_lowercase()
                }
            })
            .collect()
    };
    let name = names.iter().filter_map(|name| name.to_str()).find(|name| {
        let swapped = swap(name);
        swapped != *name && !names.contains(std::ffi::OsStr::new(&swapped))
    })?;
    Some(fs::symlink_metadata(root.join(swap(name))).is_ok())
}

/// The longest name [`encode_name`] returns in its short form: the longest file name most file
/// systems hold (`NAME_MAX`).
pub(crate) const MAX_ENCODED_NAME: usize = 255;

/// Encode an identifier for use as one file name (specification section 12, rule 7): lowercase
/// letters, digits, `_` and `-` stay, every other byte becomes `%XX`, so `.`, `/` and `..` cannot
/// appear. Capital letters are encoded too: identifiers are compared exactly, and two that differ
/// only in case would be one name where the file system folds names (NTFS and APFS by default).
///
/// A name longer than [`MAX_ENCODED_NAME`] bytes (an identifier of 200 dots encodes to 600) is
/// replaced by its long form: `%%` and the hexadecimal SHA-256 of the identifier. `%` itself is
/// always encoded (`%25`), so `%%` never occurs in a short form and the two forms never collide.
pub(crate) fn encode_name(id: &str) -> String {
    let mut out = String::with_capacity(id.len());
    for byte in id.bytes() {
        if byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_' || byte == b'-' {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    if out.len() > MAX_ENCODED_NAME {
        return format!("%%{}", sha256_hex(id.as_bytes()));
    }
    out
}

/// How long a writer of the object store waits for its lock while garbage collection holds it
/// ([`lock_file`]): 10 minutes. A constant, not a setting: garbage collection holds a partition
/// only while it reads the markers and deletes what they do not name.
pub(crate) const LOCK_WAIT: Duration = Duration::from_secs(600);

/// How long a claim of a run waits for another claimant, and an open of a workspace for another
/// open of it ([`lock_soon`]): 5 seconds. A constant, not a setting: the holder may be copying a
/// large repository, or may be stopped, so the caller is told to try again later instead.
pub(crate) const OPEN_WAIT: Duration = Duration::from_secs(5);

/// The first and the longest pause between two attempts of [`poll_lock`] and [`lock_soon`].
const LOCK_POLL_MS: (u64, u64) = (1, 100);

/// The two ways a lock file is held.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LockKind {
    /// Held by any number of holders at once (the writers and readers of a partition).
    Shared,
    /// Held by one holder alone (garbage collection).
    Exclusive,
}

/// A held lock on a lock file, released when dropped (or when the process ends).
#[derive(Debug)]
pub(crate) struct FileLock {
    #[cfg_attr(windows, allow(dead_code))]
    file: File,
}

#[cfg(not(windows))]
impl Drop for FileLock {
    /// Closing the file is not enough: a process this one is starting on another thread shares
    /// its open files until it runs its program, and `flock` lasts until the last of them is
    /// closed. Unlocking releases it for all of them.
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Take `kind` on the lock file `path` (created when missing) without waiting: `Ok(None)` when a
/// holder of a conflicting kind has it. On Windows the file is opened with a share mode (none
/// for `Exclusive`, read and write for `Shared`), and a sharing violation means it is held;
/// elsewhere it is `flock` (`File::try_lock`, `File::try_lock_shared`). Both are per open file,
/// so two holders in one process exclude each other as two processes do, and both are released
/// by the system when their holder dies. A lock on a file that was removed or moved away between
/// the opening and the locking excludes nobody who opens `path` now: it is given back and counts
/// as not taken, so a holder may remove its lock file.
pub(crate) fn try_lock_file(path: &Path, kind: LockKind) -> io::Result<Option<FileLock>> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        /// `FILE_SHARE_READ | FILE_SHARE_WRITE`.
        const SHARE_READ_WRITE: u32 = 0x1 | 0x2;
        let share = match kind {
            LockKind::Shared => SHARE_READ_WRITE,
            LockKind::Exclusive => 0,
        };
        match fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(share)
            .open(path)
        {
            Ok(file) => Ok(Some(FileLock { file })),
            // ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION.
            Err(error) if matches!(error.raw_os_error(), Some(32 | 33)) => Ok(None),
            Err(error) => Err(error),
        }
    }
    #[cfg(not(windows))]
    {
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        try_lock_opened(file, path, kind)
    }
}

/// The second half of [`try_lock_file`]: `file` was opened at `path`.
#[cfg(not(windows))]
fn try_lock_opened(file: File, path: &Path, kind: LockKind) -> io::Result<Option<FileLock>> {
    let taken = match kind {
        LockKind::Shared => file.try_lock_shared(),
        LockKind::Exclusive => file.try_lock(),
    };
    match taken {
        Ok(()) => {
            let lock = FileLock { file };
            Ok(is_at(&lock.file, path)?.then_some(lock))
        }
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(error)) => Err(error),
    }
}

/// Whether `path` still names the open file `file`.
#[cfg(not(windows))]
fn is_at(file: &File, path: &Path) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let held = file.metadata()?;
    match fs::metadata(path) {
        Ok(found) => Ok(found.dev() == held.dev() && found.ino() == held.ino()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

impl FileLock {
    /// Whether the locked file is still the one at `path`. Windows neither removes nor moves a
    /// file, or a directory with a file, that is open without sharing.
    pub(crate) fn is_at(&self, path: &Path) -> bool {
        #[cfg(windows)]
        {
            let _ = path;
            true
        }
        #[cfg(not(windows))]
        is_at(&self.file, path).unwrap_or(false)
    }
}

/// Take `kind` on the lock file `path`, waiting at most `wait` while it is held.
pub(crate) fn lock_file(path: &Path, kind: LockKind, wait: Duration) -> io::Result<FileLock> {
    poll_lock(|| try_lock_file(path, kind), wait, std::thread::sleep)
}

/// Run `attempt` until it returns a lock, pausing (through `sleep`) 1 ms, then twice as long
/// each time up to 100 ms, for at most `wait` in all; then fail with `WouldBlock`. Errors of
/// `attempt` are returned at once.
pub(crate) fn poll_lock<T>(
    mut attempt: impl FnMut() -> io::Result<Option<T>>,
    wait: Duration,
    mut sleep: impl FnMut(Duration),
) -> io::Result<T> {
    let mut waited = Duration::ZERO;
    let mut pause = Duration::from_millis(LOCK_POLL_MS.0);
    loop {
        if let Some(lock) = attempt()? {
            return Ok(lock);
        }
        if waited >= wait {
            return Err(still_held(wait));
        }
        let step = pause.min(wait - waited);
        sleep(step);
        waited += step;
        pause = (pause * 2).min(Duration::from_millis(LOCK_POLL_MS.1));
    }
}

/// Run `attempt` until it returns a lock, as [`poll_lock`] does, but in async code and for at most
/// [`OPEN_WAIT`]: the pauses occupy no thread, and a caller that goes away waits no longer.
/// `attempt` never waits.
pub(crate) async fn lock_soon<T>(
    mut attempt: impl FnMut() -> io::Result<Option<T>>,
) -> io::Result<T> {
    let mut waited = Duration::ZERO;
    let mut pause = Duration::from_millis(LOCK_POLL_MS.0);
    loop {
        if let Some(lock) = attempt()? {
            return Ok(lock);
        }
        if waited >= OPEN_WAIT {
            return Err(still_held(OPEN_WAIT));
        }
        tokio::time::sleep(pause).await;
        waited += pause;
        pause = (pause * 2).min(Duration::from_millis(LOCK_POLL_MS.1));
    }
}

/// The error of a wait that ran out.
fn still_held(wait: Duration) -> io::Error {
    io::Error::new(
        io::ErrorKind::WouldBlock,
        format!(
            "the lock stayed held by another process or task for {} s",
            wait.as_secs()
        ),
    )
}

/// Decode standard base64 (with or without padding; ASCII white space is ignored).
pub fn base64_decode(text: &str) -> Result<Vec<u8>, String> {
    fn value(byte: u8) -> Option<u32> {
        match byte {
            b'A'..=b'Z' => Some(u32::from(byte - b'A')),
            b'a'..=b'z' => Some(u32::from(byte - b'a') + 26),
            b'0'..=b'9' => Some(u32::from(byte - b'0') + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let symbols: Vec<u8> = text
        .bytes()
        .filter(|byte| !byte.is_ascii_whitespace())
        .collect();
    let trimmed: &[u8] = {
        let mut end = symbols.len();
        while end > 0 && symbols[end - 1] == b'=' {
            end -= 1;
        }
        if symbols.len() - end > 2 {
            return Err("too much padding".to_owned());
        }
        &symbols[..end]
    };
    if trimmed.len() % 4 == 1 {
        return Err("the length is not valid base64".to_owned());
    }
    let mut out = Vec::with_capacity(trimmed.len() * 3 / 4);
    for chunk in trimmed.chunks(4) {
        let mut n = 0u32;
        for (index, byte) in chunk.iter().enumerate() {
            let digit =
                value(*byte).ok_or_else(|| format!("{:?} is not base64", char::from(*byte)))?;
            n |= digit << (18 - 6 * index);
        }
        let bytes = [(n >> 16) as u8, (n >> 8) as u8, n as u8];
        out.extend_from_slice(&bytes[..chunk.len() - 1]);
    }
    Ok(out)
}

/// Whether content is text a unified diff can carry: UTF-8 without NUL.
pub(crate) fn is_text(content: &[u8]) -> bool {
    !content.contains(&0) && std::str::from_utf8(content).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_round_trip() {
        for bytes in [
            &b""[..],
            b"f",
            b"fo",
            b"foo",
            b"foob",
            b"fooba",
            b"foobar",
            &[0, 255, 254, 1],
        ] {
            let encoded = reins_core::engine::base64(bytes);
            assert_eq!(base64_decode(&encoded).unwrap(), bytes);
        }
        assert!(base64_decode("a").is_err());
        assert!(base64_decode("@@@@").is_err());
    }

    /// Review finding: a rename or a new directory reached the disk only when the operating
    /// system got round to it, so a power cut could lose a manifest or an object the durable run
    /// journal already names. The directories are now flushed (on Windows too).
    #[test]
    fn writes_reach_the_disk_with_their_directories() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let nested = root.join("a/b");
        create_dirs(&nested).unwrap();
        assert!(nested.is_dir());
        assert!(synced::contains(&root), "a was created in the root");
        assert!(synced::contains(&root.join("a")), "b was created in a");
        let file = nested.join("f");
        atomic_write(&file, b"x", None).unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"x");
        assert!(synced::contains(&nested), "f was renamed into b");
        // Directories that exist are left alone.
        create_dirs(&root).unwrap();
    }

    /// The second line of defence of [`open_regular`]: a named pipe that is opened all the same
    /// (as one swapped in after the type check would be) opens at once and is refused.
    #[cfg(unix)]
    #[test]
    fn a_named_pipe_opens_without_blocking_and_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let pipe = dir.path().join("pipe");
        let status = std::process::Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .unwrap();
        assert!(status.success());
        let (sender, receiver) = std::sync::mpsc::channel();
        let opened = pipe.clone();
        std::thread::spawn(move || {
            let file = open_nonblocking(&opened, true);
            let _ = sender.send(file.map(|file| file.metadata().map(|meta| meta.is_file())));
        });
        let result = receiver.recv_timeout(std::time::Duration::from_secs(20));
        if result.is_err() {
            // Let the blocked open return before failing.
            let _ = fs::OpenOptions::new().write(true).open(&pipe);
            panic!("opening a named pipe blocked");
        }
        assert!(
            !result.unwrap().unwrap().unwrap(),
            "a pipe is no regular file"
        );
        let refused = open_regular(&pipe).unwrap_err();
        assert!(is_not_regular(&refused), "{refused}");
        assert_eq!(refused.to_string(), NOT_REGULAR);
        assert!(is_not_regular(&read_regular(&pipe).unwrap_err()));
        assert!(is_not_regular(&hash_file(&pipe).unwrap_err()));
        assert!(is_not_regular(&read_regular(dir.path()).unwrap_err()));
        // A regular file reads, and its descriptor is a blocking one again.
        let file = dir.path().join("file");
        fs::write(&file, b"content").unwrap();
        let (opened, meta) = open_regular(&file).unwrap();
        assert_eq!(meta.len(), 7);
        let flags = rustix::fs::fcntl_getfl(&opened).unwrap();
        assert!(!flags.contains(rustix::fs::OFlags::NONBLOCK));
        assert_eq!(read_regular(&file).unwrap(), b"content");
        let copy = dir.path().join("copy");
        assert_eq!(copy_regular(&file, &copy).unwrap(), 7);
        assert_eq!(fs::read(&copy).unwrap(), b"content");
        assert!(is_not_regular(&copy_regular(&pipe, &copy).unwrap_err()));
    }

    #[test]
    fn names_are_encoded() {
        assert_eq!(encode_name("run_1"), "run_1");
        assert_eq!(encode_name("../x"), "%2E%2E%2Fx");
        assert_eq!(encode_name("50%"), "50%25");
        assert_eq!(encode_name("Fix-1"), "%46ix-1");
    }

    /// Identifiers that differ get names that differ also after folding, in both forms.
    #[test]
    fn names_stay_apart_where_the_file_system_folds_them() {
        for id in ["run_a", "é", "a.b", &"a".repeat(200)] {
            let capitals = id.to_uppercase();
            let (first, second) = (encode_name(id), encode_name(&capitals));
            assert_ne!(first.to_lowercase(), second.to_lowercase(), "{id}");
        }
    }

    /// C21: a name whose encoding exceeds 255 bytes gets the long form `%%<sha256>`; the longest
    /// short form is kept as it is. Revert check: without the long form, 200 dots encode to 600
    /// bytes.
    #[test]
    fn long_names_get_the_long_form() {
        let dots = ".".repeat(200);
        let long = encode_name(&dots);
        assert_eq!(long, format!("%%{}", sha256_hex(dots.as_bytes())));
        assert_eq!(long.len(), 66);
        // 85 dots encode to exactly 255 bytes: the short form.
        let fits = ".".repeat(85);
        assert_eq!(encode_name(&fits), "%2E".repeat(85));
        assert_eq!(encode_name(&".".repeat(86)).len(), 66);
        assert_eq!(encode_name(&"a".repeat(200)), "a".repeat(200));
    }

    /// The pauses of [`poll_lock`] grow from 1 ms to 100 ms and stop at the bound.
    #[test]
    fn poll_lock_waits_within_its_bound() {
        let mut slept = Vec::new();
        let mut attempts = 0;
        let result: io::Result<()> = poll_lock(
            || {
                attempts += 1;
                Ok(None)
            },
            Duration::from_millis(300),
            |pause| slept.push(pause.as_millis()),
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::WouldBlock);
        assert_eq!(slept, [1, 2, 4, 8, 16, 32, 64, 100, 73]);
        assert_eq!(slept.iter().sum::<u128>(), 300);
        assert_eq!(attempts, slept.len() + 1);
        let mut left = 3;
        let taken = poll_lock(
            || {
                left -= 1;
                Ok((left == 0).then_some("lock"))
            },
            LOCK_WAIT,
            |_| {},
        );
        assert_eq!(taken.unwrap(), "lock");
        let failed: io::Result<()> =
            poll_lock(|| Err(io::Error::other("broken")), LOCK_WAIT, |_| {});
        assert_eq!(failed.unwrap_err().to_string(), "broken");
    }

    /// Shared holders coexist, an exclusive holder excludes everyone, also within one process.
    #[test]
    fn lock_files_exclude_as_their_kinds_say() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        let first = try_lock_file(&path, LockKind::Shared).unwrap().unwrap();
        let second = try_lock_file(&path, LockKind::Shared).unwrap().unwrap();
        assert!(try_lock_file(&path, LockKind::Exclusive).unwrap().is_none());
        drop((first, second));
        let exclusive = try_lock_file(&path, LockKind::Exclusive).unwrap().unwrap();
        assert!(try_lock_file(&path, LockKind::Shared).unwrap().is_none());
        assert!(try_lock_file(&path, LockKind::Exclusive).unwrap().is_none());
        let waited = lock_file(&path, LockKind::Shared, Duration::from_millis(20));
        assert_eq!(waited.unwrap_err().kind(), io::ErrorKind::WouldBlock);
        drop(exclusive);
        lock_file(&path, LockKind::Shared, Duration::ZERO).unwrap();
    }

    /// A lock file that its holder removed after it was opened here, or that moved away with its
    /// directory, is not the lock any more: whoever opens the path now gets another file.
    #[cfg(not(windows))]
    #[test]
    fn a_lock_file_that_is_gone_does_not_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        let open = || {
            let mut options = fs::OpenOptions::new();
            options.create(true).truncate(false).write(true);
            options.open(&path).unwrap()
        };
        let exclusive = LockKind::Exclusive;
        let (late, later) = (open(), open());
        fs::remove_file(&path).unwrap();
        assert!(try_lock_opened(late, &path, exclusive).unwrap().is_none());
        let next = try_lock_file(&path, exclusive).unwrap().unwrap();
        assert!(try_lock_opened(later, &path, exclusive).unwrap().is_none());
        drop(next);
        assert!(try_lock_opened(open(), &path, exclusive).unwrap().is_some());
    }

    /// A lock is released when it is dropped, also while a process that is being started still
    /// has the file (here a second handle on the same open file stands for it). Revert check:
    /// without the explicit unlock the second lock is refused.
    #[cfg(not(windows))]
    #[test]
    fn a_dropped_lock_is_free_although_a_child_still_has_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        for kind in [LockKind::Shared, LockKind::Exclusive] {
            let lock = try_lock_file(&path, kind).unwrap().unwrap();
            let child = lock.file.try_clone().unwrap();
            drop(lock);
            let next = try_lock_file(&path, LockKind::Exclusive).unwrap();
            assert!(next.is_some(), "{kind:?}");
            drop(child);
            // The child's end does not take the new holder's lock away.
            assert!(try_lock_file(&path, kind).unwrap().is_none(), "{kind:?}");
        }
    }

    /// WIN-TOOLS: a rename another process blocks for a moment is retried with a backoff, and
    /// gives up within its bound. Revert check: without the retry the first failure is final.
    #[test]
    fn rename_retrying_gives_up_after_its_bound() {
        let held = || io::Error::from(io::ErrorKind::PermissionDenied);
        for failures in [0, 1, 3, RENAME_RETRY_DELAYS_MS.len()] {
            let mut left = failures;
            let mut slept = Vec::new();
            let (attempts, result) = retry_rename(
                || {
                    if left == 0 {
                        return Ok(());
                    }
                    left -= 1;
                    Err(held())
                },
                rename_may_succeed_later,
                &RENAME_RETRY_DELAYS_MS,
                |delay| slept.push(delay.as_millis()),
            );
            assert!(result.is_ok(), "{failures}: {result:?}");
            assert_eq!(attempts, failures + 1);
            assert_eq!(slept.len(), failures);
        }
        // Held for good: ten retries, then the last error, after at most two seconds.
        let mut slept = std::time::Duration::ZERO;
        let (attempts, result) = retry_rename(
            || Err(held()),
            rename_may_succeed_later,
            &RENAME_RETRY_DELAYS_MS,
            |delay| slept += delay,
        );
        assert_eq!(attempts, RENAME_RETRY_DELAYS_MS.len() + 1);
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert!(slept <= std::time::Duration::from_secs(2), "{slept:?}");
        assert_eq!(slept, std::time::Duration::from_millis(1560));
        // Other errors are final at once.
        let (attempts, result) = retry_rename(
            || Err(io::Error::from(io::ErrorKind::NotFound)),
            rename_may_succeed_later,
            &RENAME_RETRY_DELAYS_MS,
            |_| panic!("no retry"),
        );
        assert_eq!(
            (attempts, result.unwrap_err().kind()),
            (1, io::ErrorKind::NotFound)
        );
        // The Windows codes: access denied (5) and sharing violation (32).
        assert!(rename_may_succeed_later(&io::Error::from_raw_os_error(32)) || !cfg!(windows));
        assert!(rename_may_succeed_later(&held()));
        assert!(!rename_may_succeed_later(&io::Error::from(
            io::ErrorKind::AlreadyExists
        )));
    }

    /// WIN-TOOLS: a tree with read-only entries is removed. On Unix a read-only file never
    /// stops the removal, so the retry is not taken; a read-only directory does (unless the
    /// process may ignore permissions), and clearing it lets the retry succeed.
    #[cfg(unix)]
    #[test]
    fn remove_tree_clears_read_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("tree");
        fs::create_dir_all(tree.join("objects/ab")).unwrap();
        let object = tree.join("objects/ab/cdef");
        fs::write(&object, "blob").unwrap();
        fs::set_permissions(&object, fs::Permissions::from_mode(0o444)).unwrap();
        let (result, retried) = remove_tree_with(&tree, true);
        result.unwrap();
        assert!(!retried, "a read-only file does not stop a removal on Unix");
        assert!(!tree.exists());

        fs::create_dir_all(tree.join("objects/ab")).unwrap();
        fs::write(&object, "blob").unwrap();
        let locked = tree.join("objects/ab");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
        // A process that may ignore permissions (root) removes it at once.
        let privileged = fs::write(locked.join("probe"), "x").is_ok();
        let (result, retried) = remove_tree_with(&tree, false);
        if privileged {
            result.unwrap();
            assert!(!retried);
            return;
        }
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert!(!retried);
        let (result, retried) = remove_tree_with(&tree, true);
        result.unwrap();
        assert!(retried);
        assert!(!tree.exists());
    }

    /// The Windows twin: git marks its object files read-only there, which stops a removal.
    #[cfg(windows)]
    #[test]
    fn remove_tree_clears_read_only() {
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("tree");
        fs::create_dir_all(tree.join("objects/ab")).unwrap();
        let object = tree.join("objects/ab/cdef");
        fs::write(&object, "blob").unwrap();
        let mut permissions = fs::metadata(&object).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&object, permissions).unwrap();
        remove_tree(&tree).unwrap();
        assert!(!tree.exists());
    }

    /// WIN-TOOLS (Windows only; compiled everywhere else): a directory is opened with
    /// `FILE_FLAG_BACKUP_SEMANTICS` and flushed.
    #[cfg(windows)]
    #[test]
    fn sync_dir_flushes_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("f"), "x").unwrap();
        sync_dir(dir.path()).unwrap();
        assert!(synced::contains(dir.path()));
    }

    /// The name-folding probe answers for this file system and leaves nothing behind, with
    /// names in the root to probe without writing and without them (a probe file in `scratch`).
    #[test]
    fn name_folding_probe_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let (root, scratch) = (dir.path().join("root"), dir.path().join("scratch"));
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&scratch).unwrap();
        let empty = name_folding(&root, &scratch);
        fs::write(root.join("Readme.md"), "x").unwrap();
        let named = name_folding(&root, &scratch);
        assert_eq!(empty, named);
        // Linux file systems used for tests tell letter case apart.
        if cfg!(target_os = "linux") {
            assert!(!named);
        }
        assert_eq!(fs::read_dir(&scratch).unwrap().count(), 0);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        // No scratch directory: the probe fails closed (no folding assumed).
        fs::remove_file(root.join("Readme.md")).unwrap();
        assert!(!name_folding(&root, &dir.path().join("missing")));
    }
}
