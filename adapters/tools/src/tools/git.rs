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
//! A `local` workspace may be a subdirectory of its repository. The tools then keep to it, as the
//! file tools do: paths are relative to the workspace, status, diffs and patches leave out what
//! lies outside of it, `git.log` lists the commits that change it, and a revision must name
//! commits, since `HEAD:x` or `HEAD^{tree}` name files and trees from the top of the repository.
//! What is the repository's own stays visible: branches, and the messages of its commits. A copy
//! lies in the state directory, so only git data in the copy itself counts, never a repository
//! above it.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use reins_core::call::{CancelToken, ProgressSink};
use reins_core::tool::{Tool, ToolCall, ToolOutput};
use reins_core::workspace::Workspace;
use reins_protocol::common::{EffectClass, IsolationLevel, ToolSpec, WorkspaceKind};
use reins_protocol::{ErrorCode, ErrorObject};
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
    /// The path of `root` in its repository, with a `/` at the end, when `root` is a part of it.
    part: Option<String>,
}

/// The place of a call's workspace.
async fn place(
    executor: &Executor,
    call: &ToolCall,
    cancel: &CancelToken,
) -> Result<Place, ErrorObject> {
    let copy = call
        .workspace
        .as_ref()
        .and_then(|workspace| workspace.as_any())
        .and_then(|any| any.downcast_ref::<DirWorkspace>())
        .is_some_and(|workspace| workspace.kind() != WorkspaceKind::Local);
    let mut place = Place {
        root: directory(call)?,
        copy,
        part: None,
    };
    let args = ["rev-parse", "--is-inside-work-tree", "--show-prefix"];
    let found = run(executor, &place, args.map(str::to_owned).to_vec(), cancel).await?;
    let found = found.stdout.text();
    if let Some(prefix) = found.strip_prefix("true\n") {
        let prefix = prefix.strip_suffix('\n').unwrap_or(prefix);
        place.part = (!prefix.is_empty()).then(|| prefix.to_owned());
        return Ok(place);
    }
    // Without a work tree there is no part to keep to: the workspace holds a bare repository, or
    // it does not hold what git would show.
    let args = ["rev-parse", "--is-bare-repository", "--absolute-git-dir"];
    let found = run(executor, &place, args.map(str::to_owned).to_vec(), cancel).await?;
    let real = |path: &Path| std::fs::canonicalize(path).ok();
    let held = found
        .stdout
        .text()
        .strip_prefix("true\n")
        .and_then(|dir| real(Path::new(dir.trim_end_matches('\n'))))
        .zip(real(&place.root))
        .is_some_and(|(dir, root)| dir.starts_with(root));
    if held {
        Ok(place)
    } else {
        Err(error::tool_failed(
            "the workspace is outside of the work tree of its repository",
        ))
    }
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

/// Run git with the repository's filter drivers off.
async fn git(
    executor: &Executor,
    place: &Place,
    args: Vec<String>,
    cancel: &CancelToken,
) -> Result<Output, ErrorObject> {
    let mut full = neutralized_filters(executor, place, cancel).await;
    full.extend(args);
    run(executor, place, full, cancel).await
}

async fn run(
    executor: &Executor,
    place: &Place,
    args: Vec<String>,
    cancel: &CancelToken,
) -> Result<Output, ErrorObject> {
    let output = executor
        .run(git_command(place, args), cancel)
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

/// The commits `revision` names. In a part of a repository it must name nothing else: a tree or a
/// file given by a revision (`HEAD:x`, `HEAD^{tree}`, the ID of an object) may lie outside of it.
async fn commits(
    executor: &Executor,
    place: &Place,
    revision: &str,
    cancel: &CancelToken,
) -> Result<Vec<String>, ErrorObject> {
    let refused = || {
        error::invalid_at(
            "revision",
            "must name a commit: the workspace is a part of its repository, and files are named \
             by their paths in it",
        )
    };
    let parse = |args: Vec<String>| {
        let mut argv = vec!["rev-parse".to_owned()];
        argv.extend(args);
        argv.push("--".to_owned());
        run(executor, place, argv, cancel)
    };
    let ids = |output: &Output| -> Vec<String> {
        let text = output.stdout.text();
        let lines = text.lines().filter(|line| *line != "--");
        lines
            .map(|line| line.trim_start_matches('^').to_owned())
            .collect()
    };
    let objects = match parse(vec![revision.to_owned()]).await {
        // Git's message would tell whether a file outside of the workspace exists.
        Err(error) if error.code == ErrorCode::ToolFailed && revision.contains(':') => {
            return Err(refused());
        }
        other => ids(&other?),
    };
    let peeled = objects.iter().map(|id| format!("{id}^{{commit}}"));
    match parse(peeled.collect()).await {
        Err(error) if error.code == ErrorCode::ToolFailed => Err(refused()),
        other => Ok(ids(&other?)),
    }
}

/// The arguments of a diff or a log after its options.
async fn range(
    executor: &Executor,
    place: &Place,
    revision: Option<String>,
    mut pathspecs: Vec<String>,
    cancel: &CancelToken,
) -> Result<Vec<String>, ErrorObject> {
    if place.part.is_some() {
        if let Some(revision) = &revision {
            commits(executor, place, revision, cancel).await?;
        }
        if pathspecs.is_empty() {
            pathspecs.push(".".to_owned());
        }
    }
    let mut argv: Vec<String> = revision.into_iter().collect();
    argv.push("--".to_owned());
    argv.extend(pathspecs);
    Ok(argv)
}

/// Path arguments, confined to the workspace. Git reads them from the directory it runs in.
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

/// Options that keep a diff to a part of a repository, in the form [`relative`] reads whatever
/// the repository's configuration says.
const PART_OPTIONS: [&str; 4] = [
    "--relative",
    "--submodule=short",
    "--src-prefix=a/",
    "--dst-prefix=b/",
];

/// `text`, a diff limited to `part`, with every path relative to it. Git's `--relative` leaves two
/// kinds of paths as they are: those of combined diffs (merges and conflicts), and those of files
/// with a conflict in a `--stat` (`stat`; a patch may have such a line in the text of a file).
fn relative(text: &str, part: &str, stat: bool) -> String {
    let quoted = c_quoted(part);
    let strip = |line: &str, word: &str, side: &str| -> Option<String> {
        let path = line.strip_prefix(word)?;
        let Some(path) = path.strip_prefix('"') else {
            let path = path.strip_prefix(side)?.strip_prefix(part)?;
            return Some(format!("{word}{side}{path}"));
        };
        let path = path.strip_prefix(side)?.strip_prefix(&quoted)?;
        let (path, rest) = path.rsplit_once('"')?;
        // The quotes may have been for the part only.
        let quote = if path.contains(['\\', ' ']) { "\"" } else { "" };
        Some(format!("{word}{quote}{side}{path}{quote}{rest}"))
    };
    let mut combined = false;
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        if line.starts_with("diff ") {
            combined = line.starts_with("diff --cc ");
        } else if line.starts_with("@@@") {
            combined = false;
        }
        let stripped = if combined {
            strip(line, "diff --cc ", "")
                .or_else(|| strip(line, "--- ", "a/"))
                .or_else(|| strip(line, "+++ ", "b/"))
        } else if stat && line.trim_end().ends_with(" | Unmerged") {
            strip(line, " ", "")
        } else {
            None
        };
        out.push_str(stripped.as_deref().unwrap_or(line));
    }
    out
}

/// `text` as git writes it between quotes (with `core.quotePath` off).
fn c_quoted(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            '\x07' => out.push_str("\\a"),
            '\x08' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\x0b' => out.push_str("\\v"),
            '\x0c' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            c if c.is_ascii_control() => out.push_str(&format!("\\{:03o}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// What git printed; `part` is given for a diff limited to it, `stat` for a `--stat`.
fn text_output(output: &Output, part: Option<&str>, stat: bool, max: usize) -> Value {
    let printed = output.stdout.text();
    let text = part.map_or_else(|| printed.clone(), |part| relative(&printed, part, stat));
    let (kept, cut_here) = cut(&text, max);
    json!({
        "text": kept,
        "bytes": output.stdout.total - (printed.len() - text.len()) as u64,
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
             or untracked file of the workspace (two-letter status codes as in git status \
             --porcelain).",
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
        let place = place(&self.executor, &call, &cancel).await?;
        let mut argv: Vec<String> = [
            "status",
            "--porcelain=v1",
            "--branch",
            "-z",
            "--untracked-files=all",
        ]
        .map(str::to_owned)
        .to_vec();
        if place.part.is_some() {
            argv.extend(["--".to_owned(), ".".to_owned()]);
        }
        let output = git(&self.executor, &place, argv, &cancel).await?;
        // These paths start at the top of the repository.
        let part = place.part.as_deref().unwrap_or("");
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
            let from = match status.contains(['R', 'C']) {
                true => fields.next().and_then(|from| from.strip_prefix(part)),
                false => None,
            };
            let Some(path) = path[1..].strip_prefix(part) else {
                continue;
            };
            let mut entry = json!({"path": path, "status": status});
            if let Some(from) = from {
                entry["from"] = json!(from);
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
        let args = &call.args;
        let max = integer(args, "max_bytes", 1, OUTPUT_MAX)?.unwrap_or(OUTPUT_DEFAULT) as usize;
        let mut argv: Vec<String> = ["diff", "--no-ext-diff", "--no-textconv", "--no-color"]
            .map(str::to_owned)
            .to_vec();
        if flag(args, "staged")? {
            argv.push("--cached".to_owned());
        }
        let stat = flag(args, "stat")?;
        if stat {
            argv.push("--stat".to_owned());
        }
        let (revision, paths) = (revision(args, "revision")?, pathspecs(args)?);
        let place = place(&self.executor, &call, &cancel).await?;
        if place.part.is_some() {
            argv.extend(PART_OPTIONS.map(str::to_owned));
        }
        argv.extend(range(&self.executor, &place, revision, paths, &cancel).await?);
        let output = git(&self.executor, &place, argv, &cancel).await?;
        Ok(ToolOutput::new(text_output(
            &output,
            place.part.as_deref(),
            stat,
            max,
        )))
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
             date and subject; of a workspace that is a part of its repository, the commits \
             touching it. revision starts somewhere else than HEAD; paths limits to commits \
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
        let args = &call.args;
        let count = integer(args, "max_count", 1, 500)?.unwrap_or(20);
        let mut argv = vec![
            "log".to_owned(),
            format!("--max-count={count}"),
            "--no-color".to_owned(),
            "--format=%H%x1f%an%x1f%aI%x1f%s%x1e".to_owned(),
        ];
        let (revision, paths) = (revision(args, "revision")?, pathspecs(args)?);
        let place = place(&self.executor, &call, &cancel).await?;
        argv.extend(range(&self.executor, &place, revision, paths, &cancel).await?);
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
        let args = &call.args;
        let max = integer(args, "max_bytes", 1, OUTPUT_MAX)?.unwrap_or(OUTPUT_DEFAULT) as usize;
        let revision = revision(args, "revision")?
            .ok_or_else(|| error::invalid_at("revision", "is required"))?;
        let mut argv: Vec<String> = ["show", "--no-ext-diff", "--no-textconv", "--no-color"]
            .map(str::to_owned)
            .to_vec();
        let path = match string(args, "path")? {
            Some(path) => {
                Some(crate::path::normalize(path).map_err(|reason| error::bad_path(path, reason))?)
            }
            None => None,
        };
        let place = place(&self.executor, &call, &cancel).await?;
        let commits = match place.part {
            Some(_) => commits(&self.executor, &place, &revision, &cancel).await?,
            None => Vec::new(),
        };
        let mut part = None;
        match (path, &place.part) {
            (Some(path), None) => argv.extend([format!("{revision}:{path}"), "--".to_owned()]),
            (Some(path), Some(_)) => {
                let [commit] = commits.as_slice() else {
                    return Err(error::invalid_at("revision", "must name one commit"));
                };
                // The commit's ID, so that the path cannot become a part of the revision.
                argv.extend([format!("{commit}:./{path}"), "--".to_owned()]);
            }
            (None, None) => argv.extend([revision, "--".to_owned()]),
            (None, Some(prefix)) => {
                part = Some(prefix.as_str());
                argv.extend(PART_OPTIONS.map(str::to_owned));
                // `--sparse` keeps the message of a commit that changes nothing in the part.
                argv.extend(["--sparse".to_owned(), revision]);
                argv.extend(["--".to_owned(), ".".to_owned()]);
            }
        }
        let output = git(&self.executor, &place, argv, &cancel).await?;
        Ok(ToolOutput::new(text_output(&output, part, false, max)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_of_combined_diffs_become_relative() {
        let printed = "diff --cc top/x/a.txt\n--- a/top/x/a.txt\n+++ b/top/x/a.txt\n@@@ -1,1 -1,1 +1,1 @@@\n\
                       --- a/top/x/a.txt\n++diff\n\
                       diff --cc top/x/new\nnew file mode 100644\n--- /dev/null\n+++ b/top/x/new\n@@@ -0,0 -0,0 +1,1 @@@\n\
                       ++n\n\
                       diff --git a/top/x/b b/top/x/b\n--- a/top/x/b\n+++ b/top/x/b\n\
                       \x20top/x/c | Unmerged\n";
        assert_eq!(
            relative(printed, "top/x/", false),
            "diff --cc a.txt\n--- a/a.txt\n+++ b/a.txt\n@@@ -1,1 -1,1 +1,1 @@@\n\
             --- a/top/x/a.txt\n++diff\n\
             diff --cc new\nnew file mode 100644\n--- /dev/null\n+++ b/new\n@@@ -0,0 -0,0 +1,1 @@@\n\
             ++n\n\
             diff --git a/top/x/b b/top/x/b\n--- a/top/x/b\n+++ b/top/x/b\n\
             \x20top/x/c | Unmerged\n"
        );
        assert_eq!(
            relative(" top/x/c | Unmerged\n top/x/c | 1 +\n", "top/x/", true),
            " c | Unmerged\n top/x/c | 1 +\n"
        );
    }

    #[test]
    fn quoted_paths_of_combined_diffs_become_relative() {
        assert_eq!(c_quoted("é \"\\\t\n\x01/"), r#"é \"\\\t\n\001/"#);
        let printed = r#"diff --cc "a \"b\"/é\t"
--- "a/a \"b\"/é\t"
+++ "b/a \"b\"/é\t"
@@@
diff --cc "a \"b\"/é"
"#;
        assert_eq!(
            relative(printed, "a \"b\"/", false),
            "diff --cc \"é\\t\"\n--- \"a/é\\t\"\n+++ \"b/é\\t\"\n@@@\ndiff --cc é\n"
        );
    }
}
