//! Verification presets and the mapping from evidence names to tool calls.
//!
//! A *check* is a tool call whose evidence decides whether an attempt succeeded. The loop runs
//! its checks after every attempt and finishes only when they all pass; the same names are the
//! engine's `verify.require`, so the gate sees passing evidence at exactly the candidate
//! revision. [`Repair::configure`](crate::Repair::configure) and the agents write both from one
//! list, so the loop's checks and the gate cannot disagree.
//!
//! An evidence name `n` maps to a call as follows:
//!
//! * `{tool: n, args: {}}` when a tool named `n` (other than `check`) is among the known tool
//!   specifications: the plan's `parity` tool returns evidence named `parity`;
//! * `{tool: "check", args: {"name": n}}` otherwise: a profile of the `check` tool of
//!   `reins-tools`, whose evidence carries the profile's name.
//!
//! The explicit form [`Check::Tool`] names the tool and its arguments. A check passes when the
//! call succeeds and its evidence named `evidence` has `passed` true.

use std::collections::BTreeMap;

use reins_protocol::common::{BoundEvidence, ToolSpec};
use reins_protocol::controller::ToolOutput;
use reins_protocol::ErrorObject;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::chat::{render_error, render_value, truncate};

/// The tool that runs check profiles (`reins-tools`).
pub const CHECK_TOOL: &str = "check";

/// The size cap of a check's `summary` (the evidence's summary is meant to be one line; a tool
/// may return anything).
pub const MAX_SUMMARY_BYTES: usize = 1024;

/// One entry of the `checks` option.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Check {
    /// An evidence name; the tool is found by the rule in the [module documentation](self).
    Evidence(String),
    /// The explicit form.
    Tool {
        /// The evidence name the call must return with `passed` true.
        evidence: String,
        /// The tool to call.
        tool: String,
        /// Its arguments; `None` is `{}`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        args: Option<Map<String, Value>>,
    },
}

impl Check {
    /// The evidence name.
    pub fn evidence(&self) -> &str {
        match self {
            Check::Evidence(name) => name,
            Check::Tool { evidence, .. } => evidence,
        }
    }

    /// The call this check makes, given the known tool specifications.
    pub fn resolve(&self, known: &BTreeMap<String, ToolSpec>) -> ResolvedCheck {
        match self {
            Check::Evidence(name) => {
                if name != CHECK_TOOL && known.contains_key(name) {
                    ResolvedCheck {
                        evidence: name.clone(),
                        tool: name.clone(),
                        args: Map::new(),
                    }
                } else {
                    let mut args = Map::new();
                    args.insert("name".into(), Value::String(name.clone()));
                    ResolvedCheck {
                        evidence: name.clone(),
                        tool: CHECK_TOOL.to_owned(),
                        args,
                    }
                }
            }
            Check::Tool {
                evidence,
                tool,
                args,
            } => ResolvedCheck {
                evidence: evidence.clone(),
                tool: tool.clone(),
                args: args.clone().unwrap_or_default(),
            },
        }
    }
}

impl From<&str> for Check {
    fn from(name: &str) -> Self {
        Check::Evidence(name.to_owned())
    }
}

impl From<String> for Check {
    fn from(name: String) -> Self {
        Check::Evidence(name)
    }
}

/// A check with its call: what the loop sends as a `tool` action.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedCheck {
    /// The evidence name.
    pub evidence: String,
    /// The tool.
    pub tool: String,
    /// The arguments.
    pub args: Map<String, Value>,
}

/// The outcome of one check, as the loop records it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckResult {
    /// The evidence name.
    pub name: String,
    /// Whether the evidence passed.
    pub passed: bool,
    /// One line for people: the evidence's summary (cut to [`MAX_SUMMARY_BYTES`]), or what went
    /// wrong.
    pub summary: String,
    /// The end of the check's output (or the error), bounded; empty for a passing check.
    #[serde(default)]
    pub output: String,
}

impl CheckResult {
    /// Judge a check from the `tool` event of its call. `max_output` bounds `output`.
    pub fn judge(
        check: &ResolvedCheck,
        result: &Result<ToolOutput, ErrorObject>,
        max_output: usize,
    ) -> Self {
        match result {
            Err(error) => CheckResult {
                name: check.evidence.clone(),
                passed: false,
                summary: format!("the check could not run: {}", error.code.as_str()),
                output: truncate(&render_error(error), max_output),
            },
            Ok(output) => {
                let evidence: Option<&BoundEvidence> = output
                    .evidence
                    .as_deref()
                    .unwrap_or(&[])
                    .iter()
                    .rev()
                    .find(|item| item.name.as_str() == check.evidence);
                match evidence {
                    None => CheckResult {
                        name: check.evidence.clone(),
                        passed: false,
                        summary: format!(
                            "{} returned no evidence named {}",
                            check.tool, check.evidence
                        ),
                        output: truncate(&render_value(&output.value), max_output),
                    },
                    Some(item) => {
                        let summary = match &item.summary {
                            Some(summary) => truncate(summary, MAX_SUMMARY_BYTES),
                            None => {
                                let outcome = if item.passed { "passed" } else { "failed" };
                                format!("{} {outcome}", check.evidence)
                            }
                        };
                        let output_text = if item.passed {
                            String::new()
                        } else {
                            truncate(&failure_text(&output.value, item), max_output)
                        };
                        CheckResult {
                            name: check.evidence.clone(),
                            passed: item.passed,
                            summary,
                            output: output_text,
                        }
                    }
                }
            }
        }
    }

    /// The member of the finish output: `{name, passed, summary}`.
    pub fn brief(&self) -> Value {
        json!({"name": self.name, "passed": self.passed, "summary": self.summary})
    }
}

/// What a failing check said: the ends of its standard output and error when the value (or the
/// evidence data) has them, as the `check` tool's value does; otherwise the evidence data or the
/// value, rendered.
fn failure_text(value: &Value, evidence: &BoundEvidence) -> String {
    let streams = |source: &Value| -> Option<String> {
        let stdout = source.get("stdout_tail").and_then(Value::as_str);
        let stderr = source.get("stderr_tail").and_then(Value::as_str);
        if stdout.is_none() && stderr.is_none() {
            return None;
        }
        let mut text = String::new();
        if let Some(code) = source.get("exit_code").filter(|code| !code.is_null()) {
            text.push_str(&format!("exit code: {code}\n"));
        }
        for (label, stream) in [("stdout", stdout), ("stderr", stderr)] {
            if let Some(stream) = stream.filter(|stream| !stream.trim().is_empty()) {
                text.push_str(&format!("{label}:\n{stream}"));
                if !stream.ends_with('\n') {
                    text.push('\n');
                }
            }
        }
        Some(text)
    };
    if let Some(text) = streams(value) {
        return text;
    }
    if let Some(data) = &evidence.data {
        if let Some(text) = streams(data) {
            return text;
        }
        return render_value(data);
    }
    render_value(value)
}

/// A verification preset: the checks of a loop, which are also the engine's `verify.require`.
///
/// Built with [`require`]; [`Repair::verify`](crate::Repair::verify) accepts it, and so do the
/// agents. `Verify::detected_tests` (feature `tools`) defers the choice to each task: the test
/// profiles that `reins-tools` detects in the task's repository.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Verify {
    checks: Vec<Check>,
    detected: bool,
}

/// The preset that requires evidence with these names (the plan's `coding.Require("parity")`).
pub fn require<I, S>(names: I) -> Verify
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    Verify {
        checks: names
            .into_iter()
            .map(|name| Check::Evidence(name.into()))
            .collect(),
        detected: false,
    }
}

impl Verify {
    /// A preset without checks.
    pub fn none() -> Self {
        Self::default()
    }

    /// Add a check.
    #[must_use]
    pub fn check(mut self, check: impl Into<Check>) -> Self {
        self.checks.push(check.into());
        self
    }

    /// Add a check in the explicit form.
    #[must_use]
    pub fn tool_check(mut self, evidence: &str, tool: &str, args: Map<String, Value>) -> Self {
        self.checks.push(Check::Tool {
            evidence: evidence.to_owned(),
            tool: tool.to_owned(),
            args: Some(args),
        });
        self
    }

    /// The checks.
    pub fn checks(&self) -> &[Check] {
        &self.checks
    }

    /// The evidence names, in order, without repetitions.
    pub fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        for check in &self.checks {
            if !names.iter().any(|name| name == check.evidence()) {
                names.push(check.evidence().to_owned());
            }
        }
        names
    }

    /// The preset without per-task detection: its fixed checks only.
    pub fn fixed(&self) -> Verify {
        Verify {
            checks: self.checks.clone(),
            detected: false,
        }
    }

    /// Whether the preset detects test profiles per task.
    pub fn is_detected(&self) -> bool {
        self.detected
    }

    /// The preset that, for each task, requires the `*.test` profiles `reins-tools` detects in
    /// the task's repository (`cargo.test`, `go.test`, `python.test`, `npm.test`, prefixed by the
    /// directory below the root), in addition to the checks added to it.
    #[cfg(feature = "tools")]
    pub fn detected_tests() -> Self {
        Self {
            checks: Vec::new(),
            detected: true,
        }
    }

    /// The preset with per-task detection of test profiles turned on (what
    /// [`Verify::detected_tests`] starts from).
    #[cfg(feature = "tools")]
    pub(crate) fn detecting(mut self) -> Self {
        self.detected = true;
        self
    }

    /// The preset for one repository: the checks of the preset plus, when it detects tests,
    /// the `*.test` profiles detected in `repo`. Detection reads the files a directory workspace
    /// over `repo` would count (ignore rules applied), the way the `check` tool reads them.
    #[cfg(feature = "tools")]
    pub fn for_repository(&self, repo: &std::path::Path) -> Result<Verify, ErrorObject> {
        let mut resolved = Verify {
            checks: self.checks.clone(),
            detected: false,
        };
        if self.detected {
            for name in crate::agent::detected_test_profiles(repo)? {
                if !resolved.names().contains(&name) {
                    resolved.checks.push(Check::Evidence(name));
                }
            }
        }
        Ok(resolved)
    }
}

#[cfg(test)]
mod tests {
    use reins_core::tool::{ScriptedTool, Tool};

    use super::*;

    #[test]
    fn names_map_to_tools_or_check_profiles() {
        let parity = ScriptedTool::new("parity", vec![], true).spec();
        let check = ScriptedTool::new("check", vec![], true).spec();
        let known: BTreeMap<String, ToolSpec> =
            [("parity".to_owned(), parity), ("check".to_owned(), check)].into();
        assert_eq!(
            Check::from("parity").resolve(&known),
            ResolvedCheck {
                evidence: "parity".into(),
                tool: "parity".into(),
                args: Map::new()
            }
        );
        let resolved = Check::from("python.test").resolve(&known);
        assert_eq!(resolved.tool, "check");
        assert_eq!(resolved.args["name"], "python.test");
        let resolved = Check::from("check").resolve(&known);
        assert_eq!(
            (resolved.tool.as_str(), &resolved.args["name"]),
            ("check", &json!("check"))
        );
        let preset = require(["a", "b", "a"]).check("c");
        assert_eq!(preset.names(), vec!["a", "b", "c"]);
    }
}
