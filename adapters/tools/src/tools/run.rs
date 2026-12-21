//! `exec.run`: run an allowlisted command in the workspace.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use reins_core::call::{CancelToken, ProgressSink};
use reins_core::tool::{Tool, ToolCall, ToolOutput};
use reins_protocol::common::{ArtifactKind, EffectClass, IsolationLevel, ToolSpec};
use reins_protocol::ErrorObject;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use super::{artifact_schema, directory, integer, spec, string, strings};
use crate::artifacts::{self, ArtifactSink};
use crate::error;
use crate::exec::{Command, Executor, Output};
use crate::path::Access;

/// One allowed command: the argument vector a call must start with.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecRule {
    /// The program and the arguments every allowed call starts with, compared exactly.
    pub argv: Vec<String>,
    /// Whether further arguments may follow.
    #[serde(default)]
    pub extra_args: bool,
}

impl ExecRule {
    /// Exactly this argument vector.
    pub fn exact(argv: &[&str]) -> Self {
        Self {
            argv: argv.iter().map(|arg| (*arg).to_owned()).collect(),
            extra_args: false,
        }
    }

    /// This argument vector followed by any arguments.
    pub fn prefix(argv: &[&str]) -> Self {
        Self {
            argv: argv.iter().map(|arg| (*arg).to_owned()).collect(),
            extra_args: true,
        }
    }

    /// Whether `argv` is allowed by this rule.
    pub fn allows(&self, argv: &[String]) -> bool {
        !self.argv.is_empty()
            && argv.len() >= self.argv.len()
            && argv[..self.argv.len()] == self.argv[..]
            && (self.extra_args || argv.len() == self.argv.len())
    }
}

/// `exec.run`: an argument vector (never a shell line) that an [`ExecRule`] allows, run by the
/// [`Executor`] in the workspace directory (or a subdirectory). A non-zero exit is a result,
/// not an error. Standard output and error come back inline up to a cap (their ends); the whole
/// captured output is an artifact when the host stores artifacts.
///
/// Not idempotent by default (a command may change anything it can reach) and therefore
/// never repeated after an interruption: the controller gets `unknown_outcome`.
#[derive(Clone)]
pub struct ExecTool {
    executor: Arc<Executor>,
    rules: Vec<ExecRule>,
    effects: Vec<EffectClass>,
    isolation: IsolationLevel,
    idempotent: bool,
    artifacts: Option<Arc<dyn ArtifactSink>>,
    timeout: Duration,
    max_timeout: Duration,
    inline_bytes: usize,
}

impl std::fmt::Debug for ExecTool {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ExecTool")
            .field("rules", &self.rules)
            .field("isolation", &self.isolation)
            .finish_non_exhaustive()
    }
}

impl ExecTool {
    /// The tool with `rules`, declaring `fs.read`, `fs.write` and `exec`, requiring the
    /// `process` level, with a 120 s default timeout (at most 30 min per call) and 16 KiB of
    /// each stream inline.
    pub fn new(executor: Arc<Executor>, rules: Vec<ExecRule>) -> Self {
        Self {
            executor,
            rules,
            effects: vec![EffectClass::FsRead, EffectClass::FsWrite, EffectClass::Exec],
            isolation: IsolationLevel::Process,
            idempotent: false,
            artifacts: None,
            timeout: Duration::from_secs(120),
            max_timeout: Duration::from_secs(30 * 60),
            inline_bytes: 16 * 1024,
        }
    }

    /// The effects the tool declares (they decide which grants a run needs).
    #[must_use]
    pub fn effects(mut self, effects: Vec<EffectClass>) -> Self {
        self.effects = effects;
        self
    }

    /// The isolation level commands run with (`sandbox`: no network).
    #[must_use]
    pub fn isolation(mut self, isolation: IsolationLevel) -> Self {
        self.isolation = isolation;
        self
    }

    /// Declare the allowed commands harmless to repeat.
    #[must_use]
    pub fn idempotent(mut self, idempotent: bool) -> Self {
        self.idempotent = idempotent;
        self
    }

    /// Store whole outputs through `sink`.
    #[must_use]
    pub fn artifacts(mut self, sink: Arc<dyn ArtifactSink>) -> Self {
        self.artifacts = Some(sink);
        self
    }

    /// The default and the largest timeout of a call.
    #[must_use]
    pub fn timeouts(mut self, default: Duration, max: Duration) -> Self {
        self.timeout = default;
        self.max_timeout = max.max(default);
        self
    }

    /// Bytes of each stream returned inline.
    #[must_use]
    pub fn inline_bytes(mut self, bytes: usize) -> Self {
        self.inline_bytes = bytes;
        self
    }
}

/// The working directory of a command: the workspace root or a directory below it.
pub(crate) fn working_dir(
    root: &std::path::Path,
    cwd: Option<&str>,
) -> Result<PathBuf, ErrorObject> {
    let Some(cwd) = cwd.filter(|cwd| !cwd.is_empty() && *cwd != ".") else {
        return Ok(root.to_path_buf());
    };
    let rel = crate::path::normalize(cwd).map_err(|reason| error::bad_path(cwd, reason))?;
    let full = crate::path::resolve(root, &rel, Access::Read)
        .map_err(|reason| error::bad_path(&rel, reason))?;
    if !full.is_dir() {
        return Err(error::bad_path(&rel, "is not a directory of the workspace"));
    }
    Ok(full)
}

/// The program of a command that runs in `dir` (under `root`): a relative path with a `/`
/// (`./gradlew`, `bin/test`) must name a file inside the workspace, found with the
/// workspace's confinement rules, and is returned as an absolute path; bare names (looked up
/// on `PATH`) and absolute paths are returned as they are.
pub(crate) fn program_in(
    root: &std::path::Path,
    dir: &std::path::Path,
    program: &str,
) -> Result<String, ErrorObject> {
    if !program.contains('/') || program.starts_with('/') {
        return Ok(program.to_owned());
    }
    let below = dir
        .strip_prefix(root)
        .map_err(|_| error::bad_path(program, "runs outside the workspace"))?;
    let joined = if below.as_os_str().is_empty() {
        program.to_owned()
    } else {
        format!("{}/{program}", below.to_string_lossy())
    };
    let rel = crate::path::normalize(&joined).map_err(|reason| error::bad_path(program, reason))?;
    let full = crate::path::resolve(root, &rel, Access::Read)
        .map_err(|reason| error::bad_path(program, reason))?;
    if !full.is_file() {
        return Err(error::bad_path(program, "is not a file of the workspace"));
    }
    Ok(full.to_string_lossy().into_owned())
}

/// A command line for people (not for a shell).
pub(crate) fn display(argv: &[String]) -> String {
    argv.iter()
        .map(|arg| {
            if !arg.is_empty()
                && arg
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_./=:@+,".contains(c))
            {
                arg.clone()
            } else {
                format!("'{}'", arg.replace('\'', "'\\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The full log of a command: what ran, how it ended, both streams.
pub(crate) fn log(argv: &[String], cwd: &str, output: &Output) -> Vec<u8> {
    let mut log = format!(
        "$ {}\n# cwd: {}\n# exit: {}\n",
        display(argv),
        if cwd.is_empty() { "." } else { cwd },
        match (output.code, output.timed_out) {
            (_, true) => "timed out".to_owned(),
            (Some(code), _) => code.to_string(),
            (None, _) => format!("signal {}", output.signal.unwrap_or(0)),
        }
    )
    .into_bytes();
    log.extend_from_slice(b"--- stdout ---\n");
    log.extend_from_slice(&output.stdout.bytes());
    log.extend_from_slice(b"\n--- stderr ---\n");
    log.extend_from_slice(&output.stderr.bytes());
    log
}

#[async_trait]
impl Tool for ExecTool {
    /// The levels at which the executor contains the commands this tool runs.
    fn contained(&self) -> Option<Vec<IsolationLevel>> {
        self.executor.contained()
    }

    fn spec(&self) -> ToolSpec {
        let allowed: Vec<String> = self
            .rules
            .iter()
            .map(|rule| {
                format!(
                    "{}{}",
                    display(&rule.argv),
                    if rule.extra_args { " ..." } else { "" }
                )
            })
            .collect();
        spec(
            "exec.run",
            &format!(
                "Run a command in the workspace: argv is the program and its arguments (no \
                 shell). Allowed: {}. cwd is a workspace-relative directory; timeout_ms defaults \
                 to {} ms. A non-zero exit code is reported, not an error.",
                allowed.join("; "),
                self.timeout.as_millis()
            ),
            json!({
                "type": "object",
                "properties": {
                    "argv": {"type": "array", "items": {"type": "string"}, "minItems": 1},
                    "cwd": {"type": "string"},
                    "timeout_ms": {"type": "integer", "minimum": 1, "maximum": self.max_timeout.as_millis() as u64}
                },
                "required": ["argv"],
                "additionalProperties": false
            }),
            json!({
                "type": "object",
                "properties": {
                    "argv": {"type": "array", "items": {"type": "string"}},
                    "exit_code": {"type": ["integer", "null"]},
                    "signal": {"type": ["integer", "null"]},
                    "timed_out": {"type": "boolean"},
                    "duration_ms": {"type": "integer", "minimum": 0},
                    "stdout": {"type": "string"},
                    "stderr": {"type": "string"},
                    "stdout_bytes": {"type": "integer", "minimum": 0},
                    "stderr_bytes": {"type": "integer", "minimum": 0},
                    "truncated": {"type": "boolean"},
                    "log": artifact_schema()
                },
                "required": ["argv", "exit_code", "signal", "timed_out", "duration_ms", "stdout", "stderr", "stdout_bytes", "stderr_bytes", "truncated"],
                "additionalProperties": false
            }),
            self.effects.clone(),
            self.idempotent,
            Some(self.isolation),
        )
    }

    async fn invoke(
        &self,
        call: ToolCall,
        _progress: ProgressSink,
        cancel: CancelToken,
    ) -> Result<ToolOutput, ErrorObject> {
        let args: &Map<String, Value> = &call.args;
        let argv = strings(args, "argv")?.unwrap_or_default();
        if argv.is_empty() {
            return Err(error::invalid_at("argv", "must name a program"));
        }
        if !self.rules.iter().any(|rule| rule.allows(&argv)) {
            return Err(error::invalid_at(
                "argv",
                format!("is not an allowed command: {}", display(&argv)),
            ));
        }
        let root = directory(&call)?;
        let cwd = string(args, "cwd")?;
        let dir = working_dir(&root, cwd)?;
        let max_ms = self.max_timeout.as_millis() as u64;
        let timeout =
            integer(args, "timeout_ms", 1, max_ms)?.map_or(self.timeout, Duration::from_millis);
        let mut resolved = argv.clone();
        resolved[0] = program_in(&root, &dir, &argv[0])?;
        let command = Command::new(resolved, dir)
            .timeout(timeout)
            .isolation(self.isolation)
            .writable(vec![root.clone()]);
        let output = self
            .executor
            .run(command, &cancel)
            .await
            .map_err(|problem| problem.into_tool_error("exec.run"))?;
        let stdout = output.stdout.tail_text(self.inline_bytes);
        let stderr = output.stderr.tail_text(self.inline_bytes);
        let truncated = output.stdout.truncated()
            || output.stderr.truncated()
            || output.stdout.total > self.inline_bytes as u64
            || output.stderr.total > self.inline_bytes as u64;
        let mut value = json!({
            "argv": argv,
            "exit_code": output.code,
            "signal": output.signal,
            "timed_out": output.timed_out,
            "duration_ms": output.duration.as_millis() as u64,
            "stdout": stdout,
            "stderr": stderr,
            "stdout_bytes": output.stdout.total,
            "stderr_bytes": output.stderr.total,
            "truncated": truncated,
        });
        if truncated {
            if let Some(reference) = artifacts::store(
                self.artifacts.as_ref(),
                &call.run,
                ArtifactKind::Log,
                "text/plain",
                log(&argv, cwd.unwrap_or(""), &output),
            )
            .await
            {
                value["log"] = serde_json::to_value(reference).unwrap_or(Value::Null);
            }
        }
        Ok(ToolOutput::new(value))
    }
}
