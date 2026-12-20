//! Which kind of file system holds a store: network and FUSE file systems are refused by default.
//!
//! SQLite on a network file system is unsafe in two ways. WAL mode needs a shared-memory index
//! (`<file>-shm`) that is coherent only between processes on one host, and the byte-range locks
//! SQLite takes are advisory and implemented inconsistently by NFS and SMB. The result is silent
//! corruption, not an error, so [`SqliteStore::open`](crate::SqliteStore::open) checks the
//! directory of the file first (of the file a symbolic link at the store path names, as SQLite
//! follows it) and refuses the known-dangerous kinds, unless
//! [`SqliteOptions::allow_network_filesystem`](crate::SqliteOptions::allow_network_filesystem) is
//! set.
//!
//! The decision is made by pure functions of what the platform reports, so that it is tested on
//! every platform: the file-system magic number of `statfs` on Linux ([`classify_magic`]), the
//! file-system type name on macOS and the BSDs ([`classify_type_name`]), and the canonical path on
//! Windows ([`classify_windows_path`]). Anything not known to be dangerous is
//! [`FsKind::Local`]; a probe that fails is [`FsKind::Unknown`], which is allowed: detection must
//! never make a store unusable on an exotic but local file system.

use std::path::{Path, PathBuf};

/// What the file system of a store's directory is, as far as the platform tells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsKind {
    /// A local file system (or one not known to be dangerous).
    Local,
    /// A network or FUSE file system, with its short name (`nfs`, `smb`, `cifs`, `fuse`, `unc`,
    /// ...).
    Network(&'static str),
    /// The platform could not tell. Allowed.
    Unknown,
}

/// The kind of the Linux file system with the `statfs` magic number `magic` (`f_type`).
///
/// FUSE file systems (sshfs, s3fs and others) cannot be told apart, so every FUSE mount counts
/// as a network file system with the name `fuse`.
pub fn classify_magic(magic: u64) -> FsKind {
    // Magic numbers are 32 bits; `f_type` is a signed word on some targets.
    match magic & 0xFFFF_FFFF {
        0x6969 => FsKind::Network("nfs"),
        0x517B => FsKind::Network("smb"),
        0xFF53_4D42 => FsKind::Network("cifs"),
        0xFE53_4D42 => FsKind::Network("smb2"),
        0x5346_414F => FsKind::Network("afs"),
        0x00C3_6400 => FsKind::Network("ceph"),
        // Also WSL 2's view of Windows drives (`/mnt/c`).
        0x0102_1997 => FsKind::Network("9p"),
        0x7375_7245 => FsKind::Network("coda"),
        0x564C => FsKind::Network("ncp"),
        0x6573_5546 => FsKind::Network("fuse"),
        _ => FsKind::Local,
    }
}

/// The kind of the macOS or BSD file system whose `statfs` type name (`f_fstypename`) is `name`.
pub fn classify_type_name(name: &str) -> FsKind {
    match name {
        "nfs" => FsKind::Network("nfs"),
        "smbfs" => FsKind::Network("smbfs"),
        "afpfs" => FsKind::Network("afpfs"),
        "webdav" => FsKind::Network("webdav"),
        "ftp" => FsKind::Network("ftp"),
        _ if name.starts_with("macfuse") || name.starts_with("osxfuse") => FsKind::Network("fuse"),
        _ => FsKind::Local,
    }
}

/// The kind of a Windows directory from its canonical path (`std::fs::canonicalize`, which
/// resolves a mapped network drive to `\\?\UNC\server\share\...`).
pub fn classify_windows_path(canonical: &str) -> FsKind {
    if canonical.starts_with(r"\\?\UNC\") {
        return FsKind::Network("unc");
    }
    if canonical.starts_with(r"\\?\") || canonical.starts_with(r"\\.\") {
        return FsKind::Local;
    }
    if canonical.starts_with(r"\\") {
        return FsKind::Network("unc");
    }
    FsKind::Local
}

/// The kind of the file system that holds `directory` on this platform.
pub fn filesystem(directory: &Path) -> FsKind {
    let Ok(canonical) = std::fs::canonicalize(directory) else {
        return FsKind::Unknown;
    };
    probe(&canonical)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
#[allow(clippy::unnecessary_cast)]
fn probe(directory: &Path) -> FsKind {
    match rustix::fs::statfs(directory) {
        // `f_type` is a signed word on some targets; the magic numbers are its low 32 bits.
        Ok(stat) => classify_magic(stat.f_type as u64),
        Err(_) => FsKind::Unknown,
    }
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "dragonfly"
))]
// `f_fstypename` holds `c_char`s, signed on some targets and unsigned on others.
#[allow(clippy::unnecessary_cast)]
fn probe(directory: &Path) -> FsKind {
    match rustix::fs::statfs(directory) {
        Ok(stat) => {
            let name: Vec<u8> = stat
                .f_fstypename
                .iter()
                .take_while(|&&byte| byte != 0)
                .map(|&byte| byte as u8)
                .collect();
            match std::str::from_utf8(&name) {
                Ok(name) => classify_type_name(name),
                Err(_) => FsKind::Unknown,
            }
        }
        Err(_) => FsKind::Unknown,
    }
}

#[cfg(windows)]
fn probe(directory: &Path) -> FsKind {
    match directory.to_str() {
        Some(text) => classify_windows_path(text),
        None => FsKind::Unknown,
    }
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "dragonfly",
    windows
)))]
fn probe(_directory: &Path) -> FsKind {
    FsKind::Unknown
}

/// The directory whose file system decides for the store file `path`: its parent, or the current
/// directory for a bare file name.
pub(crate) fn directory_of(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

/// The most symbolic links [`store_directory`] follows from the store path, as many as Linux
/// follows in one path lookup. A longer chain is left where it stops: SQLite cannot open it.
pub(crate) const MAX_LINKS: usize = 40;

/// The directories whose file systems decide for the store path `path`: the one that holds the
/// file the symbolic links at `path` name ([`store_directory`]) and, on Windows, also the one of
/// `path` itself. SQLite's Unix VFS follows the links and keeps `-wal` and `-shm` next to the
/// database file; the Windows VFS leaves them next to the link while the system opens the file
/// the link names.
pub(crate) fn store_directories(path: &Path) -> Vec<PathBuf> {
    let resolved = store_directory(path);
    let mut directories = Vec::with_capacity(2);
    if cfg!(windows) && directory_of(path) != resolved.as_path() {
        directories.push(directory_of(path).to_path_buf());
    }
    directories.push(resolved);
    directories
}

/// The directory that holds the file SQLite opens for the store path `path`. SQLite follows a
/// symbolic link at `path` (and a chain of them) and keeps the database, its `-wal` and its `-shm`
/// next to the file the link names, so that directory decides, not the one of the link: a link on
/// a local disk to a file on a network file system is that network file system. A link whose
/// target does not exist yet is followed too, as SQLite creates the target. The links of the
/// directories on the way are resolved by [`filesystem`], which canonicalizes the directory.
pub(crate) fn store_directory(path: &Path) -> PathBuf {
    let mut current = path.to_path_buf();
    for _ in 0..MAX_LINKS {
        let is_link = std::fs::symlink_metadata(&current)
            .map(|metadata| metadata.file_type().is_symlink())
            .unwrap_or(false);
        if !is_link {
            break;
        }
        let Ok(target) = std::fs::read_link(&current) else {
            break;
        };
        // A relative target is relative to the directory of the link (`join` keeps an absolute
        // one as it is).
        current = directory_of(&current).join(target);
    }
    directory_of(&current).to_path_buf()
}

/// A function that tells the file system of a directory. The default is [`filesystem`]; tests
/// substitute one through [`SqliteOptions::with_filesystem_probe`](crate::SqliteOptions).
#[doc(hidden)]
#[derive(Clone, Copy)]
pub struct FilesystemProbe(pub fn(&Path) -> FsKind);

impl Default for FilesystemProbe {
    fn default() -> Self {
        Self(filesystem)
    }
}

impl std::fmt::Debug for FilesystemProbe {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("FilesystemProbe")
    }
}

impl PartialEq for FilesystemProbe {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::fn_addr_eq(self.0, other.0)
    }
}

impl Eq for FilesystemProbe {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_linux_magics() {
        for (magic, name) in [
            (0x6969, "nfs"),
            (0x517B, "smb"),
            (0xFF53_4D42, "cifs"),
            (0xFE53_4D42, "smb2"),
            (0x5346_414F, "afs"),
            (0x00C3_6400, "ceph"),
            (0x0102_1997, "9p"),
            (0x7375_7245, "coda"),
            (0x564C, "ncp"),
            (0x6573_5546, "fuse"),
        ] {
            assert_eq!(classify_magic(magic), FsKind::Network(name), "{magic:#x}");
        }
        // A sign-extended 32-bit word (CIFS on a target whose `f_type` is an i32).
        assert_eq!(
            classify_magic(0xFF53_4D42u32 as i32 as i64 as u64),
            FsKind::Network("cifs")
        );
        // ext4 (also ext2 and ext3), xfs, btrfs, tmpfs, overlayfs, zfs: local.
        for magic in [
            0xEF53,
            0x5846_5342,
            0x9123_683E,
            0x0102_1994,
            0x794C_7630,
            0x2FC1_2FC1,
        ] {
            assert_eq!(classify_magic(magic), FsKind::Local, "{magic:#x}");
        }
    }

    #[test]
    fn classifies_bsd_type_names() {
        for (name, kind) in [
            ("nfs", FsKind::Network("nfs")),
            ("smbfs", FsKind::Network("smbfs")),
            ("afpfs", FsKind::Network("afpfs")),
            ("webdav", FsKind::Network("webdav")),
            ("ftp", FsKind::Network("ftp")),
            ("macfuse", FsKind::Network("fuse")),
            ("macfuse_sshfs", FsKind::Network("fuse")),
            ("osxfuse", FsKind::Network("fuse")),
            ("apfs", FsKind::Local),
            ("hfs", FsKind::Local),
            ("ufs", FsKind::Local),
            ("zfs", FsKind::Local),
            ("tmpfs", FsKind::Local),
            ("", FsKind::Local),
        ] {
            assert_eq!(classify_type_name(name), kind, "{name:?}");
        }
    }

    #[test]
    fn classifies_windows_canonical_paths() {
        for (path, kind) in [
            (r"\\?\UNC\srv\share\x", FsKind::Network("unc")),
            (r"\\?\UNC\srv\share", FsKind::Network("unc")),
            (r"\\srv\share\x", FsKind::Network("unc")),
            (r"\\?\C:\x", FsKind::Local),
            (r"\\?\C:\", FsKind::Local),
            (r"\\.\PhysicalDrive0", FsKind::Local),
            (r"C:\Users\x", FsKind::Local),
            ("/var/lib/reins", FsKind::Local),
        ] {
            assert_eq!(classify_windows_path(path), kind, "{path}");
        }
    }

    #[test]
    fn the_store_directory_of_a_bare_name_is_the_current_one() {
        assert_eq!(directory_of(Path::new("runs.db")), Path::new("."));
        assert_eq!(directory_of(Path::new("a/runs.db")), Path::new("a"));
        assert_eq!(directory_of(Path::new("/runs.db")), Path::new("/"));
    }

    /// The links at the store path are followed (relative to the link's directory, absolute,
    /// chained, dangling); a loop stops after [`MAX_LINKS`] hops.
    #[cfg(unix)]
    #[test]
    fn the_store_directory_follows_the_links_at_the_store_path() {
        use std::os::unix::fs::symlink;
        let base = tempfile::TempDir::new().unwrap();
        let (here, there) = (base.path().join("here"), base.path().join("there"));
        std::fs::create_dir_all(&here).unwrap();
        std::fs::create_dir_all(&there).unwrap();
        assert_eq!(store_directory(&here.join("plain.db")), here);
        symlink("../there/a.db", here.join("relative.db")).unwrap();
        assert_eq!(
            store_directory(&here.join("relative.db")),
            here.join("../there")
        );
        symlink(there.join("b.db"), here.join("absolute.db")).unwrap();
        assert_eq!(store_directory(&here.join("absolute.db")), there);
        symlink("absolute.db", here.join("chain.db")).unwrap();
        assert_eq!(store_directory(&here.join("chain.db")), there);
        symlink("loop.db", here.join("loop.db")).unwrap();
        assert_eq!(store_directory(&here.join("loop.db")), here);
    }

    #[test]
    fn a_missing_directory_is_unknown_and_a_real_one_is_classified() {
        assert_eq!(
            filesystem(Path::new("/no/such/directory/for/reins")),
            FsKind::Unknown
        );
        let directory = std::env::temp_dir();
        assert_ne!(filesystem(&directory), FsKind::Unknown);
    }
}
