//! `check` and `check.list`: run a named check profile and report evidence.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use reins_core::call::{CancelToken, ProgressSink};
use reins_core::tool::{Tool, ToolCall, ToolOutput};
use reins_protocol::common::{ArtifactKind, EffectClass, Evidence, IsolationLevel, ToolSpec};
use reins_protocol::ident::Name;
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::{json, Value};

use reins_protocol::common::ChangeKind;

use super::run::{log, program_in, working_dir};
use super::{artifact_schema, directory, required, spec, workspace};
use crate::artifacts::{self, ArtifactSink};
use crate::error;
use crate::exec::{Command, ExecError, Executor};
use crate::profiles::{self, CheckProfile, Detection, PassRule};

const TAIL: usize = 2000;

/// `check`: run one check profile (detected from the workspace or configured) and return its
/// outcome as evidence `{name, passed, summary, data}` with the exit code, duration, parsed
/// test counts and the ends of both output streams; the full log is an artifact when the host
/// stores artifacts.
///
/// Idempotent (running a check again is harmless). Declares `fs.read` and `exec` and requires
/// the `process` level by default. Build tools write caches and build output (`target/`,
/// `__pycache__`, `node_modules/.cache`); those are ignored files, so the workspace revision
/// stays the same. A check that changes files that count would make its own evidence stale.
#[derive(Clone)]
pub struct CheckTool {
    executor: Arc<Executor>,
    profiles: Vec<CheckProfile>,
    detect: Detection,
    isolation: IsolationLevel,
    effects: Vec<EffectClass>,
    artifacts: Option<Arc<dyn ArtifactSink>>,
    timeout: Duration,
}

impl std::fmt::Debug for CheckTool {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CheckTool")
            .field("profiles", &self.profiles)
            .field("detect", &self.detect)
            .field("isolation", &self.isolation)
            .finish_non_exhaustive()
    }
}

impl CheckTool {
    /// The tool with detection from the base revision ([`Detection::Base`]), no explicit
    /// profiles, the `process` level and a 10 min default timeout.
    pub fn new(executor: Arc<Executor>) -> Self {
        Self {
            executor,
            profiles: Vec::new(),
            detect: Detection::Base,
            isolation: IsolationLevel::Process,
            effects: vec![EffectClass::FsRead, EffectClass::Exec],
            artifacts: None,
            timeout: Duration::from_secs(600),
        }
    }

    /// The tool configured from options:
    /// `{"detect": "base"|"current"|"off"|bool, "profiles": [CheckProfile...],
    /// "isolation": "process"|"sandbox"|"none", "timeout_ms": n}` (`true` is `"base"`, `false`
    /// is `"off"`). Unknown members are refused.
    pub fn from_options(executor: Arc<Executor>, options: &Value) -> Result<Self, ErrorObject> {
        let mut tool = Self::new(executor);
        let Some(options) = options.as_object() else {
            return Err(error::config("check options must be an object"));
        };
        for (name, value) in options {
            match name.as_str() {
                "detect" => {
                    tool.detect = match value {
                        Value::Bool(true) => Detection::Base,
                        Value::Bool(false) => Detection::Off,
                        other => serde_json::from_value(other.clone()).map_err(|_| {
                            error::config(
                                "check option detect must be \"base\", \"current\", \"off\" or a boolean",
                            )
                        })?,
                    };
                }
                "profiles" => {
                    let profiles: Vec<CheckProfile> = serde_json::from_value(value.clone())
                        .map_err(|problem| {
                            error::config(format!("bad check profiles: {problem}"))
                        })?;
                    for profile in profiles {
                        tool = tool.profile(profile)?;
                    }
                }
                "isolation" => {
                    tool.isolation = serde_json::from_value(value.clone()).map_err(|problem| {
                        error::config(format!("bad check isolation: {problem}"))
                    })?;
                }
                "timeout_ms" => {
                    let ms = value.as_u64().filter(|ms| *ms > 0).ok_or_else(|| {
                        error::config("check option timeout_ms must be a positive integer")
                    })?;
                    tool.timeout = Duration::from_millis(ms);
                }
                other => return Err(error::config(format!("unknown check option {other:?}"))),
            }
        }
        Ok(tool)
    }

    /// Add an explicit profile (it replaces a detected profile of the same name).
    pub fn profile(mut self, profile: CheckProfile) -> Result<Self, ErrorObject> {
        profile.validate()?;
        self.profiles.retain(|known| known.name != profile.name);
        self.profiles.push(profile);
        Ok(self)
    }

    /// Turn detection from marker files on ([`Detection::Base`]) or off.
    #[must_use]
    pub fn detect(mut self, detect: bool) -> Self {
        self.detect = if detect {
            Detection::Base
        } else {
            Detection::Off
        };
        self
    }

    /// Where profiles are detected from.
    #[must_use]
    pub fn detection(mut self, detection: Detection) -> Self {
        self.detect = detection;
        self
    }

    /// The isolation level checks run with (`sandbox`: no network).
    #[must_use]
    pub fn isolation(mut self, isolation: IsolationLevel) -> Self {
        self.isolation = isolation;
        self
    }

    /// The effects the tool declares.
    #[must_use]
    pub fn effects(mut self, effects: Vec<EffectClass>) -> Self {
        self.effects = effects;
        self
    }

    /// The timeout of profiles that set none.
    #[must_use]
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Store full logs through `sink`.
    #[must_use]
    pub fn artifacts(mut self, sink: Arc<dyn ArtifactSink>) -> Self {
        self.artifacts = Some(sink);
        self
    }

    /// The profiles available for a workspace with these files (the files detection reads):
    /// detected (when on) and explicit, sorted by name.
    pub fn available(&self, files: &[String]) -> Vec<(CheckProfile, bool)> {
        let mut all: BTreeMap<String, (CheckProfile, bool)> = BTreeMap::new();
        if self.detect != Detection::Off {
            for profile in profiles::detect(files) {
                all.insert(profile.name.clone(), (profile, true));
            }
        }
        for profile in &self.profiles {
            all.insert(profile.name.clone(), (profile.clone(), false));
        }
        all.into_values().collect()
    }

    async fn profiles_of(&self, call: &ToolCall) -> Result<Vec<(CheckProfile, bool)>, ErrorObject> {
        let files = match self.detect {
            Detection::Off => Vec::new(),
            Detection::Current => workspace(call)?.list().await?,
            Detection::Base => base_files(call).await?,
        };
        Ok(self.available(&files))
    }
}

/// The files of the call's workspace at its base revision: the current files, less the ones
/// added since, plus the ones deleted or renamed away since.
async fn base_files(call: &ToolCall) -> Result<Vec<String>, ErrorObject> {
    let workspace = workspace(call)?;
    let mut files: std::collections::BTreeSet<String> =
        workspace.list().await?.into_iter().collect();
    let base = workspace.base_revision();
    if workspace.revision().await? != base {
        for change in workspace.diff(&base).await?.files {
            match change.change {
                ChangeKind::Added => {
                    files.remove(&change.path);
                }
                ChangeKind::Deleted => {
                    files.insert(change.path);
                }
                ChangeKind::Renamed => {
                    files.remove(&change.path);
                    if let Some(from) = change.from {
                        files.insert(from);
                    }
                }
                ChangeKind::Modified => {}
            }
        }
    }
    Ok(files.into_iter().collect())
}

fn summary(
    profile: &CheckProfile,
    passed: bool,
    code: Option<i32>,
    timed_out: bool,
    counts: Option<&Value>,
    duration: Duration,
) -> String {
    let outcome = if passed { "passed" } else { "failed" };
    let how = match (timed_out, code) {
        (true, _) => "timed out".to_owned(),
        (false, Some(code)) => format!("exit {code}"),
        (false, None) => "killed".to_owned(),
    };
    let counts = counts
        .and_then(Value::as_object)
        .map(|counts| {
            counts
                .iter()
                .map(|(key, value)| format!("{value} {key}"))
                .collect::<Vec<_>>()
                .join(", ")
        })
        .filter(|text| !text.is_empty())
        .map(|text| format!("; {text}"))
        .unwrap_or_default();
    format!(
        "{} {outcome} ({how}{counts}) in {:.1} s",
        profile.name,
        duration.as_secs_f64()
    )
}

#[async_trait]
impl Tool for CheckTool {
    /// The levels at which the executor contains the commands this tool runs.
    fn contained(&self) -> Option<Vec<IsolationLevel>> {
        self.executor.contained()
    }

    fn spec(&self) -> ToolSpec {
        spec(
            "check",
            "Run a named check (build, tests, lint, format) in the workspace and report \
             evidence: whether it passed, exit code, duration, test counts and the end of its \
             output. check.list names the available checks: detected from Cargo.toml, go.mod, \
             Python project files and package.json (e.g. cargo.test, go.vet, python.test, \
             npm.test, prefixed by the directory below the root) or configured by the host.",
            json!({
                "type": "object",
                "properties": {"name": {"type": "string", "minLength": 1}},
                "required": ["name"],
                "additionalProperties": false
            }),
            json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "passed": {"type": "boolean"},
                    "summary": {"type": "string"},
                    "argv": {"type": "array", "items": {"type": "string"}},
                    "cwd": {"type": "string"},
                    "exit_code": {"type": ["integer", "null"]},
                    "signal": {"type": ["integer", "null"]},
                    "timed_out": {"type": "boolean"},
                    "duration_ms": {"type": "integer", "minimum": 0},
                    "counts": {"type": "object"},
                    "stdout_tail": {"type": "string"},
                    "stderr_tail": {"type": "string"},
                    "log": artifact_schema()
                },
                "required": ["name", "passed", "summary", "argv", "cwd", "exit_code", "signal", "timed_out", "duration_ms", "stdout_tail", "stderr_tail"],
                "additionalProperties": false
            }),
            self.effects.clone(),
            true,
            Some(self.isolation),
        )
    }

    async fn invoke(
        &self,
        call: ToolCall,
        _progress: ProgressSink,
        cancel: CancelToken,
    ) -> Result<ToolOutput, ErrorObject> {
        let name = required(&call.args, "name")?;
        let available = self.profiles_of(&call).await?;
        let Some((profile, _)) = available.iter().find(|(profile, _)| profile.name == name) else {
            let names: Vec<&str> = available
                .iter()
                .map(|(profile, _)| profile.name.as_str())
                .collect();
            return Err(ErrorObject::new(
                ErrorCode::NotFound,
                format!(
                    "there is no check named {name:?}; available: {}",
                    if names.is_empty() {
                        "none".to_owned()
                    } else {
                        names.join(", ")
                    }
                ),
            )
            .with_data("check", name)
            .with_data("available", names));
        };
        let root = directory(&call)?;
        let dir = working_dir(&root, Some(&profile.cwd))?;
        let timeout = profile
            .timeout_ms
            .map_or(self.timeout, Duration::from_millis);
        let mut argv = profile.argv.clone();
        argv[0] = program_in(&root, &dir, &argv[0])?;
        let mut command = Command::new(argv, dir)
            .timeout(timeout)
            .isolation(self.isolation)
            .writable(vec![root.clone()])
            .env("NO_COLOR", "1");
        for (key, value) in &profile.env {
            command = command.env(key, value);
        }
        let output =
            self.executor
                .run(command, &cancel)
                .await
                .map_err(|problem| match problem {
                    ExecError::NotFound(program) => error::tool_failed(format!(
                        "the check {} cannot run: {program} is not installed",
                        profile.name
                    ))
                    .with_data("program", program),
                    other => other.into_tool_error("check"),
                })?;
        let stdout_text = output.stdout.text();
        let stderr_text = output.stderr.text();
        let passed = output.success()
            && match profile.pass {
                PassRule::ExitZero => true,
                PassRule::ExitZeroAndEmptyStdout => stdout_text.trim().is_empty(),
            };
        let counts = profiles::parse_counts(profile.counts, &stdout_text, &stderr_text);
        let summary = summary(
            profile,
            passed,
            output.code,
            output.timed_out,
            counts.as_ref(),
            output.duration,
        );
        let mut data = json!({
            "argv": profile.argv,
            "cwd": profile.cwd,
            "exit_code": output.code,
            "signal": output.signal,
            "timed_out": output.timed_out,
            "duration_ms": output.duration.as_millis() as u64,
            "stdout_tail": output.stdout.tail_text(TAIL),
            "stderr_tail": output.stderr.tail_text(TAIL),
        });
        if let Some(counts) = counts {
            data["counts"] = counts;
        }
        if let Some(reference) = artifacts::store(
            self.artifacts.as_ref(),
            &call.run,
            ArtifactKind::Log,
            "text/plain",
            log(&profile.argv, &profile.cwd, &output),
        )
        .await
        {
            data["log"] = serde_json::to_value(reference).unwrap_or(Value::Null);
        }
        let mut value = data.clone();
        value["name"] = json!(profile.name);
        value["passed"] = json!(passed);
        value["summary"] = json!(summary);
        let evidence = Evidence {
            name: Name::new(profile.name.as_str())
                .map_err(|problem| error::config(problem.to_string()))?,
            passed,
            summary: Some(summary),
            data: Some(data),
        };
        Ok(ToolOutput {
            value,
            evidence: vec![evidence],
        })
    }
}

/// `check.list`: the checks `check` can run in this workspace.
#[derive(Clone, Debug)]
pub struct CheckList {
    check: CheckTool,
}

impl CheckList {
    /// The listing of `check`'s profiles.
    pub fn new(check: CheckTool) -> Self {
        Self { check }
    }
}

#[async_trait]
impl Tool for CheckList {
    fn spec(&self) -> ToolSpec {
        spec(
            "check.list",
            "List the checks the check tool can run in this workspace, with their commands.",
            json!({"type": "object", "properties": {}, "additionalProperties": false}),
            json!({
                "type": "object",
                "properties": {
                    "checks": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "name": {"type": "string"},
                                "argv": {"type": "array", "items": {"type": "string"}},
                                "cwd": {"type": "string"},
                                "detected": {"type": "boolean"}
                            },
                            "required": ["name", "argv", "cwd", "detected"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["checks"],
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
        let checks: Vec<Value> = self
            .check
            .profiles_of(&call)
            .await?
            .into_iter()
            .map(|(profile, detected)| {
                json!({
                    "name": profile.name,
                    "argv": profile.argv,
                    "cwd": profile.cwd,
                    "detected": detected,
                })
            })
            .collect();
        Ok(ToolOutput::new(json!({"checks": checks})))
    }
}
