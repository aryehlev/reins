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
//! the text also works as a plain patch. [`VerifiedDiff`] reads it exactly as specification
//! section 5.6 states the format, and [`apply_to`](VerifiedDiff::apply_to) applies it with the
//! algorithm of that section to a directory (typically the original checkout a disposable
//! workspace was copied from): only when every path it touches has the digest and mode the diff
//! names as its base (otherwise `stale_revision` with `data.paths` and `data.expected`), with
//! every hunk at exactly its stated position, and after the result has been computed in memory
//! and compared with the result digests and modes; then every new file is staged beside its
//! destination and renamed into place. Every other refusal is `validation_failed` with
//! `data.reason` `bad_format`, `bad_path`, `not_regular` or `digest_mismatch`, and `data.file`
//! when a path is concerned; nothing is written then. [`fetch`] reads a run's diff artifact from
//! an engine.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use reins_core::engine::Engine;
use reins_core::error::errors;
use reins_protocol::common::{BaseHashes, ChangeKind, DiffRef, FileChange};
use reins_protocol::host::ArtifactEncoding;
use reins_protocol::ident::{Digest, RunId};
use reins_protocol::ErrorObject;

use crate::fsutil;
use crate::objects::{digest_of_hex, Kind};
use crate::path::{self, Access};
use crate::vdiff::{Node, Tree};

mod strict;

use strict::Strict;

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
    /// `None` for the empty text.
    strict: Option<Strict>,
}

impl VerifiedDiff {
    /// Read a verified diff (steps 1 to 3 of section 5.6: the verification lines, the paths and
    /// the sections). The empty text is the diff of no change. Fails with `validation_failed`,
    /// `data.reason` `bad_format` (or `bad_path` with `data.file` for a path the section does
    /// not allow) otherwise.
    pub fn parse(text: &str) -> Result<Self, ErrorObject> {
        let strict = if text.is_empty() {
            None
        } else {
            Some(strict::parse(text)?)
        };
        Ok(Self {
            text: text.to_owned(),
            strict,
        })
    }

    /// The text.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Whether it changes nothing.
    pub fn is_empty(&self) -> bool {
        self.strict.is_none()
    }

    /// The revision it starts from, when stated.
    pub fn base_revision(&self) -> Option<&str> {
        self.strict
            .as_ref()
            .map(|strict| strict.base_revision.as_str())
    }

    /// The revision it produces, when stated.
    pub fn revision(&self) -> Option<&str> {
        self.strict.as_ref().map(|strict| strict.revision.as_str())
    }

    fn strict_files(&self) -> &[strict::File] {
        self.strict
            .as_ref()
            .map_or(&[][..], |strict| strict.files.as_slice())
    }

    /// Every file with its base and result digests.
    pub fn files(&self) -> Vec<VerifiedFile> {
        self.strict_files()
            .iter()
            .map(|file| VerifiedFile {
                path: file.path.clone(),
                base: file.base.as_ref().map(|side| digest_of_hex(&side.hex)),
                result: file.result.as_ref().map(|side| digest_of_hex(&side.hex)),
            })
            .collect()
    }

    /// How each file changes.
    pub fn changes(&self) -> Vec<FileChange> {
        self.strict_files()
            .iter()
            .map(|file| FileChange {
                path: file.path.clone(),
                change: match (&file.base, &file.result) {
                    (None, _) => ChangeKind::Added,
                    (_, None) => ChangeKind::Deleted,
                    _ => ChangeKind::Modified,
                },
                from: None,
            })
            .collect()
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

    /// `Ok` when every path under `dir` has its base digest and mode (steps 4 and 5);
    /// `stale_revision` listing the paths that differ otherwise.
    pub fn check(&self, dir: &Path) -> Result<(), ErrorObject> {
        let Some(strict) = &self.strict else {
            return Ok(());
        };
        let dir = canonical(dir)?;
        let current = read_state(&dir, strict)?;
        strict.check_base(&current)
    }

    /// Apply to `dir` with the algorithm of section 5.6 (see the module documentation).
    /// Returns the changed files.
    pub fn apply_to(&self, dir: &Path) -> Result<Vec<FileChange>, ErrorObject> {
        match &self.strict {
            None => Ok(Vec::new()),
            Some(strict) => write(dir, strict).map(|()| self.changes()),
        }
    }

    /// Undo on `dir`: every path must have its result digest and mode; it gets its base back.
    /// The reverse diff is applied with the same algorithm (`stale_revision` then names the
    /// diff's `revision` as `data.expected`).
    pub fn revert_from(&self, dir: &Path) -> Result<Vec<FileChange>, ErrorObject> {
        let Some(strict) = &self.strict else {
            return Ok(Vec::new());
        };
        let reversed = strict.reversed()?;
        write(dir, &reversed)?;
        Ok(VerifiedDiff {
            text: String::new(),
            strict: Some(reversed),
        }
        .changes())
    }
}

/// Steps 4 to 9 on `dir`.
fn write(dir: &Path, strict: &Strict) -> Result<(), ErrorObject> {
    let dir = canonical(dir)?;
    let before = read_state(&dir, strict)?;
    strict.check_base(&before)?;
    let after = strict.apply(&before)?;
    let before: Tree = before.into_iter().collect();
    let after: Tree = after.into_iter().collect();
    crate::workspace::apply_tree(&dir, &before, &after, |rel| locate(&dir, rel))
        .map_err(with_reason)
}

/// A refusal of the writer (a backstop of step 8, or a directory that changed meanwhile) as a
/// refusal of section 5.6: `bad_path` when it names a path and no reason of its own.
fn with_reason(error: ErrorObject) -> ErrorObject {
    if error.code == reins_protocol::ErrorCode::ValidationFailed
        && error.data_member("file").is_some()
        && !matches!(
            error
                .data_member("reason")
                .and_then(|reason| reason.as_str()),
            Some(crate::error::LINKS_UNSUPPORTED_REASON | "not_regular" | "bad_path")
        )
    {
        error.with_data("reason", "bad_path")
    } else {
        error
    }
}

fn canonical(dir: &Path) -> Result<PathBuf, ErrorObject> {
    fs::canonicalize(dir)
        .ok()
        .filter(|dir| dir.is_dir())
        .ok_or_else(|| {
            errors::validation_failed("input", format!("{} is not a directory", dir.display()))
        })
}

/// Where `rel` (a path step 2 allows) lies under `dir`: its parent resolved without leaving
/// `dir`, the last component not followed.
fn locate(dir: &Path, rel: &str) -> Result<PathBuf, ErrorObject> {
    match rel.rsplit_once('/') {
        Some((parent, name)) => {
            let parent = path::resolve(dir, parent, Access::Read)
                .map_err(|reason| strict::bad_path(rel, reason))?;
            Ok(parent.join(name))
        }
        None => Ok(dir.join(rel)),
    }
}

/// Step 4: the state of each path of the diff under `dir`, without following links. A proper
/// prefix that is a file or a link, or a directory at the path, is `bad_path`; any other kind
/// of file at the path is `not_regular`.
fn read_state(dir: &Path, strict: &Strict) -> Result<BTreeMap<String, Option<Node>>, ErrorObject> {
    let mut state = BTreeMap::new();
    for file in &strict.files {
        let rel = file.path.as_str();
        let mut absent = false;
        let mut prefix = String::new();
        let segments: Vec<&str> = rel.split('/').collect();
        for segment in &segments[..segments.len() - 1] {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(segment);
            match fs::symlink_metadata(dir.join(&prefix)) {
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => return Err(strict::bad_path(rel, "lies beneath a file or a link")),
                Err(problem) if problem.kind() == io::ErrorKind::NotFound => {
                    absent = true;
                    break;
                }
                Err(problem) => return Err(crate::error::io(&format!("reading {rel}"), &problem)),
            }
        }
        if absent {
            state.insert(rel.to_owned(), None);
            continue;
        }
        let full = dir.join(rel);
        let meta = match fs::symlink_metadata(&full) {
            Ok(meta) => meta,
            Err(problem) if problem.kind() == io::ErrorKind::NotFound => {
                state.insert(rel.to_owned(), None);
                continue;
            }
            Err(problem) => return Err(crate::error::io(&format!("reading {rel}"), &problem)),
        };
        let node = if meta.file_type().is_symlink() {
            let target = fs::read_link(&full)
                .map_err(|problem| crate::error::io("reading a link", &problem))?;
            Node {
                kind: Kind::Link,
                content: fsutil::link_bytes(&target),
            }
        } else if meta.is_dir() {
            return Err(strict::bad_path(rel, "is a directory"));
        } else if !meta.is_file() {
            // A named pipe would block the read; a socket or a device is no file to patch.
            return Err(strict::not_regular(rel));
        } else {
            let content = match fsutil::read_regular(&full) {
                Ok(content) => content,
                Err(problem) if problem.kind() == io::ErrorKind::NotFound => {
                    state.insert(rel.to_owned(), None);
                    continue;
                }
                Err(problem) if fsutil::is_not_regular(&problem) => {
                    return Err(strict::not_regular(rel))
                }
                Err(problem) => return Err(crate::error::io(&format!("reading {rel}"), &problem)),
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
        state.insert(rel.to_owned(), Some(node));
    }
    Ok(state)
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
