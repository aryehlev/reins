//! File-system helpers: atomic writes, unique names, modes, hashing and base64.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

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

/// The SHA-256 of a file's content in hexadecimal, read in chunks, and its size.
pub(crate) fn hash_file(path: &Path) -> io::Result<(String, u64)> {
    let mut file = File::open(path)?;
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

/// Write `content` to `path` atomically: a temporary file in the same directory, flushed to disk,
/// then renamed over `path`. With `mode` the file gets those permission bits (Unix).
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
        fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// Write `content` to a new temporary file beside `path` and return its location; the caller
/// renames it into place (or removes it).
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

/// Remove a directory tree if it exists.
pub(crate) fn remove_tree(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// Encode an identifier for use as one file name (specification section 12, rule 7): letters,
/// digits, `_` and `-` stay, every other byte becomes `%XX`, so `.`, `/` and `..` cannot appear.
pub(crate) fn encode_name(id: &str) -> String {
    let mut out = String::with_capacity(id.len());
    for byte in id.bytes() {
        if byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-' {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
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

    #[test]
    fn names_are_encoded() {
        assert_eq!(encode_name("run_1"), "run_1");
        assert_eq!(encode_name("../x"), "%2E%2E%2Fx");
    }
}
