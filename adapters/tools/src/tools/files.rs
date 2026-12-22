//! The workspace tools: `workspace.read`, `workspace.list`, `workspace.search`,
//! `workspace.diff`, `workspace.write`, `workspace.apply_patch`, `workspace.fork` and
//! `workspace.discard`.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use reins_core::call::{CancelToken, ProgressSink};
use reins_core::error::errors;
use reins_core::hash::digest;
use reins_core::tool::{PatchRef, Reconciliation, Tool, ToolCall, ToolOutput};
use reins_core::workspace::{Workspace, MAX_LIST_ENTRIES};
use reins_protocol::common::{
    ArtifactKind, ArtifactRef, BaseHashes, ChangeKind, EffectClass, FileChange, ToolSpec,
    WorkspaceKind,
};
use reins_protocol::ident::{ArtifactId, Digest, RevisionId, RunId};
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::{json, Map, Value};

use super::{
    artifact_schema, cut, digest_or_null, flag, integer, required, spec, string, workspace,
};
use crate::artifacts::{self, ArtifactSink, JoinedDiff, MAX_JOINED_DIFF_BYTES};
use crate::error;
use crate::fsutil;
use crate::objects::Kind;
use crate::vdiff::{self, Node, Tree};
use crate::workspace::DirWorkspace;

const READ_DEFAULT: u64 = 64 * 1024;
const READ_MAX: u64 = 1024 * 1024;
const LINE_MAX: usize = 400;
const SEARCH_FILE_MAX: usize = 4 * 1024 * 1024;
/// The most of one file `workspace.read` holds in memory; line ranges of a larger file are
/// counted from its start within this much.
const READ_WHOLE_MAX: u64 = 16 * 1024 * 1024;

fn path_arg(args: &Map<String, Value>) -> Result<String, ErrorObject> {
    let path = required(args, "path")?;
    crate::path::normalize(path).map_err(|reason| error::bad_path(path, reason))
}

/// The optional `revision` argument.
fn revision_arg(args: &Map<String, Value>) -> Result<Option<RevisionId>, ErrorObject> {
    string(args, "revision")?
        .map(|revision| {
            RevisionId::new(revision)
                .map_err(|problem| error::invalid_at("revision", problem.to_string()))
        })
        .transpose()
}

/// The digest of `path` at `revision`, for a file read only in part: a directory workspace
/// takes it from the revision's manifest; another workspace reaches only its current revision.
async fn hash_at(
    workspace: &dyn Workspace,
    revision: &RevisionId,
    path: &str,
) -> Result<Option<Digest>, ErrorObject> {
    if let Some(dir) = workspace
        .as_any()
        .and_then(|any| any.downcast_ref::<DirWorkspace>())
    {
        return dir.hash_at(revision, path).await;
    }
    if *revision != workspace.revision().await? {
        return Err(reins_core::error::errors::not_found(
            "revision",
            "revision",
            revision.as_str(),
        ));
    }
    workspace.hash(path).await
}

fn digest_value(digest: Option<&Digest>) -> Value {
    digest.map_or(Value::Null, |digest| Value::from(digest.as_str()))
}

/// A glob over workspace paths: a pattern without `/` matches file names, one with `/` matches
/// whole paths (`*` does not cross `/`, `**` does).
pub(crate) struct PathGlob {
    matcher: globset::GlobMatcher,
    whole: bool,
}

impl PathGlob {
    pub(crate) fn new(pattern: &str, argument: &str) -> Result<Self, ErrorObject> {
        let glob = globset::GlobBuilder::new(pattern)
            .literal_separator(true)
            .build()
            .map_err(|problem| {
                error::invalid_at(argument, format!("is not a valid glob: {problem}"))
            })?;
        Ok(Self {
            matcher: glob.compile_matcher(),
            whole: pattern.contains('/'),
        })
    }

    pub(crate) fn matches(&self, path: &str) -> bool {
        if self.whole {
            self.matcher.is_match(path)
        } else {
            self.matcher
                .is_match(path.rsplit('/').next().unwrap_or(path))
        }
    }
}

// ----------------------------------------------------------------------------------------
// workspace.read
// ----------------------------------------------------------------------------------------

/// `workspace.read`: one file, optionally a range of lines, up to a byte cap.
#[derive(Clone, Copy, Debug, Default)]
pub struct ReadTool;

#[async_trait]
impl Tool for ReadTool {
    fn spec(&self) -> ToolSpec {
        spec(
            "workspace.read",
            "Read a file of the workspace. Text comes back as UTF-8, other files base64-encoded. \
             start_line and end_line (1-based, inclusive) select lines of a text file; max_bytes \
             caps the content (default 65536). Of a file over 16 MiB only the first 16 MiB are \
             read (lines are counted within them; total_lines is left out). revision reads the \
             file as it was at a revision of this workspace's root (of this run, or of another \
             run of the same state directory) instead of its current content.",
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "minLength": 1, "description": "Workspace-relative path."},
                    "start_line": {"type": "integer", "minimum": 1},
                    "end_line": {"type": "integer", "minimum": 1},
                    "max_bytes": {"type": "integer", "minimum": 1, "maximum": READ_MAX},
                    "revision": {"type": "string", "minLength": 1, "description": "A revision to read instead of the current content."}
                },
                "required": ["path"],
                "additionalProperties": false
            }),
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "size": {"type": "integer", "minimum": 0},
                    "digest": {"type": "string"},
                    "encoding": {"enum": ["utf-8", "base64"]},
                    "content": {"type": "string"},
                    "truncated": {"type": "boolean"},
                    "total_lines": {"type": "integer", "minimum": 0},
                    "start_line": {"type": "integer", "minimum": 1},
                    "end_line": {"type": "integer", "minimum": 0}
                },
                "required": ["path", "size", "digest", "encoding", "content", "truncated"],
                "additionalProperties": false
            }),
            vec![EffectClass::FsRead],
            true,
            None,
        )
    }

    fn check(&self, args: &Map<String, Value>) -> Result<(), ErrorObject> {
        path_arg(args).map(drop)
    }

    fn paths(&self, args: &Map<String, Value>) -> Option<Vec<String>> {
        path_arg(args).ok().map(|path| vec![path])
    }

    async fn invoke(
        &self,
        call: ToolCall,
        _progress: ProgressSink,
        _cancel: CancelToken,
    ) -> Result<ToolOutput, ErrorObject> {
        let workspace = workspace(&call)?;
        let args = &call.args;
        let path = path_arg(args)?;
        let start = integer(args, "start_line", 1, u64::MAX)?;
        let end = integer(args, "end_line", 1, u64::MAX)?;
        let max = integer(args, "max_bytes", 1, READ_MAX)?.unwrap_or(READ_DEFAULT) as usize;
        let revision = revision_arg(args)?;
        // At most READ_WHOLE_MAX bytes are read; the digest of a larger file is computed by
        // the workspace (which streams it, or takes it from the revision's manifest) and its
        // content is read from the start only.
        let read = match &revision {
            None => workspace.read_limited(&path, READ_WHOLE_MAX).await,
            Some(revision) => {
                workspace
                    .read_at(revision, &path, READ_WHOLE_MAX as usize)
                    .await
            }
        };
        let (mut bytes, size) = read
            .map_err(error::at_path_argument)?
            .ok_or_else(|| error::no_file(&path))?;
        let whole = bytes.len() as u64 == size;
        let file_digest = if whole {
            digest(&bytes)
        } else {
            match &revision {
                None => workspace.hash(&path).await?,
                Some(revision) => hash_at(workspace.as_ref(), revision, &path).await?,
            }
            .ok_or_else(|| error::no_file(&path))?
        };
        if !whole {
            // A character cut at the end of the part read does not make the file binary.
            if let Err(problem) = std::str::from_utf8(&bytes) {
                if problem.error_len().is_none() {
                    bytes.truncate(problem.valid_up_to());
                }
            }
        }
        let mut value = json!({
            "path": path,
            "size": size,
            "digest": file_digest.as_str(),
        });
        if fsutil::is_text(&bytes) {
            let text = String::from_utf8_lossy(&bytes);
            let mut selected: &str = &text;
            // Whether the selection runs to the end of what was read.
            let mut reaches_end = true;
            if start.is_some() || end.is_some() {
                let lines: Vec<&str> = text.split_inclusive('\n').collect();
                let total = lines.len();
                let first = start.unwrap_or(1) as usize;
                let last = end.map_or(total, |end| (end as usize).min(total));
                if let (Some(start), Some(end)) = (start, end) {
                    if end < start {
                        return Err(error::invalid_at(
                            "end_line",
                            "must not be before start_line",
                        ));
                    }
                }
                let offset: usize = lines.iter().take(first - 1).map(|line| line.len()).sum();
                let length: usize = lines
                    .iter()
                    .skip(first - 1)
                    .take((last + 1).saturating_sub(first))
                    .map(|line| line.len())
                    .sum();
                selected = &text[offset.min(text.len())..(offset + length).min(text.len())];
                reaches_end = offset + length >= text.len();
                if whole {
                    value["total_lines"] = json!(total);
                }
                value["start_line"] = json!(first);
                value["end_line"] = json!(last.max(first - 1));
            }
            let (content, truncated) = cut(selected, max);
            value["encoding"] = json!("utf-8");
            value["content"] = json!(content);
            value["truncated"] = json!(truncated || (!whole && reaches_end));
        } else {
            let truncated = bytes.len() > max || !whole;
            let content = reins_core::engine::base64(&bytes[..bytes.len().min(max)]);
            value["encoding"] = json!("base64");
            value["content"] = json!(content);
            value["truncated"] = json!(truncated);
        }
        Ok(ToolOutput::new(value))
    }
}

// ----------------------------------------------------------------------------------------
// workspace.list
// ----------------------------------------------------------------------------------------

/// `workspace.list`: the files of the workspace (ignore rules applied), optionally filtered by
/// a glob, up to a cap; optionally as they were at a revision, and with each entry's kind and
/// size.
#[derive(Clone, Copy, Debug, Default)]
pub struct ListTool;

#[async_trait]
impl Tool for ListTool {
    fn spec(&self) -> ToolSpec {
        spec(
            "workspace.list",
            "List the files of the workspace (ignored files excluded), sorted. glob filters them: \
             a pattern without '/' matches file names (\"*.rs\"), one with '/' whole paths \
             (\"src/**/*.rs\"). max_entries caps the list (default 1000). revision lists the \
             files as they were at a revision of this workspace's root (of this run, or of \
             another run of the same state directory). details adds entries, each with its kind \
             (file, executable or link) and size, read without opening any file. With revision \
             or details, at most 100000 files are looked at (total counts within them).",
            json!({
                "type": "object",
                "properties": {
                    "glob": {"type": "string", "minLength": 1},
                    "max_entries": {"type": "integer", "minimum": 1, "maximum": 10000},
                    "revision": {"type": "string", "minLength": 1, "description": "A revision to list instead of the current content."},
                    "details": {"type": "boolean", "description": "Also return each file's kind and size."}
                },
                "additionalProperties": false
            }),
            json!({
                "type": "object",
                "properties": {
                    "files": {"type": "array", "items": {"type": "string"}},
                    "entries": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "path": {"type": "string"},
                                "kind": {"enum": ["file", "executable", "link"]},
                                "size": {"type": "integer", "minimum": 0}
                            },
                            "required": ["path", "kind", "size"],
                            "additionalProperties": false
                        }
                    },
                    "total": {"type": "integer", "minimum": 0},
                    "truncated": {"type": "boolean"}
                },
                "required": ["files", "total", "truncated"],
                "additionalProperties": false
            }),
            vec![EffectClass::FsRead],
            true,
            None,
        )
    }

    async fn invoke(
        &self,
        call: ToolCall,
        _progress: ProgressSink,
        _cancel: CancelToken,
    ) -> Result<ToolOutput, ErrorObject> {
        let workspace = workspace(&call)?;
        let glob = string(&call.args, "glob")?
            .map(|pattern| PathGlob::new(pattern, "glob"))
            .transpose()?;
        let max = integer(&call.args, "max_entries", 1, 10000)?.unwrap_or(1000) as usize;
        let revision = revision_arg(&call.args)?;
        let details = flag(&call.args, "details")?;
        if revision.is_some() || details {
            let listing = workspace
                .list_entries(revision.as_ref(), "", MAX_LIST_ENTRIES)
                .await?;
            let matched: Vec<_> = listing
                .entries
                .into_iter()
                .filter(|entry| glob.as_ref().is_none_or(|glob| glob.matches(&entry.path)))
                .collect();
            let total = matched.len();
            let kept = &matched[..total.min(max)];
            let mut value = json!({
                "files": kept.iter().map(|entry| entry.path.as_str()).collect::<Vec<_>>(),
                "total": total,
                "truncated": total > max || listing.truncated,
            });
            if details {
                value["entries"] = kept
                    .iter()
                    .map(|entry| {
                        json!({
                            "path": entry.path,
                            "kind": entry.kind.as_str(),
                            "size": entry.size,
                        })
                    })
                    .collect();
            }
            return Ok(ToolOutput::new(value));
        }
        let files: Vec<String> = workspace
            .list()
            .await?
            .into_iter()
            .filter(|path| glob.as_ref().is_none_or(|glob| glob.matches(path)))
            .collect();
        let total = files.len();
        let kept: Vec<String> = files.into_iter().take(max).collect();
        Ok(ToolOutput::new(json!({
            "files": kept,
            "total": total,
            "truncated": total > max,
        })))
    }
}

// ----------------------------------------------------------------------------------------
// workspace.search
// ----------------------------------------------------------------------------------------

/// `workspace.search`: a regular expression or literal over the text files of the workspace.
#[derive(Clone, Copy, Debug, Default)]
pub struct SearchTool;

fn line_text(line: &str) -> String {
    let line = line.strip_suffix('\r').unwrap_or(line);
    let (text, truncated) = cut(line, LINE_MAX);
    if truncated {
        format!("{text}...")
    } else {
        text.to_owned()
    }
}

#[async_trait]
impl Tool for SearchTool {
    fn spec(&self) -> ToolSpec {
        spec(
            "workspace.search",
            "Search the text files of the workspace (ignored and binary files excluded) for a \
             regular expression (Rust regex syntax) or, with literal, a plain string. glob limits \
             the files (as in workspace.list), context adds lines around each match, max_matches \
             caps the result (default 200).",
            json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string", "minLength": 1},
                    "literal": {"type": "boolean"},
                    "case_insensitive": {"type": "boolean"},
                    "glob": {"type": "string", "minLength": 1},
                    "context": {"type": "integer", "minimum": 0, "maximum": 20},
                    "max_matches": {"type": "integer", "minimum": 1, "maximum": 5000}
                },
                "required": ["pattern"],
                "additionalProperties": false
            }),
            json!({
                "type": "object",
                "properties": {
                    "matches": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "path": {"type": "string"},
                                "line": {"type": "integer", "minimum": 1},
                                "text": {"type": "string"},
                                "before": {"type": "array", "items": {"type": "string"}},
                                "after": {"type": "array", "items": {"type": "string"}}
                            },
                            "required": ["path", "line", "text"],
                            "additionalProperties": false
                        }
                    },
                    "files_searched": {"type": "integer", "minimum": 0},
                    "files_skipped": {"type": "integer", "minimum": 0},
                    "truncated": {"type": "boolean"}
                },
                "required": ["matches", "files_searched", "files_skipped", "truncated"],
                "additionalProperties": false
            }),
            vec![EffectClass::FsRead],
            true,
            None,
        )
    }

    async fn invoke(
        &self,
        call: ToolCall,
        _progress: ProgressSink,
        cancel: CancelToken,
    ) -> Result<ToolOutput, ErrorObject> {
        let workspace = workspace(&call)?;
        let args = &call.args;
        let pattern = required(args, "pattern")?;
        let source = if flag(args, "literal")? {
            regex::escape(pattern)
        } else {
            pattern.to_owned()
        };
        let regex = regex::RegexBuilder::new(&source)
            .case_insensitive(flag(args, "case_insensitive")?)
            .size_limit(1 << 22)
            .build()
            .map_err(|problem| {
                error::invalid_at(
                    "pattern",
                    format!("is not a valid regular expression: {problem}"),
                )
            })?;
        let glob = string(args, "glob")?
            .map(|pattern| PathGlob::new(pattern, "glob"))
            .transpose()?;
        let context = integer(args, "context", 0, 20)?.unwrap_or(0) as usize;
        let max = integer(args, "max_matches", 1, 5000)?.unwrap_or(200) as usize;
        let mut matches = Vec::new();
        let (mut searched, mut skipped, mut truncated) = (0u64, 0u64, false);
        'files: for path in workspace.list().await? {
            if cancel.is_cancelled() {
                return Err(reins_core::error::errors::cancelled("the search"));
            }
            if !glob.as_ref().is_none_or(|glob| glob.matches(&path)) {
                continue;
            }
            // Never more than the limit in memory: a larger file is skipped unread. A link to
            // something other than a file (a named pipe) is skipped unopened.
            let (bytes, size) = match workspace.read_limited(&path, SEARCH_FILE_MAX as u64).await {
                Ok(Some(read)) => read,
                Ok(None) => continue,
                Err(problem) if error::is_not_regular(&problem) => {
                    skipped += 1;
                    continue;
                }
                Err(problem) => return Err(problem),
            };
            if size > SEARCH_FILE_MAX as u64 || !fsutil::is_text(&bytes) {
                skipped += 1;
                continue;
            }
            searched += 1;
            let text = String::from_utf8_lossy(&bytes);
            let lines: Vec<&str> = text.split('\n').collect();
            let count = if text.ends_with('\n') {
                lines.len() - 1
            } else {
                lines.len()
            };
            for (index, line) in lines.iter().take(count).enumerate() {
                if !regex.is_match(line) {
                    continue;
                }
                if matches.len() == max {
                    truncated = true;
                    break 'files;
                }
                let mut found = json!({
                    "path": path,
                    "line": index + 1,
                    "text": line_text(line),
                });
                if context > 0 {
                    let before: Vec<String> = lines[index.saturating_sub(context)..index]
                        .iter()
                        .map(|line| line_text(line))
                        .collect();
                    let after: Vec<String> = lines[index + 1..(index + 1 + context).min(count)]
                        .iter()
                        .map(|line| line_text(line))
                        .collect();
                    found["before"] = json!(before);
                    found["after"] = json!(after);
                }
                matches.push(found);
            }
        }
        Ok(ToolOutput::new(json!({
            "matches": matches,
            "files_searched": searched,
            "files_skipped": skipped,
            "truncated": truncated,
        })))
    }
}

// ----------------------------------------------------------------------------------------
// workspace.diff
// ----------------------------------------------------------------------------------------

/// `workspace.diff`: the verified diff from a revision of the workspace's root (of this run or
/// of another run of the same state directory; default: the workspace's base revision) to the
/// current content.
#[derive(Clone, Default)]
pub struct DiffTool {
    artifacts: Option<Arc<dyn ArtifactSink>>,
}

impl std::fmt::Debug for DiffTool {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("DiffTool")
    }
}

impl DiffTool {
    /// The tool; with a sink, the whole diff is also stored as an artifact.
    pub fn new(artifacts: Option<Arc<dyn ArtifactSink>>) -> Self {
        Self { artifacts }
    }
}

fn changes_value(files: &[FileChange]) -> Value {
    serde_json::to_value(files).unwrap_or_else(|_| json!([]))
}

fn changes_schema() -> Value {
    json!({
        "type": "array",
        "items": {
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "change": {"enum": ["added", "modified", "deleted", "renamed"]},
                "from": {"type": "string"}
            },
            "required": ["path", "change"]
        }
    })
}

#[async_trait]
impl Tool for DiffTool {
    fn spec(&self) -> ToolSpec {
        spec(
            "workspace.diff",
            "The diff of the workspace from a revision of its root, in this run or another run \
             of the same state directory (default: the revision it was opened at), to its \
             current content, in git format with per-file base and result \
             hashes. The text is inline up to max_inline_bytes (default 32768); the whole diff is \
             an artifact when the host stores artifacts.",
            json!({
                "type": "object",
                "properties": {
                    "from": {"type": "string", "minLength": 1},
                    "max_inline_bytes": {"type": "integer", "minimum": 0, "maximum": 262144}
                },
                "additionalProperties": false
            }),
            json!({
                "type": "object",
                "properties": {
                    "base_revision": {"type": "string"},
                    "revision": {"type": "string"},
                    "files": changes_schema(),
                    "text": {"type": "string"},
                    "bytes": {"type": "integer", "minimum": 0},
                    "truncated": {"type": "boolean"},
                    "diff": artifact_schema()
                },
                "required": ["base_revision", "revision", "files", "text", "bytes", "truncated"],
                "additionalProperties": false
            }),
            vec![EffectClass::FsRead],
            true,
            None,
        )
    }

    async fn invoke(
        &self,
        call: ToolCall,
        _progress: ProgressSink,
        _cancel: CancelToken,
    ) -> Result<ToolOutput, ErrorObject> {
        let workspace = workspace(&call)?;
        let from = match string(&call.args, "from")? {
            Some(from) => RevisionId::new(from)
                .map_err(|problem| error::invalid_at("from", problem.to_string()))?,
            None => workspace.base_revision(),
        };
        let max = integer(&call.args, "max_inline_bytes", 0, 262_144)?.unwrap_or(32_768) as usize;
        let diff = workspace.diff(&from).await?;
        let (text, truncated) = cut(&diff.text, max);
        let mut value = json!({
            "base_revision": diff.base_revision,
            "revision": diff.revision,
            "files": changes_value(&diff.files),
            "text": text,
            "bytes": diff.text.len(),
            "truncated": truncated,
        });
        if !diff.text.is_empty() {
            if let Some(reference) = artifacts::store(
                self.artifacts.as_ref(),
                &call.run,
                ArtifactKind::Diff,
                "text/x-diff",
                diff.text.clone().into_bytes(),
            )
            .await
            {
                value["diff"] = artifact_value(&reference);
            }
        }
        Ok(ToolOutput::new(value))
    }
}

fn artifact_value(reference: &ArtifactRef) -> Value {
    serde_json::to_value(reference).unwrap_or(Value::Null)
}

// ----------------------------------------------------------------------------------------
// workspace.write
// ----------------------------------------------------------------------------------------

/// `workspace.write`: replace (or create, or delete) one whole file, given the digest it must
/// have now.
#[derive(Clone, Copy, Debug, Default)]
pub struct WriteTool;

fn decode_content(args: &Map<String, Value>) -> Result<Option<Vec<u8>>, ErrorObject> {
    let encoding = string(args, "encoding")?.unwrap_or("utf-8");
    let Some(content) = args.get("content") else {
        return Err(error::invalid_at(
            "content",
            "is required (null deletes the file)",
        ));
    };
    let Some(content) = content.as_str() else {
        if content.is_null() {
            return Ok(None);
        }
        return Err(error::invalid_at("content", "must be a string or null"));
    };
    match encoding {
        "utf-8" => Ok(Some(content.as_bytes().to_vec())),
        "base64" => fsutil::base64_decode(content).map(Some).map_err(|problem| {
            error::invalid_at("content", format!("is not valid base64: {problem}"))
        }),
        _ => Err(error::invalid_at("encoding", "must be utf-8 or base64")),
    }
}

fn base_hash_arg(args: &Map<String, Value>) -> Result<Option<Digest>, ErrorObject> {
    match args.get("base_hash") {
        Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Digest::new(text.as_str())
            .map(Some)
            .map_err(|problem| error::invalid_at("base_hash", problem.to_string())),
        _ => Err(error::invalid_at(
            "base_hash",
            "is required: the digest the file has now, or null when it must not exist",
        )),
    }
}

fn is_directory_kind(workspace: &dyn Workspace) -> bool {
    matches!(
        workspace.kind(),
        WorkspaceKind::Local | WorkspaceKind::Disposable
    )
}

impl WriteTool {
    fn output(
        path: &str,
        base: Option<&Digest>,
        content: Option<&[u8]>,
        revision: &RevisionId,
        reconciled: bool,
    ) -> ToolOutput {
        let result = content.map(digest);
        let change = match (base, &result) {
            (None, _) => "added",
            (_, None) => "deleted",
            _ => "modified",
        };
        let mut value = json!({
            "path": path,
            "change": change,
            "base": digest_value(base),
            "result": digest_value(result.as_ref()),
            "revision": revision,
        });
        if reconciled {
            value["reconciled"] = json!(true);
        }
        ToolOutput::new(value)
    }
}

#[async_trait]
impl Tool for WriteTool {
    fn spec(&self) -> ToolSpec {
        spec(
            "workspace.write",
            "Write a whole file. base_hash is the digest the file has now (from workspace.read) \
             or null when it must not exist yet; the write fails with stale_revision otherwise. \
             content null deletes the file; encoding base64 writes bytes.",
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "minLength": 1},
                    "content": {"type": ["string", "null"]},
                    "encoding": {"enum": ["utf-8", "base64"]},
                    "base_hash": digest_or_null()
                },
                "required": ["path", "content", "base_hash"],
                "additionalProperties": false
            }),
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "change": {"enum": ["added", "modified", "deleted"]},
                    "base": digest_or_null(),
                    "result": digest_or_null(),
                    "revision": {"type": "string"},
                    "reconciled": {"type": "boolean"}
                },
                "required": ["path", "change", "base", "result", "revision"],
                "additionalProperties": false
            }),
            vec![EffectClass::FsWrite],
            false,
            None,
        )
    }

    fn check(&self, args: &Map<String, Value>) -> Result<(), ErrorObject> {
        path_arg(args).map(drop)
    }

    fn paths(&self, args: &Map<String, Value>) -> Option<Vec<String>> {
        path_arg(args).ok().map(|path| vec![path])
    }

    async fn invoke(
        &self,
        call: ToolCall,
        _progress: ProgressSink,
        _cancel: CancelToken,
    ) -> Result<ToolOutput, ErrorObject> {
        let workspace = workspace(&call)?;
        let path = path_arg(&call.args)?;
        let content = decode_content(&call.args)?;
        let base = base_hash_arg(&call.args)?;
        let current = workspace
            .read(&path)
            .await
            .map_err(error::at_path_argument)?;
        if current.as_deref().map(digest) != base {
            let revision = workspace.revision().await.ok();
            return Err(error::stale(vec![path], revision.as_ref()));
        }
        if current == content {
            let revision = workspace.revision().await?;
            return Ok(Self::output(
                &path,
                base.as_ref(),
                content.as_deref(),
                &revision,
                false,
            ));
        }
        let expected: BaseHashes = [(path.clone(), base.clone())].into_iter().collect();
        let revision = if is_directory_kind(workspace.as_ref()) {
            // As a verified diff: the base check and the write happen under the workspace's
            // lock, and an executable file stays executable.
            let node = |content: &Option<Vec<u8>>| {
                content.as_ref().map(|content| Node {
                    kind: Kind::File,
                    content: content.clone(),
                })
            };
            let old: BTreeMap<String, Node> = node(&current)
                .map(|node| (path.clone(), node))
                .into_iter()
                .collect();
            let new: BTreeMap<String, Node> = node(&content)
                .map(|node| (path.clone(), node))
                .into_iter()
                .collect();
            let (text, _) = vdiff::produce(&old, &new, None, None)
                .map_err(reins_core::error::errors::internal)?;
            workspace.apply_diff(&text, &expected).await?
        } else {
            workspace.write(&path, content.clone()).await?
        };
        Ok(Self::output(
            &path,
            base.as_ref(),
            content.as_deref(),
            &revision,
            false,
        ))
    }

    async fn reconcile(&self, call: ToolCall) -> Reconciliation {
        let (Some(workspace), Ok(path), Ok(content), Ok(base)) = (
            call.workspace.clone(),
            path_arg(&call.args),
            decode_content(&call.args),
            base_hash_arg(&call.args),
        ) else {
            return Reconciliation::Unknown;
        };
        let Ok(current) = workspace.hash(&path).await else {
            return Reconciliation::Unknown;
        };
        let wanted = content.as_deref().map(digest);
        if current == wanted {
            return match workspace.revision().await {
                Ok(revision) => Reconciliation::Applied(Self::output(
                    &path,
                    base.as_ref(),
                    content.as_deref(),
                    &revision,
                    true,
                )),
                Err(_) => Reconciliation::Unknown,
            };
        }
        if current == base {
            return Reconciliation::NotApplied;
        }
        Reconciliation::Unknown
    }
}

// ----------------------------------------------------------------------------------------
// workspace.apply_patch
// ----------------------------------------------------------------------------------------

/// `workspace.apply_patch`: apply a unified diff (plain, git format, or a verified diff), given
/// inline (`patch`) or as the diff of a child run this run joined (`diff_ref`, revision 1.4).
///
/// The engine binds the call to the digest of every file the patch touches when it authorizes
/// it (`ToolCall::base_hashes`, the same digests an approval names); the patch applies only on
/// exactly that content, otherwise the call fails with `stale_revision` and nothing changes.
/// Not idempotent: after an interruption, [`reconcile`](Tool::reconcile) compares the files
/// with the recorded base digests (nothing happened) and with the content the patch produces
/// from them (it happened) and answers `unknown` otherwise.
///
/// **`diff_ref`** (`{"run": <child>, "ref": <DiffRef.ref>}`): the diff is read through the
/// artifact sink ([`ArtifactSink::joined_diff`]; [`StoreArtifacts`](crate::StoreArtifacts)
/// reads it from the engine's store) and applied only when no file it touches (both sides of a
/// rename) changed in this workspace since the diff's base revision, the revision the child was
/// opened from. Otherwise the call fails with `stale_revision`: `data.paths` (the overlap,
/// sorted), `data.expected` (the base revision) and `data.actual` (the current revision), and
/// nothing changes. A file both sides changed is a conflict even when the changes are equal; a
/// workspace that cannot diff against the base revision (another root) refuses with every
/// touched path. The controller resolves a conflict, for example by spawning a child that
/// merges both versions from the current revision. The patch is bound to the touched files'
/// digests at the base revision, both when it is applied and when an interrupted call is
/// reconciled.
#[derive(Clone, Default)]
pub struct ApplyPatch {
    artifacts: Option<Arc<dyn ArtifactSink>>,
}

impl std::fmt::Debug for ApplyPatch {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ApplyPatch")
    }
}

fn parse_patch(args: &Map<String, Value>) -> Result<vdiff::Parsed, ErrorObject> {
    let text = required(args, "patch")?;
    let parsed = vdiff::parse(text).map_err(|problem| {
        error::invalid_at("patch", format!("is not a usable diff: {problem}"))
    })?;
    if parsed.sections.is_empty() {
        return Err(error::invalid_at("patch", "changes nothing"));
    }
    for path in parsed.paths() {
        crate::path::normalize(&path).map_err(|reason| error::bad_path(&path, reason))?;
    }
    Ok(parsed)
}

/// The `diff_ref` argument: the child run and the reference of its diff; `None` without one.
fn diff_ref_arg(args: &Map<String, Value>) -> Result<Option<(RunId, ArtifactId)>, ErrorObject> {
    let Some(value) = args.get("diff_ref") else {
        return Ok(None);
    };
    if args.contains_key("patch") {
        return Err(error::invalid("give either patch or diff_ref, not both"));
    }
    let member = |name: &str| {
        value
            .get(name)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .ok_or_else(|| {
                errors::validation_failed_at(
                    "input",
                    &format!("/diff_ref/{name}"),
                    format!("diff_ref.{name} must be a non-empty string"),
                )
            })
    };
    let run = RunId::new(member("run")?).map_err(|problem| {
        errors::validation_failed_at("input", "/diff_ref/run", problem.to_string())
    })?;
    let reference = ArtifactId::new(member("ref")?).map_err(|problem| {
        errors::validation_failed_at("input", "/diff_ref/ref", problem.to_string())
    })?;
    if value.as_object().is_some_and(|object| object.len() != 2) {
        return Err(errors::validation_failed_at(
            "input",
            "/diff_ref",
            "diff_ref has exactly the members run and ref",
        ));
    }
    Ok(Some((run, reference)))
}

/// A joined child's diff, parsed: `not_a_diff` when it is not a usable diff.
fn parse_joined(joined: &JoinedDiff, child: &RunId) -> Result<vdiff::Parsed, ErrorObject> {
    parse_child_diff(&joined.text, &joined.diff.reference, child)
}

/// The text of the diff `reference` of the child run `child`, parsed: `not_a_diff` when it is
/// not a usable diff.
fn parse_child_diff(
    text: &str,
    reference: &ArtifactId,
    child: &RunId,
) -> Result<vdiff::Parsed, ErrorObject> {
    let not_a_diff = |why: String| {
        errors::action_refused(
            "/diff_ref/ref",
            crate::artifacts::NOT_A_DIFF,
            format!("the diff {reference} of the child run {child} {why}"),
        )
    };
    let parsed = vdiff::parse(text)
        .map_err(|problem| not_a_diff(format!("is not a usable diff: {problem}")))?;
    for path in parsed.paths() {
        crate::path::normalize(&path).map_err(|reason| error::bad_path(&path, reason))?;
    }
    Ok(parsed)
}

/// The digest each of `paths` had at `revision` of `workspace`: what a joined child's diff is
/// bound to. A directory workspace reads it from the revision's manifest; another workspace
/// reads the file at that revision ([`Workspace::read_at`]).
async fn digests_at(
    workspace: &dyn Workspace,
    revision: &RevisionId,
    paths: &[String],
) -> Result<BaseHashes, ErrorObject> {
    let dir = workspace
        .as_any()
        .and_then(|any| any.downcast_ref::<DirWorkspace>());
    let mut hashes = BaseHashes::new();
    for path in paths {
        let hash = match dir {
            Some(dir) => dir.hash_at(revision, path).await?,
            None => match workspace
                .read_at(revision, path, READ_WHOLE_MAX as usize)
                .await?
            {
                Some((content, size)) if size > content.len() as u64 => {
                    return Err(error::tool_failed(format!(
                        "the file {path} is larger than {READ_WHOLE_MAX} bytes at {revision}"
                    )))
                }
                Some((content, _)) => Some(digest(&content)),
                None => None,
            },
        };
        hashes.insert(path.clone(), hash);
    }
    Ok(hashes)
}

/// The paths a diff touches that changed in `workspace` since `base` (sorted, without
/// repeats); every touched path when the workspace cannot diff against `base` (a revision of
/// another root).
async fn overlap(
    workspace: &dyn Workspace,
    base: &RevisionId,
    touched: &[String],
) -> Result<Vec<String>, ErrorObject> {
    let changed: std::collections::BTreeSet<String> = match workspace.diff(base).await {
        Ok(diff) => diff
            .files
            .into_iter()
            .flat_map(|file| [Some(file.path), file.from])
            .flatten()
            .collect(),
        Err(error) if error.code == ErrorCode::NotFound => touched.iter().cloned().collect(),
        Err(error) => return Err(error),
    };
    let mut paths: Vec<String> = touched
        .iter()
        .filter(|path| changed.contains(*path))
        .cloned()
        .collect();
    paths.sort();
    paths.dedup();
    Ok(paths)
}

/// `stale_revision` for the diff of `child` that overlaps changes made since its base revision.
fn conflict(
    child: &RunId,
    paths: Vec<String>,
    expected: &RevisionId,
    actual: &RevisionId,
) -> ErrorObject {
    ErrorObject::new(
        ErrorCode::StaleRevision,
        format!(
            "the diff of child {child} overlaps changes made since its base revision: {}",
            paths.join(", ")
        ),
    )
    .with_data(
        "paths",
        paths.into_iter().map(Value::from).collect::<Vec<_>>(),
    )
    .with_data("expected", expected.as_str())
    .with_data("actual", actual.as_str())
}

impl ApplyPatch {
    /// The tool; with a sink, the verified diff of each applied patch is stored as an
    /// artifact, and a `diff_ref` is read through the sink ([`ArtifactSink::joined_diff`]).
    pub fn new(artifacts: Option<Arc<dyn ArtifactSink>>) -> Self {
        Self { artifacts }
    }

    /// The diff of the joined child `child` under `reference`, within the size bound.
    async fn joined(
        &self,
        call: &ToolCall,
        child: &RunId,
        reference: &ArtifactId,
    ) -> Result<JoinedDiff, ErrorObject> {
        let sink = self.artifacts.as_ref().ok_or_else(|| {
            error::tool_failed(
                "workspace.apply_patch reads a diff_ref through its artifact sink, and it has none",
            )
        })?;
        let joined = sink.joined_diff(&call.run, child, reference).await?;
        if joined.text.len() > MAX_JOINED_DIFF_BYTES {
            return Err(crate::artifacts::joined_diff_too_large(
                child,
                joined.text.len() as u64,
            ));
        }
        Ok(joined)
    }

    /// Apply the diff of a joined child (`diff_ref`) that the engine resolved
    /// ([`ToolCall::patch`]) and checked for overlaps before it asked the policy, bound to the
    /// digests the call was authorized with.
    async fn apply_resolved(
        &self,
        call: &ToolCall,
        workspace: Arc<dyn Workspace>,
        (child, reference): (&RunId, &ArtifactId),
        text: &str,
    ) -> Result<ToolOutput, ErrorObject> {
        let parsed = parse_child_diff(text, reference, child)?;
        let current = workspace.revision().await?;
        if parsed.sections.is_empty() {
            // The child changed nothing: there is nothing to apply.
            return self
                .output(
                    call,
                    workspace.as_ref(),
                    &parsed,
                    &BaseHashes::new(),
                    (&current, &current),
                    false,
                )
                .await;
        }
        let base = match &call.base_hashes {
            Some(base) => base.clone(),
            None => {
                let mut base = BaseHashes::new();
                for path in parsed.paths() {
                    let digest = workspace.hash(&path).await?;
                    base.insert(path, digest);
                }
                base
            }
        };
        let revision = workspace.apply_diff(text, &base).await?;
        self.output(
            call,
            workspace.as_ref(),
            &parsed,
            &base,
            (&current, &revision),
            false,
        )
        .await
    }

    /// Apply the diff of a joined child (`diff_ref`) read through the sink, after the overlap
    /// check: for a call the engine did not resolve ([`ToolCall::patch`] is `None`).
    async fn apply_joined(
        &self,
        call: &ToolCall,
        workspace: Arc<dyn Workspace>,
        child: &RunId,
        reference: &ArtifactId,
    ) -> Result<ToolOutput, ErrorObject> {
        let joined = self.joined(call, child, reference).await?;
        let parsed = parse_joined(&joined, child)?;
        let current = workspace.revision().await?;
        if parsed.sections.is_empty() {
            // The child changed nothing: there is nothing to apply.
            return self
                .output(
                    call,
                    workspace.as_ref(),
                    &parsed,
                    &BaseHashes::new(),
                    (&current, &current),
                    false,
                )
                .await;
        }
        let touched = parsed.paths();
        let base_revision = &joined.diff.base_revision;
        if current != *base_revision {
            let paths = overlap(workspace.as_ref(), base_revision, &touched).await?;
            if !paths.is_empty() {
                return Err(conflict(child, paths, base_revision, &current));
            }
        }
        let base = match &call.base_hashes {
            Some(base) => base.clone(),
            None => digests_at(workspace.as_ref(), base_revision, &touched).await?,
        };
        let revision = workspace.apply_diff(&joined.text, &base).await?;
        self.output(
            call,
            workspace.as_ref(),
            &parsed,
            &base,
            (&current, &revision),
            false,
        )
        .await
    }

    /// [`reconcile`](Tool::reconcile) of an interrupted `diff_ref` call: the diff is read again
    /// (it is immutable) and compared with the files against its digests at the base revision.
    async fn reconcile_joined(
        &self,
        call: &ToolCall,
        child: &RunId,
        reference: &ArtifactId,
    ) -> Option<Reconciliation> {
        let workspace = call.workspace.clone()?;
        let joined = self.joined(call, child, reference).await.ok()?;
        let parsed = parse_joined(&joined, child).ok()?;
        if parsed.sections.is_empty() {
            // Executing it again changes nothing either.
            return Some(Reconciliation::NotApplied);
        }
        let base = match &call.base_hashes {
            Some(base) => base.clone(),
            None => digests_at(
                workspace.as_ref(),
                &joined.diff.base_revision,
                &parsed.paths(),
            )
            .await
            .ok()?,
        };
        Some(self.reconciled(call, workspace, &parsed, &base).await)
    }

    /// What an interrupted call did, given the patch and the digests it was bound to.
    async fn reconciled(
        &self,
        call: &ToolCall,
        workspace: Arc<dyn Workspace>,
        parsed: &vdiff::Parsed,
        base: &BaseHashes,
    ) -> Reconciliation {
        match Self::applied(workspace.as_ref(), parsed, base).await {
            Some(false) => Reconciliation::NotApplied,
            Some(true) => {
                let Ok(revision) = workspace.revision().await else {
                    return Reconciliation::Unknown;
                };
                let base_revision = call.handle.as_ref().map_or_else(
                    || workspace.base_revision(),
                    |handle| handle.revision.clone(),
                );
                match self
                    .output(
                        call,
                        workspace.as_ref(),
                        parsed,
                        base,
                        (&base_revision, &revision),
                        true,
                    )
                    .await
                {
                    Ok(output) => Reconciliation::Applied(output),
                    Err(_) => Reconciliation::Unknown,
                }
            }
            None => Reconciliation::Unknown,
        }
    }

    async fn output(
        &self,
        call: &ToolCall,
        workspace: &dyn Workspace,
        parsed: &vdiff::Parsed,
        base: &BaseHashes,
        (base_revision, revision): (&RevisionId, &RevisionId),
        reconciled: bool,
    ) -> Result<ToolOutput, ErrorObject> {
        let mut files = Vec::new();
        for change in parsed.changes() {
            let before = base
                .get(change.from.as_deref().unwrap_or(&change.path))
                .cloned()
                .flatten();
            let after = if change.change == ChangeKind::Deleted {
                None
            } else {
                workspace.hash(&change.path).await?
            };
            let mut file = json!({
                "path": change.path,
                "change": change.change.as_str(),
                "base": digest_value(before.as_ref()),
                "result": digest_value(after.as_ref()),
            });
            if let Some(from) = &change.from {
                file["from"] = json!(from);
            }
            files.push(file);
        }
        let mut value = json!({
            "revision": revision,
            "base_revision": base_revision,
            "files": files,
        });
        if reconciled {
            value["reconciled"] = json!(true);
        }
        if base_revision != revision {
            if let Ok(diff) = workspace.diff(base_revision).await {
                if diff.revision == *revision {
                    if let Some(reference) = artifacts::store(
                        self.artifacts.as_ref(),
                        &call.run,
                        ArtifactKind::Diff,
                        "text/x-diff",
                        diff.text.into_bytes(),
                    )
                    .await
                    {
                        value["diff"] = artifact_value(&reference);
                    }
                }
            }
        }
        Ok(ToolOutput::new(value))
    }

    /// Whether the patch's effect is exactly what the files show: the content before (rebuilt
    /// by reversing the patch on the current content) has the recorded base digests, and the
    /// patch turns it into the current content.
    async fn applied(
        workspace: &dyn Workspace,
        parsed: &vdiff::Parsed,
        base: &BaseHashes,
    ) -> Option<bool> {
        // A directory workspace gives each entry as it is (a link as its target); through the
        // trait alone every entry reads as a plain file.
        let dir = workspace
            .as_any()
            .and_then(|any| any.downcast_ref::<crate::workspace::DirWorkspace>());
        let mut current = Tree::new();
        for path in parsed.paths() {
            let node = match dir {
                Some(dir) => dir.entry(&path).await.ok()?,
                None => workspace.read(&path).await.ok()?.map(|content| Node {
                    kind: Kind::File,
                    content,
                }),
            };
            current.insert(path, node);
        }
        let unchanged = current.iter().all(|(path, node)| {
            base.get(path).is_some_and(|digest| {
                node.as_ref()
                    .map(|node| reins_core::hash::digest(&node.content))
                    == *digest
            })
        });
        if unchanged {
            return Some(false);
        }
        let reversed = parsed.reversed().ok()?;
        let mut before = current.clone();
        vdiff::apply(&reversed, &mut before).ok()?;
        let matches_base = before.iter().all(|(path, node)| {
            base.get(path).is_some_and(|digest| {
                node.as_ref()
                    .map(|node| reins_core::hash::digest(&node.content))
                    == *digest
            })
        });
        if !matches_base {
            return None;
        }
        let mut after = before;
        vdiff::apply(parsed, &mut after).ok()?;
        let same = after.iter().all(|(path, node)| {
            current
                .get(path)
                .cloned()
                .flatten()
                .map(|node| node.content)
                == node.as_ref().map(|node| node.content.clone())
        });
        same.then_some(true)
    }
}

#[async_trait]
impl Tool for ApplyPatch {
    fn spec(&self) -> ToolSpec {
        spec(
            "workspace.apply_patch",
            "Apply a unified diff to the workspace (paths relative to its root; a/ and b/ \
             prefixes, git headers, renames, mode changes and verified diffs are understood): \
             either `patch`, the diff itself, or `diff_ref`, the diff of a child run this run \
             joined (`run` and the `ref` of a DiffRef of its result), which applies only when \
             none of its files changed here since the child's base revision (otherwise \
             stale_revision names them). Every hunk must apply exactly, otherwise nothing \
             changes. Returns the new revision, the changed files with their digests and, when \
             the host stores artifacts, the verified diff.",
            json!({
                "type": "object",
                "properties": {
                    "patch": {"type": "string", "minLength": 1},
                    "diff_ref": {
                        "type": "object",
                        "properties": {
                            "run": {"type": "string", "minLength": 1},
                            "ref": {"type": "string", "minLength": 1}
                        },
                        "required": ["run", "ref"],
                        "additionalProperties": false
                    }
                },
                "minProperties": 1,
                "maxProperties": 1,
                "additionalProperties": false
            }),
            json!({
                "type": "object",
                "properties": {
                    "revision": {"type": "string"},
                    "base_revision": {"type": "string"},
                    "files": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "path": {"type": "string"},
                                "change": {"enum": ["added", "modified", "deleted", "renamed"]},
                                "from": {"type": "string"},
                                "base": digest_or_null(),
                                "result": digest_or_null()
                            },
                            "required": ["path", "change", "base", "result"],
                            "additionalProperties": false
                        }
                    },
                    "diff": artifact_schema(),
                    "reconciled": {"type": "boolean"}
                },
                "required": ["revision", "base_revision", "files"],
                "additionalProperties": false
            }),
            vec![EffectClass::FsWrite],
            false,
            None,
        )
    }

    fn check(&self, args: &Map<String, Value>) -> Result<(), ErrorObject> {
        match diff_ref_arg(args)? {
            Some(_) => Ok(()),
            None => parse_patch(args).map(drop),
        }
    }

    fn paths(&self, args: &Map<String, Value>) -> Option<Vec<String>> {
        parse_patch(args).ok().map(|parsed| parsed.paths())
    }

    fn patch(&self, args: &Map<String, Value>) -> Option<String> {
        string(args, "patch").ok().flatten().map(str::to_owned)
    }

    /// A `diff_ref` call names the diff of a joined child: the engine resolves it before the
    /// policy is asked and gives the text in [`ToolCall::patch`].
    fn patch_ref(&self, args: &Map<String, Value>) -> Option<PatchRef> {
        diff_ref_arg(args)
            .ok()
            .flatten()
            .map(|(run, reference)| PatchRef::new(run, reference))
    }

    /// The paths of a diff as this tool reads it (verified diffs, renames and binary sections
    /// included).
    fn patch_paths(&self, text: &str) -> Option<Vec<String>> {
        vdiff::parse(text).ok().map(|parsed| parsed.paths())
    }

    async fn invoke(
        &self,
        call: ToolCall,
        _progress: ProgressSink,
        _cancel: CancelToken,
    ) -> Result<ToolOutput, ErrorObject> {
        let workspace = workspace(&call)?;
        if let Some((child, reference)) = diff_ref_arg(&call.args)? {
            return match &call.patch {
                Some(text) => {
                    self.apply_resolved(&call, workspace, (&child, &reference), text)
                        .await
                }
                None => {
                    self.apply_joined(&call, workspace, &child, &reference)
                        .await
                }
            };
        }
        let parsed = parse_patch(&call.args)?;
        let text = required(&call.args, "patch")?;
        let base = match &call.base_hashes {
            Some(base) => base.clone(),
            None => {
                let mut base = BaseHashes::new();
                for path in parsed.paths() {
                    let digest = workspace.hash(&path).await?;
                    base.insert(path, digest);
                }
                base
            }
        };
        let base_revision = workspace.revision().await?;
        let revision = workspace.apply_diff(text, &base).await?;
        self.output(
            &call,
            workspace.as_ref(),
            &parsed,
            &base,
            (&base_revision, &revision),
            false,
        )
        .await
    }

    async fn reconcile(&self, call: ToolCall) -> Reconciliation {
        match diff_ref_arg(&call.args) {
            Ok(Some((child, reference))) => {
                let (Some(text), Some(workspace)) = (&call.patch, call.workspace.clone()) else {
                    return self
                        .reconcile_joined(&call, &child, &reference)
                        .await
                        .unwrap_or(Reconciliation::Unknown);
                };
                // The diff the engine resolved, against the digests the call was bound to.
                let Ok(parsed) = parse_child_diff(text, &reference, &child) else {
                    return Reconciliation::Unknown;
                };
                if parsed.sections.is_empty() {
                    return Reconciliation::NotApplied;
                }
                let Some(base) = call.base_hashes.clone() else {
                    return Reconciliation::Unknown;
                };
                return self.reconciled(&call, workspace, &parsed, &base).await;
            }
            Ok(None) => {}
            Err(_) => return Reconciliation::Unknown,
        }
        let (Some(workspace), Ok(parsed), Some(base)) = (
            call.workspace.clone(),
            parse_patch(&call.args),
            call.base_hashes.clone(),
        ) else {
            return Reconciliation::Unknown;
        };
        self.reconciled(&call, workspace, &parsed, &base).await
    }
}

// ----------------------------------------------------------------------------------------
// workspace.fork
// ----------------------------------------------------------------------------------------

/// `workspace.fork`: a disposable copy of the workspace's current content, as a new workspace
/// of the run (a trial a controller can address with the `workspaces` capability).
#[derive(Clone, Copy, Debug, Default)]
pub struct ForkTool;

#[async_trait]
impl Tool for ForkTool {
    fn spec(&self) -> ToolSpec {
        spec(
            "workspace.fork",
            "Create a disposable copy of the workspace at its current revision, as a new \
             workspace of this run. Returns its identifier.",
            json!({"type": "object", "properties": {}, "additionalProperties": false}),
            json!({
                "type": "object",
                "properties": {
                    "workspace": {"type": "string"},
                    "parent": {"type": "string"},
                    "revision": {"type": "string"}
                },
                "required": ["workspace", "parent", "revision"],
                "additionalProperties": false
            }),
            vec![EffectClass::FsRead],
            true,
            None,
        )
    }

    async fn invoke(
        &self,
        call: ToolCall,
        _progress: ProgressSink,
        _cancel: CancelToken,
    ) -> Result<ToolOutput, ErrorObject> {
        let workspace = workspace(&call)?;
        let forks = call.forks.clone().ok_or_else(|| {
            error::tool_failed(
                "forking needs the engine's workspace registry, which this call does not have",
            )
        })?;
        let parent = workspace.id().clone();
        let fork = forks.fork(&parent).await?;
        let revision = fork.revision().await?;
        Ok(ToolOutput::new(json!({
            "workspace": fork.id(),
            "parent": parent,
            "revision": revision,
        })))
    }
}

// ----------------------------------------------------------------------------------------
// workspace.discard
// ----------------------------------------------------------------------------------------

/// `workspace.discard`: discard the workspace the call addresses (a fork or another workspace
/// of the run that is not its default), through the engine's registry. A discarded workspace
/// stays discarded: a repeat returns the same output, and every later use of it fails with
/// `not_found` and `data.workspace`.
#[derive(Clone, Copy, Debug, Default)]
pub struct DiscardTool;

#[async_trait]
impl Tool for DiscardTool {
    fn spec(&self) -> ToolSpec {
        spec(
            "workspace.discard",
            "Discard this workspace (a fork or another workspace of the run, not its default \
             workspace): its files are deleted and it can no longer be used. A repeat succeeds.",
            json!({"type": "object", "properties": {}, "additionalProperties": false}),
            json!({
                "type": "object",
                "properties": {
                    "discarded": {"type": "string"}
                },
                "required": ["discarded"],
                "additionalProperties": false
            }),
            vec![EffectClass::FsWrite],
            true,
            None,
        )
    }

    async fn invoke(
        &self,
        call: ToolCall,
        _progress: ProgressSink,
        _cancel: CancelToken,
    ) -> Result<ToolOutput, ErrorObject> {
        let workspace = workspace(&call)?;
        let discards = call.discards.as_ref().ok_or_else(|| {
            error::tool_failed(
                "discarding needs the engine's workspace registry, which this call does not have",
            )
        })?;
        let id = workspace.id().clone();
        discards.discard(&id).await?;
        Ok(ToolOutput::new(json!({ "discarded": id })))
    }
}
