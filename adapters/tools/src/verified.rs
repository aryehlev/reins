//! Verified diffs on the host side.
//!
//! A diff produced by a directory workspace (`Workspace::diff`, so every `result.diffs` entry
//! of a run on such a workspace and the `diff` artifact of `workspace.apply_patch`) is a
//! git-compatible unified diff preceded by verification lines:
//!
//! ```text
//! reins-diff: {"version":1,"base_revision":"rev_…","revision":"rev_…"}
//! reins-file: {"path":"src/calc.py","base":"sha256:…","result":"sha256:…","base_mode":"100644","result_mode":"100644"}
//!
//! diff --git a/src/calc.py b/src/calc.py
//! …
//! ```
//!
//! `git apply` ignores the verification lines (they precede the first `diff --git` line), so
//! the text also works as a plain patch. [`VerifiedDiff`] reads it, and
//! [`apply_to`](VerifiedDiff::apply_to) applies it to a directory (typically the original
//! checkout a disposable workspace was copied from) only when every file it touches has the
//! digest the diff names as its base; otherwise it fails with `stale_revision` and changes
//! nothing. Before anything is written the result is computed in memory and compared with the
//! result digests; then every new file is staged beside its destination and renamed into
//! place. [`fetch`] reads a run's diff artifact from an engine.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use reins_core::engine::Engine;
use reins_core::error::errors;
use reins_protocol::common::{BaseHashes, DiffRef, FileChange};
use reins_protocol::host::ArtifactEncoding;
use reins_protocol::ident::{Digest, RunId};
use reins_protocol::ErrorObject;

use crate::error;
use crate::fsutil;
use crate::objects::{digest_of_hex, Kind};
use crate::path::{self, Access};
use crate::vdiff::{self, Meta, Node, Parsed, Tree};

/// One file of a verified diff.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedFile {
    /// Path relative to the root.
    pub path: String,
    /// Digest before; `None`: the file must not exist.
    pub base: Option<Digest>,
    /// Digest after; `None`: the file is deleted.
    pub result: Option<Digest>,
}

/// A parsed verified diff.
#[derive(Clone, Debug)]
pub struct VerifiedDiff {
    text: String,
    parsed: Parsed,
    meta: Meta,
}

impl VerifiedDiff {
    /// Read a verified diff. The empty text is the diff of no change. Fails with
    /// `validation_failed` when the text is no diff or lacks verification lines for a file it
    /// changes.
    pub fn parse(text: &str) -> Result<Self, ErrorObject> {
        if text.trim().is_empty() {
            return Ok(Self {
                text: text.to_owned(),
                parsed: Parsed::default(),
                meta: Meta::default(),
            });
        }
        let parsed = vdiff::parse(text)
            .map_err(|problem| error::invalid(format!("not a usable diff: {problem}")))?;
        let meta = match (&parsed.meta, parsed.sections.is_empty()) {
            (Some(meta), _) => meta.clone(),
            (None, true) => Meta::default(),
            (None, false) => {
                return Err(error::invalid(
                    "the diff has no verification lines (reins-diff / reins-file)",
                ))
            }
        };
        for file in &meta.files {
            path::normalize(&file.path).map_err(|reason| error::bad_path(&file.path, reason))?;
        }
        Ok(Self {
            text: text.to_owned(),
            parsed,
            meta,
        })
    }

    /// The text.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Whether it changes nothing.
    pub fn is_empty(&self) -> bool {
        self.parsed.sections.is_empty()
    }

    /// The revision it starts from, when stated.
    pub fn base_revision(&self) -> Option<&str> {
        self.meta.base_revision.as_deref()
    }

    /// The revision it produces, when stated.
    pub fn revision(&self) -> Option<&str> {
        self.meta.revision.as_deref()
    }

    /// Every file with its base and result digests.
    pub fn files(&self) -> Vec<VerifiedFile> {
        self.meta
            .files
            .iter()
            .map(|file| VerifiedFile {
                path: file.path.clone(),
                base: file.base.as_deref().map(digest_of_hex),
                result: file.result.as_deref().map(digest_of_hex),
            })
            .collect()
    }

    /// How each file changes.
    pub fn changes(&self) -> Vec<FileChange> {
        self.parsed.changes()
    }

    /// Path → digest before (what `Workspace::apply_diff` expects).
    pub fn base_hashes(&self) -> BaseHashes {
        self.files()
            .into_iter()
            .map(|file| (file.path, file.base))
            .collect()
    }

    /// Path → digest after.
    pub fn result_hashes(&self) -> BaseHashes {
        self.files()
            .into_iter()
            .map(|file| (file.path, file.result))
            .collect()
    }

    /// `Ok` when every file under `dir` has its base digest; `stale_revision` listing the
    /// files that differ otherwise.
    pub fn check(&self, dir: &Path) -> Result<(), ErrorObject> {
        let dir = canonical(dir)?;
        let before = read_tree(&dir, &self.parsed)?;
        let stale = mismatches(&before, &self.meta, true);
        if stale.is_empty() {
            Ok(())
        } else {
            Err(error::stale(stale, None))
        }
    }

    /// Apply to `dir` after checking every base digest (see the module documentation).
    /// Returns the changed files.
    pub fn apply_to(&self, dir: &Path) -> Result<Vec<FileChange>, ErrorObject> {
        self.write(dir, false)
    }

    /// Undo on `dir`: every file must have its result digest; it gets its base content back.
    pub fn revert_from(&self, dir: &Path) -> Result<Vec<FileChange>, ErrorObject> {
        self.write(dir, true)
    }

    fn write(&self, dir: &Path, reverse: bool) -> Result<Vec<FileChange>, ErrorObject> {
        if self.is_empty() {
            return Ok(Vec::new());
        }
        let dir = canonical(dir)?;
        let parsed = if reverse {
            self.parsed.reversed().map_err(error::invalid)?
        } else {
            self.parsed.clone()
        };
        let before = read_tree(&dir, &parsed)?;
        let stale = mismatches(&before, &self.meta, !reverse);
        if !stale.is_empty() {
            return Err(error::stale(stale, None));
        }
        let mut after = before.clone();
        vdiff::apply(&parsed, &mut after).map_err(error::invalid)?;
        let wrong = mismatches(&after, &self.meta, reverse);
        if !wrong.is_empty() {
            return Err(error::invalid(format!(
                "the diff does not produce the content its verification lines state for {}",
                wrong.join(", ")
            )));
        }
        crate::workspace::apply_tree(&dir, &before, &after, |rel| locate(&dir, rel))?;
        Ok(parsed.changes())
    }
}

fn canonical(dir: &Path) -> Result<PathBuf, ErrorObject> {
    fs::canonicalize(dir)
        .ok()
        .filter(|dir| dir.is_dir())
        .ok_or_else(|| error::invalid(format!("{} is not a directory", dir.display())))
}

/// Where `rel` lies under `dir`: its parent resolved without leaving `dir`, the last
/// component not followed.
fn locate(dir: &Path, rel: &str) -> Result<PathBuf, ErrorObject> {
    let rel = path::normalize(rel).map_err(|reason| error::bad_path(rel, reason))?;
    if path::in_git_dir(&rel) {
        return Err(error::bad_path(&rel, "lies inside .git"));
    }
    match rel.rsplit_once('/') {
        Some((parent, name)) => {
            let parent = path::resolve(dir, parent, Access::Read)
                .map_err(|reason| error::bad_path(&rel, reason))?;
            Ok(parent.join(name))
        }
        None => Ok(dir.join(&rel)),
    }
}

fn read_tree(dir: &Path, parsed: &Parsed) -> Result<Tree, ErrorObject> {
    let mut tree = Tree::new();
    for rel in parsed.paths() {
        let full = locate(dir, &rel)?;
        let meta = match fs::symlink_metadata(&full) {
            Ok(meta) => meta,
            Err(problem) if problem.kind() == io::ErrorKind::NotFound => {
                tree.insert(rel, None);
                continue;
            }
            Err(problem) => return Err(error::io(&format!("reading {rel}"), &problem)),
        };
        let node = if meta.file_type().is_symlink() {
            let target =
                fs::read_link(&full).map_err(|problem| error::io("reading a link", &problem))?;
            Node {
                kind: Kind::Link,
                content: fsutil::link_bytes(&target),
            }
        } else if meta.is_dir() {
            return Err(error::bad_path(&rel, "is a directory"));
        } else if !meta.is_file() {
            // A named pipe would block the read; a socket or a device is no file to patch.
            return Err(error::not_regular(&rel));
        } else {
            let content = match fsutil::read_regular(&full) {
                Ok(content) => content,
                Err(problem) if problem.kind() == io::ErrorKind::NotFound => {
                    tree.insert(rel, None);
                    continue;
                }
                Err(problem) if fsutil::is_not_regular(&problem) => {
                    return Err(error::not_regular(&rel))
                }
                Err(problem) => return Err(error::io(&format!("reading {rel}"), &problem)),
            };
            Node {
                kind: if fsutil::is_executable(&meta) {
                    Kind::Exec
                } else {
                    Kind::File
                },
                content,
            }
        };
        tree.insert(rel, Some(node));
    }
    Ok(tree)
}

/// The files of `meta` whose content in `tree` differs from their base (`base` true) or result
/// digest.
fn mismatches(tree: &Tree, meta: &Meta, base: bool) -> Vec<String> {
    meta.files
        .iter()
        .filter(|file| {
            let wanted = if base { &file.base } else { &file.result };
            let actual = tree
                .get(&file.path)
                .cloned()
                .flatten()
                .map(|node| fsutil::sha256_hex(&node.content));
            actual != *wanted
        })
        .map(|file| file.path.clone())
        .collect()
}

/// Read the diff artifact a run's result names from `engine` and parse it; the artifact's
/// digest is checked when the reference states one.
pub async fn fetch(
    engine: &Engine,
    run: &RunId,
    diff: &DiffRef,
) -> Result<VerifiedDiff, ErrorObject> {
    let mut bytes = Vec::new();
    let mut offset = 0;
    loop {
        let chunk = engine
            .artifact(run, &diff.reference, Some(offset), Some(1_048_576))
            .await
            .map_err(|problem| problem.into_object())?;
        match chunk.encoding {
            ArtifactEncoding::Utf8 => bytes.extend_from_slice(chunk.content.as_bytes()),
            ArtifactEncoding::Base64 => {
                bytes.extend(fsutil::base64_decode(&chunk.content).map_err(|problem| {
                    errors::internal(format!("a bad artifact chunk: {problem}"))
                })?)
            }
        }
        if chunk.eof || chunk.next <= offset {
            break;
        }
        offset = chunk.next;
    }
    if let Some(expected) = &diff.digest {
        if reins_core::hash::digest(&bytes) != *expected {
            return Err(errors::internal(
                "the diff artifact does not have the digest its reference names",
            ));
        }
    }
    let text = String::from_utf8(bytes)
        .map_err(|_| errors::internal("the diff artifact is not UTF-8 text"))?;
    VerifiedDiff::parse(&text)
}
