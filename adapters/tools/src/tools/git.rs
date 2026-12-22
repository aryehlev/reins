//! Read-only git tools: `git.status`, `git.diff`, `git.log`, `git.show`.
//!
//! They run `git` through the [`Executor`] in the workspace directory, with the user's and the
//! system's git configuration ignored (`GIT_CONFIG_GLOBAL=/dev/null`, `GIT_CONFIG_NOSYSTEM=1`),
//! no optional locks (nothing in the repository is written), no pager, no external diff or
//! text conversion drivers, no fsmonitor, no hooks, no signature verification, and every
//! filter driver the repository's configuration names (`filter.<driver>.clean`, `smudge`,
//! `process`) replaced by none, so the programs git is known to start from configuration on
//! these commands do not run.
//!
//! That is a list of known programs, not a boundary: git reads the repository's own
//! configuration and attributes (`.git/config`, `.gitattributes`), which anything that ran in
//! the workspace (a check, `exec.run`) could have written, and a future git may start programs
//! from new settings. The tools therefore declare the `exec` effect and run at the `process`
//! level, like the commands they may follow; a policy should treat them as commands, not as
//! reads. When `git` is not installed they fail with `isolation_unavailable` (`data.program` =
//! `git`); in a workspace without git data (a disposable copy with `git: "none"`, a directory
//! that is no repository) they fail with `tool_failed`.
//!
//! A `local` workspace may be a subdirectory of its repository. A copy lies in the state
//! directory, so only git data in the copy itself counts, never a repository above it.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use reins_core::call::{CancelToken, ProgressSink};
use reins_core::tool::{Tool, ToolCall, ToolOutput};
use reins_core::workspace::Workspace;
use reins_protocol::common::{EffectClass, IsolationLevel, ToolSpec, WorkspaceKind};
use reins_protocol::ErrorObject;
use serde_json::{json, Map, Value};

use super::{cut, directory, flag, integer, spec, string, strings};
use crate::error;
use crate::exec::{Command, ExecError, Executor, Output};
use crate::workspace::DirWorkspace;

const OUTPUT_DEFAULT: u64 = 64 * 1024;
const OUTPUT_MAX: u64 = 1024 * 1024;

/// Where git runs.
struct Place {
    root: PathBuf,
    /// Whether `root` is a copy.
    copy: bool,
}

/// The place of a call's workspace.
fn place(call: &ToolCall) -> Result<Place, ErrorObject> {
    let copy = call
        .workspace
        .as_ref()
        .and_then(|workspace| workspace.as_any())
        .and_then(|any| any.downcast_ref::<DirWorkspace>())
        .is_some_and(|workspace| workspace.kind() != WorkspaceKind::Local);
    Ok(Place {
        root: directory(call)?,
        copy,
    })
}

fn git_command(place: &Place, args: Vec<String>) -> Command {
    let root = &place.root;
    let mut argv = vec![
        "git".to_owned(),
        "--no-pager".to_owned(),
        "-c".to_owned(),
        "core.fsmonitor=false".to_owned(),
        "-c".to_owned(),
        "core.hooksPath=/dev/null".to_owned(),
        "-c".to_owned(),
        "log.showSignature=false".to_owned(),
        "-c".to_owned(),
        format!("safe.directory={}", crate::path::for_git(root)),
        "-c".to_owned(),
        "core.quotePath=false".to_owned(),
    ];
    argv.extend(args);
    let command = Command::new(argv, root)
        .timeout(Duration::from_secs(120))
        .isolation(IsolationLevel::Process)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_PAGER", "cat")
        .env("LC_ALL", "C");
    if place.copy {
        // No search in the directories above. GIT_CEILING_DIRECTORIES does the same, but not for
        // a path with a `:`, which it takes for two.
        command.env("GIT_DIR", ".git")
    } else {
        command
    }
}

/// `-c` settings that turn every filter driver the repository's configuration names into no
/// filter (reading configuration starts no program).
async fn neutralized_filters(
    executor: &Executor,
    place: &Place,
    cancel: &CancelToken,
) -> Vec<String> {
    let listing = git_command(
        place,
        vec![
            "config".to_owned(),
            "--name-only".to_owned(),
            "--get-regexp".to_owned(),
            r"^filter\.".to_owned(),
        ],
    );
    let Ok(output) = executor.run(listing, cancel).await else {
        return Vec::new();
    };
    let mut drivers: Vec<String> = Vec::new();
    for line in output.stdout.text().lines() {
        let Some(rest) = line.strip_prefix("filter.") else {
            continue;
        };
        let Some((driver, _key)) = rest.rsplit_once('.') else {
            continue;
        };
        if !driver.is_empty() && !drivers.iter().any(|known| known == driver) {
            drivers.push(driver.to_owned());
        }
    }
    let mut settings = Vec::new();
    for driver in drivers {
        for (key, value) in [
            ("clean", ""),
            ("smudge", ""),
            ("process", ""),
            ("required", "false"),
        ] {
            settings.push("-c".to_owned());
            settings.push(format!("filter.{driver}.{key}={value}"));
        }
    }
    settings
}

async fn git(
    executor: &Executor,
    place: &Place,
    args: Vec<String>,
    cancel: &CancelToken,
) -> Result<Output, ErrorObject> {
    let mut full = neutralized_filters(executor, place, cancel).await;
    full.extend(args);
    let command = git_command(place, full);
    let output = executor
        .run(command, cancel)
        .await
        .map_err(|problem| match problem {
            ExecError::NotFound(program) => error::unavailable(
                "git is not installed on this machine; the git tools are unavailable",
            )
            .with_data("program", program),
            other => other.into_error(),
        })?;
    if output.timed_out {
        return Err(error::tool_failed("git did not finish within 120 s"));
    }
    if !output.success() {
        let stderr = output.stderr.tail_text(2000);
        return Err(error::tool_failed(format!("git failed: {}", stderr.trim()))
            .with_data("exit_code", output.code.unwrap_or(-1))
            .with_data("stderr", stderr));
    }
    Ok(output)
}

/// A revision argument: anything but an option.
fn revision(args: &Map<String, Value>, name: &str) -> Result<Option<String>, ErrorObject> {
    let Some(value) = string(args, name)? else {
        return Ok(None);
    };
    if value.is_empty() || value.starts_with('-') || value.contains(['\0', '\n']) {
        return Err(error::invalid_at(name, "must be a revision, not an option"));
    }
    Ok(Some(value.to_owned()))
}

/// Path arguments, confined to the workspace.
fn pathspecs(args: &Map<String, Value>) -> Result<Vec<String>, ErrorObject> {
    let mut specs = Vec::new();
    for path in strings(args, "paths")?.unwrap_or_default() {
        let normalized =
            crate::path::normalize(&path).map_err(|reason| error::bad_path(&path, reason))?;
        // `:(literal)` turns off pathspec magic and globbing.
        specs.push(format!(":(literal){normalized}"));
    }
    Ok(specs)
}

fn text_output(output: &Output, max: usize) -> Value {
    let text = output.stdout.text();
    let (kept, cut_here) = cut(&text, max);
    json!({
        "text": kept,
        "bytes": output.stdout.total,
        "truncated": cut_here || output.stdout.truncated(),
    })
}

fn text_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "text": {"type": "string"},
            "bytes": {"type": "integer", "minimum": 0},
            "truncated": {"type": "boolean"}
        },
        "required": ["text", "bytes", "truncated"],
        "additionalProperties": false
    })
}

fn effects() -> Vec<EffectClass> {
    vec![EffectClass::FsRead, EffectClass::Exec]
}

macro_rules! git_tool {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone, Debug)]
        pub struct $name {
            executor: Arc<Executor>,
        }

        impl $name {
            /// The tool, running git with `executor`.
            pub fn new(executor: Arc<Executor>) -> Self {
                Self { executor }
            }
        }
    };
}

git_tool! {
    /// `git.status`: branch and changed files (`git status --porcelain=v1 --branch`).
    GitStatus
}

git_tool! {
    /// `git.diff`: the working tree (or the index, or between revisions) against a revision.
    GitDiff
}

git_tool! {
    /// `git.log`: recent commits.
    GitLog
}

git_tool! {
    /// `git.show`: a commit, or a file at a revision.
    GitShow
}

#[async_trait]
impl Tool for GitStatus {
    /// The levels at which the executor contains the commands this tool runs.
    fn contained(&self) -> Option<Vec<IsolationLevel>> {
        self.executor.contained()
    }

    fn spec(&self) -> ToolSpec {
        spec(
            "git.status",
            "The repository status of the workspace: current branch and every changed, staged \
             or untracked file (two-letter status codes as in git status --porcelain).",
            json!({"type": "object", "properties": {}, "additionalProperties": false}),
            json!({
                "type": "object",
                "properties": {
                    "branch": {"type": ["string", "null"]},
                    "entries": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "path": {"type": "string"},
                                "status": {"type": "string"},
                                "from": {"type": "string"}
                            },
                            "required": ["path", "status"],
                            "additionalProperties": false
                        }
                    },
                    "clean": {"type": "boolean"}
                },
                "required": ["branch", "entries", "clean"],
                "additionalProperties": false
            }),
            effects(),
            true,
            Some(IsolationLevel::Process),
        )
    }

    async fn invoke(
        &self,
        call: ToolCall,
        _progress: ProgressSink,
        cancel: CancelToken,
    ) -> Result<ToolOutput, ErrorObject> {
        let place = place(&call)?;
        let output = git(
            &self.executor,
            &place,
            [
                "status",
                "--porcelain=v1",
                "--branch",
                "-z",
                "--untracked-files=all",
            ]
            .map(str::to_owned)
            .to_vec(),
            &cancel,
        )
        .await?;
        let bytes = output.stdout.bytes();
        let text = String::from_utf8_lossy(&bytes);
        let mut fields = text.split('\0').filter(|field| !field.is_empty());
        let mut branch = None;
        let mut entries = Vec::new();
        while let Some(field) = fields.next() {
            if let Some(header) = field.strip_prefix("## ") {
                let name = header.split("...").next().unwrap_or(header);
                let name = name.strip_prefix("No commits yet on ").unwrap_or(name);
                branch = (!name.starts_with("HEAD (no branch)")).then(|| name.to_owned());
                continue;
            }
            if field.len() < 4 {
                continue;
            }
            let (status, path) = field.split_at(2);
            let mut entry = json!({"path": &path[1..], "status": status});
            if status.contains('R') || status.contains('C') {
                if let Some(from) = fields.next() {
                    entry["from"] = json!(from);
                }
            }
            entries.push(entry);
        }
        Ok(ToolOutput::new(json!({
            "branch": branch,
            "clean": entries.is_empty(),
            "entries": entries,
        })))
    }
}

#[async_trait]
impl Tool for GitDiff {
    /// The levels at which the executor contains the commands this tool runs.
    fn contained(&self) -> Option<Vec<IsolationLevel>> {
        self.executor.contained()
    }

    fn spec(&self) -> ToolSpec {
        spec(
            "git.diff",
            "git diff in the workspace: the working tree against the index (default), against \
             revision, or with staged the index against HEAD (or revision). paths limits it; \
             stat gives a summary instead of the patch; max_bytes caps the text (default 65536).",
            json!({
                "type": "object",
                "properties": {
                    "revision": {"type": "string", "minLength": 1},
                    "staged": {"type": "boolean"},
                    "stat": {"type": "boolean"},
                    "paths": {"type": "array", "items": {"type": "string", "minLength": 1}},
                    "max_bytes": {"type": "integer", "minimum": 1, "maximum": OUTPUT_MAX}
                },
                "additionalProperties": false
            }),
            text_schema(),
            effects(),
            true,
            Some(IsolationLevel::Process),
        )
    }

    async fn invoke(
        &self,
        call: ToolCall,
        _progress: ProgressSink,
        cancel: CancelToken,
    ) -> Result<ToolOutput, ErrorObject> {
        let place = place(&call)?;
        let args = &call.args;
        let max = integer(args, "max_bytes", 1, OUTPUT_MAX)?.unwrap_or(OUTPUT_DEFAULT) as usize;
        let mut argv: Vec<String> = ["diff", "--no-ext-diff", "--no-textconv", "--no-color"]
            .map(str::to_owned)
            .to_vec();
        if flag(args, "staged")? {
            argv.push("--cached".to_owned());
        }
        if flag(args, "stat")? {
            argv.push("--stat".to_owned());
        }
        if let Some(revision) = revision(args, "revision")? {
            argv.push(revision);
        }
        argv.push("--".to_owned());
        argv.extend(pathspecs(args)?);
        let output = git(&self.executor, &place, argv, &cancel).await?;
        Ok(ToolOutput::new(text_output(&output, max)))
    }
}

#[async_trait]
impl Tool for GitLog {
    /// The levels at which the executor contains the commands this tool runs.
    fn contained(&self) -> Option<Vec<IsolationLevel>> {
        self.executor.contained()
    }

    fn spec(&self) -> ToolSpec {
        spec(
            "git.log",
            "Recent commits of the workspace's repository (newest first): id, author name, \
             date and subject. revision starts somewhere else than HEAD; paths limits to commits \
             touching them; max_count caps the list (default 20).",
            json!({
                "type": "object",
                "properties": {
                    "revision": {"type": "string", "minLength": 1},
                    "paths": {"type": "array", "items": {"type": "string", "minLength": 1}},
                    "max_count": {"type": "integer", "minimum": 1, "maximum": 500}
                },
                "additionalProperties": false
            }),
            json!({
                "type": "object",
                "properties": {
                    "commits": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "id": {"type": "string"},
                                "author": {"type": "string"},
                                "date": {"type": "string"},
                                "subject": {"type": "string"}
                            },
                            "required": ["id", "author", "date", "subject"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["commits"],
                "additionalProperties": false
            }),
            effects(),
            true,
            Some(IsolationLevel::Process),
        )
    }

    async fn invoke(
        &self,
        call: ToolCall,
        _progress: ProgressSink,
        cancel: CancelToken,
    ) -> Result<ToolOutput, ErrorObject> {
        let place = place(&call)?;
        let args = &call.args;
        let count = integer(args, "max_count", 1, 500)?.unwrap_or(20);
        let mut argv = vec![
            "log".to_owned(),
            format!("--max-count={count}"),
            "--no-color".to_owned(),
            "--format=%H%x1f%an%x1f%aI%x1f%s%x1e".to_owned(),
        ];
        if let Some(revision) = revision(args, "revision")? {
            argv.push(revision);
        }
        argv.push("--".to_owned());
        argv.extend(pathspecs(args)?);
        let output = git(&self.executor, &place, argv, &cancel).await?;
        let text = output.stdout.text();
        let commits: Vec<Value> = text
            .split('\u{1e}')
            .map(str::trim)
            .filter(|record| !record.is_empty())
            .filter_map(|record| {
                let mut parts = record.split('\u{1f}');
                Some(json!({
                    "id": parts.next()?,
                    "author": parts.next()?,
                    "date": parts.next()?,
                    "subject": parts.next().unwrap_or(""),
                }))
            })
            .collect();
        Ok(ToolOutput::new(json!({"commits": commits})))
    }
}

#[async_trait]
impl Tool for GitShow {
    /// The levels at which the executor contains the commands this tool runs.
    fn contained(&self) -> Option<Vec<IsolationLevel>> {
        self.executor.contained()
    }

    fn spec(&self) -> ToolSpec {
        spec(
            "git.show",
            "Show a commit (message and patch) or, with path, the content of a file at that \
             revision. max_bytes caps the text (default 65536).",
            json!({
                "type": "object",
                "properties": {
                    "revision": {"type": "string", "minLength": 1},
                    "path": {"type": "string", "minLength": 1},
                    "max_bytes": {"type": "integer", "minimum": 1, "maximum": OUTPUT_MAX}
                },
                "required": ["revision"],
                "additionalProperties": false
            }),
            text_schema(),
            effects(),
            true,
            Some(IsolationLevel::Process),
        )
    }

    async fn invoke(
        &self,
        call: ToolCall,
        _progress: ProgressSink,
        cancel: CancelToken,
    ) -> Result<ToolOutput, ErrorObject> {
        let place = place(&call)?;
        let args = &call.args;
        let max = integer(args, "max_bytes", 1, OUTPUT_MAX)?.unwrap_or(OUTPUT_DEFAULT) as usize;
        let revision = revision(args, "revision")?
            .ok_or_else(|| error::invalid_at("revision", "is required"))?;
        let mut argv: Vec<String> = ["show", "--no-ext-diff", "--no-textconv", "--no-color"]
            .map(str::to_owned)
            .to_vec();
        match string(args, "path")? {
            Some(path) => {
                let path =
                    crate::path::normalize(path).map_err(|reason| error::bad_path(path, reason))?;
                argv.push(format!("{revision}:{path}"));
            }
            None => argv.push(revision),
        }
        argv.push("--".to_owned());
        let output = git(&self.executor, &place, argv, &cancel).await?;
        Ok(ToolOutput::new(text_output(&output, max)))
    }
}
