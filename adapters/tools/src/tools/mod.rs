//! The tools: core [`Tool`]s over a run's workspace.
//!
//! | Tool | Effects | Idempotent | Isolation |
//! |---|---|---|---|
//! | `workspace.read`, `workspace.list`, `workspace.search`, `workspace.diff` | `fs.read` | yes | `none` |
//! | `workspace.fork` | `fs.read` | yes (a repeat makes another copy) | `none` |
//! | `workspace.discard` | `fs.write` | yes (a discarded workspace stays discarded) | `none` |
//! | `workspace.write` | `fs.write` | no (reconciled from hashes) | `none` |
//! | `workspace.apply_patch` | `fs.write` | no (reconciled from hashes) | `none` |
//! | `git.status`, `git.diff`, `git.log`, `git.show` | `fs.read`, `exec` | yes | `process` |
//! | `exec.run` | configurable (default `fs.read`, `fs.write`, `exec`) | no | configurable (default `process`) |
//! | `check` | configurable (default `fs.read`, `exec`) | yes | configurable (default `process`) |
//! | `check.list` | `fs.read` | yes | `none` |
//!
//! [`Toolbox`] builds them all with one executor and one artifact sink.

use std::path::PathBuf;
use std::sync::Arc;

use reins_core::tool::{Tool, ToolCall};
use reins_core::workspace::Workspace;
use reins_protocol::common::{EffectClass, EffectClasses, IsolationLevel, JsonSchema, ToolSpec};
use reins_protocol::ident::Name;
use reins_protocol::ErrorObject;
use serde_json::{json, Map, Value};

use crate::artifacts::ArtifactSink;
use crate::error;
use crate::exec::Executor;

pub mod check;
pub mod files;
pub mod git;
pub mod run;

pub use check::{CheckList, CheckTool};
pub use files::{
    ApplyPatch, DiffTool, DiscardTool, ForkTool, ListTool, ReadTool, SearchTool, WriteTool,
};
pub use git::{GitDiff, GitLog, GitShow, GitStatus};
pub use run::{ExecRule, ExecTool};

/// A tool specification from its parts.
pub(crate) fn spec(
    name: &str,
    description: &str,
    input: Value,
    output: Value,
    effects: Vec<EffectClass>,
    idempotent: bool,
    isolation: Option<IsolationLevel>,
) -> ToolSpec {
    ToolSpec {
        name: Name::new(name).expect("tool names are valid names"),
        description: description.to_owned(),
        input_schema: JsonSchema::new(input).expect("input schemas are objects"),
        output_schema: Some(JsonSchema::new(output).expect("output schemas are objects")),
        effects,
        idempotent,
        isolation,
        path_args: None,
    }
}

/// The schema of an artifact reference inside an output.
pub(crate) fn artifact_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "ref": {"type": "string"},
            "kind": {"type": "string"},
            "bytes": {"type": "integer", "minimum": 0},
            "media_type": {"type": "string"},
            "digest": {"type": "string"}
        },
        "required": ["ref", "kind", "bytes"]
    })
}

/// The schema of a digest or `null`.
pub(crate) fn digest_or_null() -> Value {
    json!({"type": ["string", "null"], "pattern": "^sha256:[0-9a-f]{64}$"})
}

/// The workspace of a call.
pub(crate) fn workspace(call: &ToolCall) -> Result<Arc<dyn Workspace>, ErrorObject> {
    call.workspace.clone().ok_or_else(|| {
        error::tool_failed(format!(
            "{} needs a workspace and the run has none",
            call.tool
        ))
    })
}

/// The working directory of a call's workspace, for tools that run programs in it.
pub(crate) fn directory(call: &ToolCall) -> Result<PathBuf, ErrorObject> {
    let workspace = workspace(call)?;
    let root = call
        .handle
        .as_ref()
        .and_then(|handle| handle.root.clone())
        .or_else(|| workspace.root())
        .ok_or_else(|| {
            error::tool_failed(format!(
                "{} runs programs and needs a workspace on a directory (local or disposable)",
                call.tool
            ))
        })?;
    let root = PathBuf::from(root);
    if !root.is_absolute() || !root.is_dir() {
        return Err(error::tool_failed(format!(
            "the workspace directory {} is not available",
            root.display()
        )));
    }
    Ok(root)
}

/// A string argument.
pub(crate) fn string<'a>(
    args: &'a Map<String, Value>,
    name: &str,
) -> Result<Option<&'a str>, ErrorObject> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        Some(_) => Err(error::invalid_at(name, "must be a string")),
    }
}

/// A required string argument.
pub(crate) fn required<'a>(
    args: &'a Map<String, Value>,
    name: &str,
) -> Result<&'a str, ErrorObject> {
    string(args, name)?.ok_or_else(|| error::invalid_at(name, "is required"))
}

/// A boolean argument.
pub(crate) fn flag(args: &Map<String, Value>, name: &str) -> Result<bool, ErrorObject> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(error::invalid_at(name, "must be a boolean")),
    }
}

/// An integer argument within `min..=max`.
pub(crate) fn integer(
    args: &Map<String, Value>,
    name: &str,
    min: u64,
    max: u64,
) -> Result<Option<u64>, ErrorObject> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => match value.as_u64() {
            Some(number) if (min..=max).contains(&number) => Ok(Some(number)),
            _ => Err(error::invalid_at(
                name,
                format!("must be an integer from {min} to {max}"),
            )),
        },
    }
}

/// An array-of-strings argument.
pub(crate) fn strings(
    args: &Map<String, Value>,
    name: &str,
) -> Result<Option<Vec<String>>, ErrorObject> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| error::invalid_at(name, "must be an array of strings"))
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        Some(_) => Err(error::invalid_at(name, "must be an array of strings")),
    }
}

/// Cut `text` to at most `limit` bytes on a character boundary.
pub(crate) fn cut(text: &str, limit: usize) -> (&str, bool) {
    if text.len() <= limit {
        return (text, false);
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (&text[..end], true)
}

/// Builds every tool of this crate with one executor and one artifact sink.
#[derive(Clone)]
pub struct Toolbox {
    executor: Arc<Executor>,
    artifacts: Option<Arc<dyn ArtifactSink>>,
    exec_rules: Vec<ExecRule>,
    checks: CheckTool,
}

impl std::fmt::Debug for Toolbox {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Toolbox")
            .field("exec_rules", &self.exec_rules)
            .finish_non_exhaustive()
    }
}

impl Toolbox {
    /// A toolbox running programs with `executor`.
    pub fn new(executor: Arc<Executor>) -> Self {
        Self {
            checks: CheckTool::new(executor.clone()),
            executor,
            artifacts: None,
            exec_rules: Vec::new(),
        }
    }

    /// Store full logs and diffs as artifacts through `sink`.
    #[must_use]
    pub fn artifacts(mut self, sink: Arc<dyn ArtifactSink>) -> Self {
        self.checks = self.checks.artifacts(sink.clone());
        self.artifacts = Some(sink);
        self
    }

    /// The commands `exec.run` may run. Without rules `exec.run` is not part of
    /// [`tools`](Toolbox::tools).
    #[must_use]
    pub fn exec_rules(mut self, rules: Vec<ExecRule>) -> Self {
        self.exec_rules = rules;
        self
    }

    /// Replace the `check` tool (explicit profiles, detection, isolation, effects).
    #[must_use]
    pub fn checks(mut self, checks: CheckTool) -> Self {
        self.checks = match &self.artifacts {
            Some(sink) => checks.artifacts(sink.clone()),
            None => checks,
        };
        self
    }

    /// The workspace tools only: read, list, search, diff, write, apply_patch, fork, discard.
    pub fn workspace_tools(&self) -> Vec<Arc<dyn Tool>> {
        vec![
            Arc::new(ReadTool),
            Arc::new(ListTool),
            Arc::new(SearchTool),
            Arc::new(DiffTool::new(self.artifacts.clone())),
            Arc::new(WriteTool),
            Arc::new(ApplyPatch::new(self.artifacts.clone())),
            Arc::new(ForkTool),
            Arc::new(DiscardTool),
        ]
    }

    /// The tools that only read the workspace's content: `workspace.read`, `workspace.list`,
    /// `workspace.search` and `workspace.diff`. Each declares `fs.read` alone and runs no
    /// program. `workspace.fork` also declares only `fs.read`, but it creates a workspace (state
    /// of the run), so it is left out; `check.list` declares only `fs.read` too, but it is not a
    /// tool of the workspace's content ([`tools_declaring_only`](Self::tools_declaring_only)
    /// includes both).
    pub fn fs_read_tools(&self) -> Vec<Arc<dyn Tool>> {
        vec![
            Arc::new(ReadTool),
            Arc::new(ListTool),
            Arc::new(SearchTool),
            Arc::new(DiffTool::new(self.artifacts.clone())),
        ]
    }

    /// The tools of [`tools`](Self::tools) whose declared effects are all among `classes` (a
    /// tool that declares no effect is included).
    pub fn tools_declaring_only(&self, classes: &EffectClasses) -> Vec<Arc<dyn Tool>> {
        self.tools()
            .into_iter()
            .filter(|tool| {
                tool.spec()
                    .effects
                    .iter()
                    .all(|effect| classes.contains(effect))
            })
            .collect()
    }

    /// The tools that do not change the workspace (they may run commands): read, list, search,
    /// diff, the git tools, `check` and `check.list`. For tools that only read the content, see
    /// [`fs_read_tools`](Self::fs_read_tools).
    pub fn read_only_tools(&self) -> Vec<Arc<dyn Tool>> {
        vec![
            Arc::new(ReadTool),
            Arc::new(ListTool),
            Arc::new(SearchTool),
            Arc::new(DiffTool::new(self.artifacts.clone())),
            Arc::new(GitStatus::new(self.executor.clone())),
            Arc::new(GitDiff::new(self.executor.clone())),
            Arc::new(GitLog::new(self.executor.clone())),
            Arc::new(GitShow::new(self.executor.clone())),
            Arc::new(self.checks.clone()),
            Arc::new(CheckList::new(self.checks.clone())),
        ]
    }

    /// Every tool (`exec.run` only when rules were given).
    pub fn tools(&self) -> Vec<Arc<dyn Tool>> {
        let mut tools = self.workspace_tools();
        tools.extend([
            Arc::new(GitStatus::new(self.executor.clone())) as Arc<dyn Tool>,
            Arc::new(GitDiff::new(self.executor.clone())),
            Arc::new(GitLog::new(self.executor.clone())),
            Arc::new(GitShow::new(self.executor.clone())),
            Arc::new(self.checks.clone()),
            Arc::new(CheckList::new(self.checks.clone())),
        ]);
        if !self.exec_rules.is_empty() {
            let mut exec = ExecTool::new(self.executor.clone(), self.exec_rules.clone());
            if let Some(sink) = &self.artifacts {
                exec = exec.artifacts(sink.clone());
            }
            tools.push(Arc::new(exec));
        }
        tools
    }
}
