//! Snapshots: a content-addressed object store and the manifests that name revisions.
//!
//! Every file content a workspace has ever had at a computed revision is kept once, under its
//! SHA-256, in the run's object store; a revision is a manifest (path → kind, digest, size)
//! whose own digest is the revision identifier. Equal identifiers therefore denote identical
//! content, across every workspace of a run and across processes, and the content of any
//! revision of the run can be recovered to produce a diff.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use reins_protocol::ident::{Digest, RevisionId};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};

use crate::fsutil::{self, hex, temp_beside};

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

    fn code(self) -> &'static str {
        match self {
            Kind::File => "f",
            Kind::Exec => "x",
            Kind::Link => "l",
        }
    }

    fn from_code(code: &str) -> Option<Kind> {
        match code {
            "f" => Some(Kind::File),
            "x" => Some(Kind::Exec),
            "l" => Some(Kind::Link),
            _ => None,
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

/// The revision identifier of a manifest: `rev_` followed by the SHA-256 of its canonical
/// serialization (length-prefixed path, kind and digest of every entry, in path order).
pub fn revision_of(manifest: &Manifest) -> RevisionId {
    let mut hasher = Sha256::new();
    hasher.update(b"reins-tree-1\0");
    for (path, item) in manifest {
        hasher.update((path.len() as u64).to_be_bytes());
        hasher.update(path.as_bytes());
        hasher.update(item.kind.code().as_bytes());
        hasher.update(item.hex.as_bytes());
    }
    RevisionId::new(format!("rev_{}", hex(&hasher.finalize()))).expect("a valid identifier")
}

/// The object store and manifests of one run, under one directory.
#[derive(Clone, Debug)]
pub struct Objects {
    dir: PathBuf,
}

impl Objects {
    /// The store under `dir` (created on first write).
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    fn object_path(&self, hex: &str) -> PathBuf {
        self.dir.join("objects").join(&hex[..2]).join(&hex[2..])
    }

    fn manifest_path(&self, revision: &str) -> PathBuf {
        self.dir
            .join("revisions")
            .join(format!("{}.json", fsutil::encode_name(revision)))
    }

    /// Whether an object exists.
    pub fn has(&self, hex: &str) -> bool {
        self.object_path(hex).is_file()
    }

    /// Store `bytes`; returns their hexadecimal SHA-256.
    pub fn put_bytes(&self, bytes: &[u8]) -> io::Result<String> {
        let hex = fsutil::sha256_hex(bytes);
        let path = self.object_path(&hex);
        if !path.is_file() {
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
        if self.has(&hex) {
            return Ok((hex, length));
        }
        // Copy and hash in one pass, then name the object by what was copied.
        let staging = self.dir.join("objects");
        fs::create_dir_all(&staging)?;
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
        fs::read(self.object_path(hex))
    }

    /// Store a manifest under its revision identifier (idempotent); returns the identifier.
    pub fn save(&self, manifest: &Manifest) -> io::Result<RevisionId> {
        let revision = revision_of(manifest);
        let path = self.manifest_path(revision.as_str());
        if !path.is_file() {
            if let Some(parent) = path.parent() {
                fsutil::create_dirs(parent)?;
            }
            let entries: Vec<Value> = manifest
                .iter()
                .map(|(path, item)| json!([path, item.kind.code(), item.hex, item.size]))
                .collect();
            let document = json!({"version": 1, "entries": entries});
            fsutil::atomic_write(&path, document.to_string().as_bytes(), None)?;
        }
        Ok(revision)
    }

    /// The manifest of a revision, `None` when this store never saw it.
    pub fn load(&self, revision: &RevisionId) -> io::Result<Option<Manifest>> {
        let path = self.manifest_path(revision.as_str());
        let text = match fs::read_to_string(&path) {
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
            let hex = entry[2].as_str().ok_or_else(bad)?;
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
        if revision_of(&manifest) != *revision {
            return Err(bad());
        }
        Ok(Some(manifest))
    }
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
