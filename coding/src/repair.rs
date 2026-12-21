//! The default coding loop: `coding.repair`.
//!
//! [`RepairLoop`] is an ordinary [`Controller`]. Its whole state lives in the JSON controller
//! state, and every decision is a pure function of `(input, state, event)` and the options the
//! loop was built with: nothing is kept in memory between two `decide` calls, so a fresh process
//! (a new engine, a new controller instance) continues a run from the store, and a recorded run
//! replays decision for decision.
//!
//! # Input
//!
//! `{"task": string, "context"?: string, "paths"?: [string], "checks"?: [check]}` — what
//! `Task::controller_input()` produces. `context` is extra text from the host; `paths` are files
//! the loop reads (with `workspace.read`, when it is known) before the first model call and puts
//! into the first message; `checks` adds checks for this task (same form as the option), which is
//! how `CodingAgent` (feature `tools`) passes per-task checks (see
//! `docs/missing-primitives.md`).
//!
//! # Flow
//!
//! 1. **Start.** With `baseline`, run each check (one `tool` action per decision) and record the
//!    results; the model runs whether or not they pass.
//! 2. **Model turn.** Send a canonical `ChatRequest` to the role: `system`, the conversation,
//!    the specifications of the offered tools, `max_tokens` and `options`. Append the assistant
//!    message (text, then one `tool_use` per call, `raw` copied unchanged; see
//!    [`chat::assistant_message`](crate::chat::assistant_message) for empty replies and empty or
//!    repeated call identifiers).
//! 3. **Tool calls**, one per decision, in order. A call to a tool that is not offered is
//!    answered locally with an error `tool_result` and dispatches nothing. Tool errors become
//!    `tool_result`s with `is_error`. After the last call one user message carries every result.
//! 4. **End of attempt** when the model ends its turn without tool calls, at `max_turns`, or
//!    when the conversation passes `max_history_bytes`: run the checks. All pass: `finish`.
//!    Some fail and repairs remain: a repair attempt starts with the failing output. Otherwise
//!    `fail` with `blocked`. A check whose tool cannot run it at all (`not_found`,
//!    `validation_failed`, `isolation_unavailable`) stops the loop at once with `blocked` and
//!    `data.reason` `check_unavailable`. Without checks the loop finishes when the model ends its turn; an
//!    attempt that ended otherwise (`max_turns`, `max_tokens`, the history cap) fails with
//!    `blocked` and `data.reason` `max_turns`, `max_tokens` or `history`: nothing says the
//!    work is done.
//! 5. **Other endings.** `refusal` fails with `blocked` (`data.reason` `refusal`); `max_tokens`
//!    without tool calls asks the model to continue, twice per attempt at most; a model error
//!    fails the run with that error; a `finish` rejected by the verification gate (capability
//!    `verify`) runs the missing checks once and finishes again, and fails with
//!    `verification_failed` if the gate still rejects it.
//! 6. **Denials.** Every `denied` tool error counts; at `max_denials` the loop fails with
//!    `blocked` and `data.reason` `denied`.
//!
//! # Context management
//!
//! The conversation is append-only: earlier messages are never rewritten (providers check that
//! the history is unchanged, for signed reasoning blocks and prompt caching). Each tool result is
//! truncated once, when it enters the history. When the conversation passes
//! `max_history_bytes` the attempt ends, and a repair attempt then starts a fresh conversation
//! from a recap: the task, the current diff (`workspace.diff`, when known) and the failing check
//! output. The first message of a conversation (and a recap) takes at most half of
//! `max_history_bytes` ([`opening_budget`]), so the model always has room to work, and repository
//! text in it cannot open or close the message's tags ([`crate::chat::neutralize_tags`]). The
//! state therefore stays bounded by about the history cap plus one turn: a reply
//! larger than the cap by itself is cut (its text to `max_tool_result_bytes`, its calls not
//! run, its `raw` not kept) and ends the attempt; a turn with more calls than fit stops
//! dispatching at the cap; the summary, read and diff errors, check summaries
//! ([`MAX_SUMMARY_BYTES`](crate::checks::MAX_SUMMARY_BYTES)) and denial causes
//! ([`MAX_CAUSE_BYTES`]) are bounded.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use reins_core::agent::AgentConfig;
use reins_core::controller::{Controller, DecideCall, Decision};
use reins_core::error::errors;
use reins_protocol::capability::{Capability, CapabilitySet};
use reins_protocol::common::ToolSpec;
use reins_protocol::controller::{Action, ControllerEvent, ToolOutput};
use reins_protocol::model::{ChatTool, StopReason};
use reins_protocol::{ErrorCode, ErrorObject, Name};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::chat::{
    assistant_message, bounded_error, chat_tool, escape_attribute, json_size, list_size,
    neutralize_tags, parse_output, render_error, render_tool_output, render_value, text_block,
    to_json, tool_result, truncate, user_message, ProposedCall, MESSAGE_TAGS,
};
use crate::checks::{Check, CheckResult, ResolvedCheck, Verify, CHECK_TOOL};
use crate::options::{RepairOptions, Schema};
use crate::prompts;

/// The built-in name under which [`register`](fn@crate::register) offers the loop.
pub const REPAIR: &str = "coding.repair";

/// The tools offered to the model by default, as far as their specifications are known.
pub const DEFAULT_TOOLS: [&str; 6] = [
    "workspace.read",
    "workspace.list",
    "workspace.search",
    "workspace.apply_patch",
    "check",
    "check.list",
];

/// How often per attempt the model is asked to continue after it hit `max_tokens`.
pub const MAX_CONTINUATIONS: u64 = 2;

/// At most this many `paths` of the input are read before the first model call.
pub const MAX_READS: usize = 20;

/// The size cap of a tool result that arrives when the conversation is already over
/// `max_history_bytes` (the attempt ends after this turn; the cap keeps the state bounded).
pub const OVERFLOW_RESULT_BYTES: usize = 512;

/// The size cap of the message and the data of an error from a tool or a host that the loop
/// passes on in its own error (`data.cause`).
pub const MAX_CAUSE_BYTES: usize = 2048;

/// The smallest share of the opening message a file or a check's output is cut to when the
/// opening message must shrink to fit its part of `max_history_bytes` (see
/// [`opening_budget`]).
pub const MIN_PART_BYTES: usize = 256;

/// The size the first message of a conversation (the task, the files of `paths`, the failing
/// baseline output) and a recap may have: half of `max_history_bytes`, so that the model's turns
/// have room before the conversation reaches its cap. Larger openings are cut, each file and
/// each check output to an equal share and the whole text as a last resort, with the usual
/// marker.
pub fn opening_budget(max_history_bytes: u64) -> usize {
    usize::try_from(max_history_bytes / 2).unwrap_or(usize::MAX)
}

/// The share of an opening message each of `parts` variable pieces may take, once `fixed`
/// bytes (the task and the text around the pieces) are accounted for.
pub(crate) fn part_share(budget: usize, fixed: usize, parts: usize) -> usize {
    if parts == 0 {
        return budget;
    }
    (budget.saturating_sub(fixed) / parts).max(MIN_PART_BYTES)
}

/// The message that asks the model to continue after `max_tokens`.
pub const CONTINUE: &str =
    "Your reply was cut off at the output limit. Continue exactly where you stopped.";

pub(crate) const READ_TOOL: &str = "workspace.read";
pub(crate) const DIFF_TOOL: &str = "workspace.diff";

/// Builds the default coding loop (the plan's `coding.Repair(coding.MaxRepairs(2))`).
///
/// ```
/// use reins_coding::Repair;
/// use reins_core::tool::{ScriptedTool, Tool};
///
/// let check = ScriptedTool::new("check", vec![], true);
/// let controller = Repair::new()
///     .max_repairs(2)
///     .require(["python.test"])
///     .tools(&[check.spec()])
///     .build()
///     .unwrap();
/// # let _ = controller;
/// ```
#[derive(Clone, Debug, Default)]
pub struct Repair {
    options: RepairOptions,
    specs: BTreeMap<String, ToolSpec>,
    detect: bool,
}

impl Repair {
    /// The loop with default options: role `coder`, no checks, no known tools.
    pub fn new() -> Self {
        Self::default()
    }

    /// The loop from JSON options (`repair-options.schema.json`; `None` is `{}`). Bad options
    /// are `validation_failed` with `data.stage` `config`.
    pub fn from_options(options: Option<&Map<String, Value>>) -> Result<Self, ErrorObject> {
        Ok(Self::with_options(RepairOptions::from_json(options)?))
    }

    /// The loop with typed options.
    pub fn with_options(options: RepairOptions) -> Self {
        Self {
            options,
            specs: BTreeMap::new(),
            detect: false,
        }
    }

    /// The model role (option `model`).
    #[must_use]
    pub fn model(mut self, role: impl Into<String>) -> Self {
        self.options.model = role.into();
        self
    }

    /// Replace the default system prompt (option `system`).
    #[must_use]
    pub fn system(mut self, prompt: impl Into<String>) -> Self {
        self.options.system = Some(prompt.into());
        self
    }

    /// Text appended to the system prompt (option `instructions`).
    #[must_use]
    pub fn instructions(mut self, text: impl Into<String>) -> Self {
        self.options.instructions = Some(text.into());
        self
    }

    /// The tools offered to the model (option `tools`); each needs a known specification.
    #[must_use]
    pub fn offer<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.options.tools = Some(names.into_iter().map(Into::into).collect());
        self
    }

    /// Make tool specifications known: the tools of the run, from `Tool::spec()`. The protocol
    /// gives a controller no way to learn them (see `docs/missing-primitives.md`), and the model
    /// request needs their descriptions and input schemas.
    #[must_use]
    pub fn tools(mut self, specs: &[ToolSpec]) -> Self {
        for spec in specs {
            self.specs
                .insert(spec.name.as_str().to_owned(), spec.clone());
        }
        self
    }

    /// Add checks by evidence name (they are also the engine's `verify.require` when the loop is
    /// configured into an agent).
    #[must_use]
    pub fn require<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        for name in names {
            self = self.check(Check::Evidence(name.into()));
        }
        self
    }

    /// Add the checks of a verification preset.
    #[must_use]
    pub fn verify(mut self, preset: Verify) -> Self {
        self.detect |= preset.is_detected();
        for check in preset.checks() {
            self = self.check(check.clone());
        }
        self
    }

    /// Add one check; a check with the evidence name of an earlier one is ignored.
    #[must_use]
    pub fn check(mut self, check: impl Into<Check>) -> Self {
        let check = check.into();
        if !self
            .options
            .checks
            .iter()
            .any(|known| known.evidence() == check.evidence())
        {
            self.options.checks.push(check);
        }
        self
    }

    /// Run the checks before the first model call (option `baseline`).
    #[must_use]
    pub fn baseline(mut self, on: bool) -> Self {
        self.options.baseline = Some(on);
        self
    }

    /// Repair attempts after the first (option `max_repairs`).
    #[must_use]
    pub fn max_repairs(mut self, repairs: u64) -> Self {
        self.options.max_repairs = repairs;
        self
    }

    /// Model turns per attempt (option `max_turns`).
    #[must_use]
    pub fn max_turns(mut self, turns: u64) -> Self {
        self.options.max_turns = turns;
        self
    }

    /// Size cap of one tool result in the history (option `max_tool_result_bytes`).
    #[must_use]
    pub fn max_tool_result_bytes(mut self, bytes: u64) -> Self {
        self.options.max_tool_result_bytes = bytes;
        self
    }

    /// Size cap of the conversation (option `max_history_bytes`).
    #[must_use]
    pub fn max_history_bytes(mut self, bytes: u64) -> Self {
        self.options.max_history_bytes = bytes;
        self
    }

    /// `max_tokens` of every model call (option `max_tokens`).
    #[must_use]
    pub fn max_tokens(mut self, tokens: u64) -> Self {
        self.options.max_tokens = tokens;
        self
    }

    /// Provider options of every chat request (option `model_options`), for example
    /// `{"anthropic": {"output_config": {"effort": "high"}}}`.
    #[must_use]
    pub fn model_options(mut self, options: Map<String, Value>) -> Self {
        self.options.model_options = Some(options);
        self
    }

    /// Denied tool calls before the loop gives up (option `max_denials`).
    #[must_use]
    pub fn max_denials(mut self, denials: u64) -> Self {
        self.options.max_denials = denials;
        self
    }

    /// The options.
    pub fn options(&self) -> &RepairOptions {
        &self.options
    }

    /// The known tool specifications.
    pub fn specs(&self) -> Vec<ToolSpec> {
        self.specs.values().cloned().collect()
    }

    /// The gate's evidence names (`verify.require`) whose evidence a known tool produces (by the
    /// rule of [`checks`](crate::checks)) become checks of the loop, after its own.
    #[must_use]
    pub fn gate<'a, I>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = &'a str>,
    {
        for name in names {
            let check = Check::Evidence(name.to_owned());
            if self.specs.contains_key(&check.resolve(&self.specs).tool) {
                self = self.check(check);
            }
        }
        self
    }

    /// The evidence names of the configured checks: what `verify.require` must hold.
    pub fn evidence_names(&self) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        for check in &self.options.checks {
            if !names.iter().any(|name| name == check.evidence()) {
                names.push(check.evidence().to_owned());
            }
        }
        names
    }

    /// Whether a preset given to [`verify`](Self::verify) detects tests per task, and forget
    /// it: the agent moves such a preset to its own level, where the task's repository is known.
    #[cfg_attr(not(feature = "tools"), allow(dead_code))]
    pub(crate) fn take_detection(&mut self) -> bool {
        std::mem::take(&mut self.detect)
    }

    /// Build the controller as its concrete type. Fails with `validation_failed` (stage
    /// `config`) when the options are out of range, an offered tool or the tool of a check has
    /// no known specification, or the preset detects tests per task (that needs a repository:
    /// give the preset to `CodingAgentBuilder::verify` (feature `tools`), or resolve it with
    /// `Verify::for_repository` first).
    pub fn build_loop(&self) -> Result<RepairLoop, ErrorObject> {
        // The member's pointer is in data.path (an engine keeps it, relative to the run
        // configuration) and in the message too, which then reads on its own: many reasons
        // (a name that is not valid, say) do not name the option.
        let config = |path: &str, reason: String| {
            let reason = if path.is_empty() {
                reason
            } else {
                format!("option {path}: {reason}")
            };
            errors::validation_failed_at("config", path, reason)
        };
        Schema::RepairOptions.validate(&Value::Object(self.options.to_json()), "config")?;
        if self.detect {
            return Err(config(
                "/checks",
                "a preset that detects tests per task needs the task's repository: give it to \
                 CodingAgentBuilder::verify (which CodingAgentBuilder::repair also does), or \
                 resolve it with Verify::for_repository first"
                    .into(),
            ));
        }
        let role = Name::new(self.options.model.as_str())
            .map_err(|error| config("/model", error.to_string()))?;
        let offered: Vec<String> = match &self.options.tools {
            Some(names) => {
                for (index, name) in names.iter().enumerate() {
                    if !self.specs.contains_key(name) {
                        return Err(config(
                            &format!("/tools/{index}"),
                            format!("the tool {name} is offered but its specification is not known; pass it with tools()"),
                        ));
                    }
                }
                names.clone()
            }
            None => DEFAULT_TOOLS
                .iter()
                .filter(|name| self.specs.contains_key(**name))
                .map(|name| (*name).to_owned())
                .collect(),
        };
        let mut checks: Vec<ResolvedCheck> = Vec::new();
        for (index, check) in self.options.checks.iter().enumerate() {
            let resolved = check.resolve(&self.specs);
            // One check per evidence name, the first (as Repair::check does): a repeated name
            // would run the same check twice per sweep.
            if checks
                .iter()
                .any(|known| known.evidence == resolved.evidence)
            {
                continue;
            }
            if !self.specs.contains_key(&resolved.tool) {
                return Err(config(
                    &format!("/checks/{index}"),
                    format!(
                        "the check {} calls the tool {}, whose specification is not known",
                        resolved.evidence, resolved.tool
                    ),
                ));
            }
            checks.push(resolved);
        }
        let tools: Vec<ChatTool> = offered
            .iter()
            .filter_map(|name| self.specs.get(name))
            .map(chat_tool)
            .collect();
        let system = prompts::compose(
            prompts::repair(&offered),
            self.options.system.as_deref(),
            self.options.instructions.as_deref(),
        );
        Ok(RepairLoop {
            options: self.options.clone(),
            role,
            system,
            offered,
            tools,
            known: self.specs.clone(),
            checks,
        })
    }

    /// Build the controller.
    pub fn build(&self) -> Result<Arc<dyn Controller>, ErrorObject> {
        Ok(Arc::new(self.build_loop()?))
    }

    /// Write the loop into an agent configuration: the controller, and the checks and `verify`
    /// synchronized in both directions, so the loop's checks and the engine's gate cannot
    /// disagree: every name already in `config.verify` whose evidence a known tool produces (by
    /// the rule of [`checks`](crate::checks)) becomes a check of the loop, after the loop's own;
    /// then every check's evidence name joins `config.verify`. A name of `config.verify` that no
    /// known tool produces stays a requirement of the gate only. When no specifications were
    /// given, those of `config.tools` are used; every offered tool and every check's tool must be
    /// among `config.tools`.
    ///
    /// Each run builds its own loop (revision 1.4): the loop's options become the agent's
    /// `controller_options`, and `controller_factory` builds the loop from a run's options (these,
    /// or those [`Agent::start_with`](reins_core::agent::Agent::start_with) passes) over the
    /// run's tools, with [`register::repair_run_factory`](crate::register::repair_run_factory).
    pub fn configure(&self, config: &mut AgentConfig) -> Result<(), ErrorObject> {
        let available: BTreeSet<String> = config
            .tools
            .iter()
            .map(|tool| tool.spec().name.as_str().to_owned())
            .collect();
        let mut repair = if self.specs.is_empty() {
            let specs: Vec<ToolSpec> = config.tools.iter().map(|tool| tool.spec()).collect();
            self.clone().tools(&specs)
        } else {
            self.clone()
        };
        // The gate's names the loop can produce become its checks (the plan's
        // `Verify: coding.Require("parity")` written as an agent-level member).
        repair = repair.gate(config.verify.iter().map(String::as_str));
        let controller = repair.build_loop()?;
        for name in controller
            .offered
            .iter()
            .chain(controller.checks.iter().map(|check| &check.tool))
        {
            if !available.contains(name) {
                return Err(errors::validation_failed(
                    "config",
                    format!("the loop uses the tool {name}, which the agent configuration does not have"),
                ));
            }
        }
        let options = controller.options.to_json();
        config.controller = Arc::new(controller);
        config.controller_factory =
            Some(crate::register::repair_run_factory(Some(options.clone())));
        config.controller_options = Some(options);
        for name in repair.evidence_names() {
            if !config.verify.contains(&name) {
                config.verify.push(name);
            }
        }
        Ok(())
    }
}

/// The default coding loop, built by [`Repair`]. See the [module documentation](self).
#[derive(Clone, Debug)]
pub struct RepairLoop {
    options: RepairOptions,
    role: Name,
    system: String,
    offered: Vec<String>,
    tools: Vec<ChatTool>,
    known: BTreeMap<String, ToolSpec>,
    checks: Vec<ResolvedCheck>,
}

impl RepairLoop {
    /// The options it was built with.
    pub fn options(&self) -> &RepairOptions {
        &self.options
    }

    /// The system prompt it sends.
    pub fn system(&self) -> &str {
        &self.system
    }

    /// The names of the tools offered to the model.
    pub fn offered(&self) -> &[String] {
        &self.offered
    }

    /// The configured checks with their calls.
    pub fn checks(&self) -> &[ResolvedCheck] {
        &self.checks
    }

    /// Decide: the pure decision function of the loop.
    pub fn decide_now(&self, call: &DecideCall) -> Result<Decision, ErrorObject> {
        let state: State =
            serde_json::from_value(Value::Object(call.state.clone())).map_err(|error| {
                errors::internal(format!(
                    "the state is not a state of the coding loop: {error}"
                ))
            })?;
        let input = match TaskInput::parse(&call.input, &self.known) {
            Ok(input) => input,
            Err(error) => return Ok(Decision::new(call.state.clone(), Action::fail(error))),
        };
        let mut step = Step {
            lp: self,
            input: &input,
            st: state,
        };
        let action = step.on_event(&call.event)?;
        let state = match to_json(&step.st) {
            Value::Object(members) => members,
            _ => return Err(errors::internal("the loop state did not serialize")),
        };
        Ok(Decision::new(state, action))
    }

    fn request(&self, messages: &[Value]) -> Map<String, Value> {
        let mut request = Map::new();
        if !self.system.is_empty() {
            request.insert("system".into(), Value::String(self.system.clone()));
        }
        request.insert("messages".into(), Value::Array(messages.to_vec()));
        if !self.tools.is_empty() {
            request.insert("tools".into(), to_json(&self.tools));
        }
        request.insert("max_tokens".into(), json!(self.options.max_tokens));
        if let Some(options) = &self.options.model_options {
            request.insert("options".into(), Value::Object(options.clone()));
        }
        request
    }
}

#[async_trait]
impl Controller for RepairLoop {
    async fn decide(&self, call: DecideCall) -> Result<Decision, ErrorObject> {
        self.decide_now(&call)
    }

    /// The base set and `verify`: a `finish` the gate rejects comes back as an event.
    fn capabilities(&self) -> CapabilitySet {
        CapabilitySet::base().with(Capability::Verify)
    }
}

// ---------------------------------------------------------------------------------------------
// Input and state

/// The controller input.
pub(crate) struct TaskInput {
    pub(crate) task: String,
    pub(crate) context: Option<String>,
    pub(crate) paths: Vec<String>,
    pub(crate) checks: Vec<ResolvedCheck>,
}

impl TaskInput {
    pub(crate) fn parse(
        input: &Value,
        known: &BTreeMap<String, ToolSpec>,
    ) -> Result<Self, ErrorObject> {
        let bad = |path: &str, reason: &str| errors::validation_failed_at("input", path, reason);
        let object = input
            .as_object()
            .ok_or_else(|| bad("", "the input must be an object with a member task"))?;
        let task = object
            .get("task")
            .and_then(Value::as_str)
            .ok_or_else(|| bad("/task", "the input needs a member task, a string"))?
            .to_owned();
        let context = match object.get("context") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) => Some(text.clone()),
            Some(_) => return Err(bad("/context", "context must be a string")),
        };
        let paths = match object.get("paths") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(items)) => items
                .iter()
                .map(|item| {
                    item.as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| bad("/paths", "paths must be an array of strings"))
                })
                .collect::<Result<_, _>>()?,
            Some(_) => return Err(bad("/paths", "paths must be an array of strings")),
        };
        let checks = match object.get("checks") {
            None | Some(Value::Null) => Vec::new(),
            Some(value) => {
                let checks: Vec<Check> = serde_json::from_value(value.clone()).map_err(|_| {
                    bad(
                        "/checks",
                        "checks must be an array of names or {evidence, tool, args} objects",
                    )
                })?;
                let mut resolved = Vec::new();
                for (index, check) in checks.iter().enumerate() {
                    let call = check.resolve(known);
                    if !Name::is_valid(&call.evidence) || !Name::is_valid(&call.tool) {
                        return Err(bad(
                            &format!("/checks/{index}"),
                            "a check needs valid evidence and tool names",
                        ));
                    }
                    if !known.contains_key(&call.tool) {
                        return Err(errors::validation_failed_at(
                            "input",
                            &format!("/checks/{index}"),
                            format!(
                                "the check {} calls the tool {}, whose specification is not known",
                                call.evidence, call.tool
                            ),
                        ));
                    }
                    resolved.push(call);
                }
                resolved
            }
        };
        Ok(Self {
            task,
            context,
            paths,
            checks,
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    #[default]
    Start,
    Check,
    Read,
    Model,
    Tool,
    Diff,
    Finish,
}

impl Phase {
    fn as_str(self) -> &'static str {
        match self {
            Phase::Start => "start",
            Phase::Check => "check",
            Phase::Read => "read",
            Phase::Model => "model",
            Phase::Tool => "tool",
            Phase::Diff => "diff",
            Phase::Finish => "finish",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Purpose {
    Baseline,
    Attempt,
    Verify,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Sweep {
    purpose: Purpose,
    checks: Vec<ResolvedCheck>,
    results: Vec<CheckResult>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct FileText {
    path: String,
    text: String,
}

/// The controller state, as it is stored between decisions.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct State {
    /// What the loop waits for.
    phase: Phase,
    /// The attempt, from 1.
    attempt: u64,
    /// Model turns in this attempt.
    turn: u64,
    /// Model turns in all attempts.
    turns: u64,
    /// Continuations after `max_tokens` in this attempt.
    continues: u64,
    /// Denied tool calls so far.
    denials: u64,
    /// The conversation (canonical messages as JSON).
    messages: Vec<Value>,
    /// Content blocks of the next user message.
    outbox: Vec<Value>,
    /// Proposed calls still to answer; the first is in flight in phase `tool`.
    calls: Vec<ProposedCall>,
    /// A check sweep in progress.
    #[serde(skip_serializing_if = "Option::is_none")]
    sweep: Option<Sweep>,
    /// Paths still to read before the first model call; the first is in flight in phase `read`.
    reads: Vec<String>,
    /// Files read for the first message.
    files: Vec<FileText>,
    /// Results of the baseline sweep, for the first message.
    baseline: Vec<CheckResult>,
    /// The failing checks of the last sweep.
    failing: Vec<CheckResult>,
    /// The checks of the last `finish`.
    passed: Vec<CheckResult>,
    /// The model's last text.
    summary: String,
    /// Why the current attempt ended.
    #[serde(skip_serializing_if = "Option::is_none")]
    ended: Option<String>,
    /// Whether the missing checks of a rejected `finish` were run already.
    verified: bool,
    /// Evidence names the verification gate asked for that no configured check produces.
    learned: Vec<String>,
}

// ---------------------------------------------------------------------------------------------
// The state machine

struct Step<'a> {
    lp: &'a RepairLoop,
    input: &'a TaskInput,
    st: State,
}

fn tool_action(name: &str, args: Map<String, Value>) -> Result<Action, ErrorObject> {
    let name = Name::new(name)
        .map_err(|error| errors::internal(format!("the loop built a bad tool name: {error}")))?;
    Ok(Action::tool(name, args))
}

fn args(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(members) => members,
        _ => Map::new(),
    }
}

pub(crate) fn blocked(message: impl Into<String>, reason: &str) -> ErrorObject {
    ErrorObject::new(ErrorCode::Blocked, message).with_data("reason", reason)
}

pub(crate) fn mismatch(expected: &str, got: &Name) -> ErrorObject {
    errors::internal(format!(
        "the loop waits for the outcome of {expected}, not of {got}"
    ))
}

/// The checks as text for the model, each output cut to `max_output` bytes. Summaries and
/// output come from the checked code (test output): the message's tags in them are
/// neutralized ([`neutralize_tags`]).
pub(crate) fn checks_text(results: &[CheckResult], max_output: usize) -> String {
    let mut text = String::new();
    for result in results {
        let state = if result.passed { "passed" } else { "failed" };
        text.push_str(&format!(
            "<check name=\"{}\" result=\"{state}\">\n{}\n",
            escape_attribute(&result.name),
            neutralize_tags(&result.summary, &MESSAGE_TAGS)
        ));
        if !result.output.is_empty() {
            let output = neutralize_tags(&truncate(&result.output, max_output), &MESSAGE_TAGS);
            text.push_str(&output);
            if !output.ends_with('\n') {
                text.push('\n');
            }
        }
        text.push_str("</check>\n");
    }
    text
}

/// A file of the opening message: its text cut to `max_bytes`, the message's tags in it
/// neutralized and its path escaped.
pub(crate) fn file_section(path: &str, text: &str, max_bytes: usize) -> String {
    let text = neutralize_tags(&truncate(text, max_bytes), &MESSAGE_TAGS);
    let mut section = format!("<file path=\"{}\">\n{text}", escape_attribute(path));
    if !text.ends_with('\n') {
        section.push('\n');
    }
    section.push_str("</file>\n");
    section
}

impl Step<'_> {
    fn on_event(&mut self, event: &ControllerEvent) -> Result<Action, ErrorObject> {
        match (self.st.phase, event) {
            (Phase::Start, ControllerEvent::Start) => self.start(),
            (Phase::Check, ControllerEvent::Tool { name, result }) => self.on_check(name, result),
            (Phase::Read, ControllerEvent::Tool { name, result }) => self.on_read(name, result),
            (Phase::Model, ControllerEvent::Model { result, .. }) => self.on_model(result),
            (Phase::Tool, ControllerEvent::Tool { name, result }) => self.on_tool(name, result),
            (Phase::Diff, ControllerEvent::Tool { name, result }) => self.on_diff(name, result),
            (Phase::Finish, ControllerEvent::Finish { error }) => self.on_rejected(error),
            (phase, event) => Err(errors::internal(format!(
                "the coding loop has no rule for a {} event in phase {}",
                event.event_type(),
                phase.as_str()
            ))),
        }
    }

    fn max_result(&self) -> usize {
        usize::try_from(self.lp.options.max_tool_result_bytes).unwrap_or(usize::MAX)
    }

    fn max_history(&self) -> usize {
        usize::try_from(self.lp.options.max_history_bytes).unwrap_or(usize::MAX)
    }

    fn total_attempts(&self) -> u64 {
        1 + self.lp.options.max_repairs
    }

    /// The size the conversation has once the outbox is sent.
    fn pending_size(&self) -> usize {
        let mut size = list_size(&self.st.messages);
        if !self.st.outbox.is_empty() {
            size += 1 + json_size(&user_message(self.st.outbox.clone()));
        }
        size
    }

    /// The configured checks, then those of the input, then those the gate asked for.
    fn all_checks(&self) -> Vec<ResolvedCheck> {
        let mut checks = self.lp.checks.clone();
        for check in &self.input.checks {
            if !checks.iter().any(|known| known.evidence == check.evidence) {
                checks.push(check.clone());
            }
        }
        for name in &self.st.learned {
            if !checks.iter().any(|known| known.evidence == *name) {
                checks.push(Check::Evidence(name.clone()).resolve(&self.lp.known));
            }
        }
        checks
    }

    fn fail(&mut self, error: ErrorObject) -> Result<Action, ErrorObject> {
        self.st.phase = Phase::Finish;
        Ok(Action::fail(error))
    }

    /// Count a denial; the action that ends the run when the limit is reached.
    fn note_denial(&mut self, tool: &str, error: &ErrorObject) -> Option<Action> {
        if error.code != ErrorCode::Denied {
            return None;
        }
        self.st.denials += 1;
        if self.st.denials < self.lp.options.max_denials {
            return None;
        }
        self.st.phase = Phase::Finish;
        let denials = self.st.denials;
        Some(Action::fail(
            blocked(
                format!("{denials} tool calls were denied; the loop stops"),
                "denied",
            )
            .with_data("denials", denials)
            .with_data("tool", tool)
            .with_cause(&bounded_error(error, MAX_CAUSE_BYTES)),
        ))
    }

    fn start(&mut self) -> Result<Action, ErrorObject> {
        self.st.attempt = 1;
        let checks = self.all_checks();
        if self.lp.options.baseline.unwrap_or(true) && !checks.is_empty() {
            return self.begin_sweep(Purpose::Baseline, checks);
        }
        self.begin_reads()
    }

    fn begin_sweep(
        &mut self,
        purpose: Purpose,
        checks: Vec<ResolvedCheck>,
    ) -> Result<Action, ErrorObject> {
        let Some(first) = checks.first().cloned() else {
            return Err(errors::internal("a sweep needs at least one check"));
        };
        self.st.sweep = Some(Sweep {
            purpose,
            checks,
            results: Vec::new(),
        });
        self.st.phase = Phase::Check;
        tool_action(&first.tool, first.args)
    }

    fn on_check(
        &mut self,
        name: &Name,
        result: &Result<ToolOutput, ErrorObject>,
    ) -> Result<Action, ErrorObject> {
        let max_output = self.max_result();
        let sweep = self
            .st
            .sweep
            .as_mut()
            .ok_or_else(|| errors::internal("no check sweep is in progress"))?;
        let check = sweep
            .checks
            .get(sweep.results.len())
            .cloned()
            .ok_or_else(|| errors::internal("the check sweep is complete"))?;
        if name.as_str() != check.tool {
            return Err(mismatch(&check.tool, name));
        }
        sweep
            .results
            .push(CheckResult::judge(&check, result, max_output));
        let next = sweep.checks.get(sweep.results.len()).cloned();
        if let Err(error) = result {
            if let Some(action) = self.note_denial(&check.tool, error) {
                return Ok(action);
            }
            if unavailable(error) {
                return self.fail(self.check_unavailable(&check, error));
            }
        }
        if let Some(next) = next {
            return tool_action(&next.tool, next.args);
        }
        let Some(sweep) = self.st.sweep.take() else {
            return Err(errors::internal("no check sweep is in progress"));
        };
        match sweep.purpose {
            Purpose::Baseline => {
                self.st.baseline = sweep.results;
                self.begin_reads()
            }
            Purpose::Attempt => {
                if sweep.results.iter().all(|result| result.passed) {
                    self.finish(sweep.results)
                } else {
                    self.after_failed_attempt(sweep.results)
                }
            }
            Purpose::Verify => {
                if sweep.results.iter().all(|result| result.passed) {
                    let mut merged = self.st.passed.clone();
                    for result in sweep.results {
                        match merged.iter_mut().find(|known| known.name == result.name) {
                            Some(known) => *known = result,
                            None => merged.push(result),
                        }
                    }
                    self.finish(merged)
                } else {
                    self.after_failed_attempt(sweep.results)
                }
            }
        }
    }

    /// The failure of a check that cannot run at all (see [`unavailable`]): no repair can fix
    /// it, so the loop stops at once instead of spending its attempts.
    fn check_unavailable(&self, check: &ResolvedCheck, error: &ErrorObject) -> ErrorObject {
        let mut message = format!(
            "the check {} cannot run: the tool {} failed with {}",
            check.evidence,
            check.tool,
            error.code.as_str()
        );
        if check.tool == CHECK_TOOL && !self.lp.known.contains_key(&check.evidence) {
            message.push_str(&format!(
                "; the evidence name {} maps to the tool check because the loop knows no tool of \
                 that name (a tool a run gets from a resolver is known only to a loop built with \
                 its specification: see register::builtin)",
                check.evidence
            ));
        }
        blocked(message, "check_unavailable")
            .with_data("check", check.evidence.as_str())
            .with_data("tool", check.tool.as_str())
            .with_data("args", Value::Object(check.args.clone()))
            .with_cause(&bounded_error(error, MAX_CAUSE_BYTES))
    }

    fn begin_reads(&mut self) -> Result<Action, ErrorObject> {
        if self.lp.known.contains_key(READ_TOOL) {
            self.st.reads = self.input.paths.iter().take(MAX_READS).cloned().collect();
        }
        self.next_read()
    }

    fn next_read(&mut self) -> Result<Action, ErrorObject> {
        match self.st.reads.first().cloned() {
            Some(path) => {
                self.st.phase = Phase::Read;
                tool_action(READ_TOOL, args(json!({"path": path})))
            }
            None => self.first_model_call(),
        }
    }

    fn on_read(
        &mut self,
        name: &Name,
        result: &Result<ToolOutput, ErrorObject>,
    ) -> Result<Action, ErrorObject> {
        if name.as_str() != READ_TOOL || self.st.reads.is_empty() {
            return Err(mismatch(READ_TOOL, name));
        }
        let path = self.st.reads.remove(0);
        let text = match result {
            Ok(output) => truncate(&file_text(&output.value), self.max_result()),
            Err(error) => truncate(&render_error(error), self.max_result()),
        };
        self.st.files.push(FileText { path, text });
        if let Err(error) = result {
            if let Some(action) = self.note_denial(READ_TOOL, error) {
                return Ok(action);
            }
        }
        self.next_read()
    }

    fn first_model_call(&mut self) -> Result<Action, ErrorObject> {
        let text = self.first_message();
        self.st.files.clear();
        self.st.baseline.clear();
        self.st.outbox.push(text_block(text));
        self.model_call()
    }

    fn task_text(&self) -> String {
        let mut text = self.input.task.clone();
        if let Some(context) = &self.input.context {
            text.push_str(&format!("\n\n<context>\n{context}\n</context>"));
        }
        text
    }

    /// The first message: the task, the files of `paths` and the checks with the failing
    /// baseline output, within [`opening_budget`] (each file and output cut to an equal share
    /// when they do not fit, the whole text as a last resort).
    fn first_message(&self) -> String {
        let task = self.task_text();
        let failing: Vec<CheckResult> = self
            .st
            .baseline
            .iter()
            .filter(|result| !result.passed)
            .cloned()
            .collect();
        let checks = self.all_checks();
        let names: Vec<&str> = checks.iter().map(|check| check.evidence.as_str()).collect();
        let budget = opening_budget(self.lp.options.max_history_bytes);
        // The task, the check names and the text around the pieces, with room for the tags.
        let fixed = task.len()
            + names.iter().map(|name| name.len() + 2).sum::<usize>()
            + 256
            + 128 * (self.st.files.len() + failing.len())
            + self
                .st
                .files
                .iter()
                .map(|file| file.path.len())
                .sum::<usize>()
            + failing
                .iter()
                .map(|result| result.name.len() + result.summary.len())
                .sum::<usize>();
        let share =
            part_share(budget, fixed, self.st.files.len() + failing.len()).min(self.max_result());
        let mut text = task;
        if !self.st.files.is_empty() {
            text.push_str("\n\nFiles to read first:\n");
            for file in &self.st.files {
                text.push_str(&file_section(&file.path, &file.text, share));
            }
        }
        if !checks.is_empty() {
            text.push_str(&format!(
                "\n\nThe checks of this task: {}. They run when you end your turn and must all pass.",
                names.join(", ")
            ));
            if !self.st.baseline.is_empty() {
                if failing.is_empty() {
                    text.push_str(" They were run before you started and pass already.");
                } else {
                    text.push_str(" They were run before you started; these fail:\n");
                    text.push_str(&checks_text(&failing, share));
                }
            }
        }
        truncate(&text, budget)
    }

    /// Send the conversation, unless the attempt has used its turns or the conversation is
    /// over its size cap (then the attempt ends).
    fn model_call(&mut self) -> Result<Action, ErrorObject> {
        if self.st.turn >= self.lp.options.max_turns {
            return self.end_attempt("max_turns");
        }
        // The first message of a conversation is always sent.
        if !self.st.messages.is_empty() && self.pending_size() > self.max_history() {
            return self.end_attempt("history");
        }
        if !self.st.outbox.is_empty() {
            let blocks = std::mem::take(&mut self.st.outbox);
            self.st.messages.push(user_message(blocks));
        }
        self.st.phase = Phase::Model;
        Ok(Action::model(
            self.lp.role.clone(),
            self.lp.request(&self.st.messages),
        ))
    }

    fn on_model(&mut self, result: &Result<Value, ErrorObject>) -> Result<Action, ErrorObject> {
        let value = match result {
            Ok(value) => value,
            Err(error) => return self.fail(error.clone()),
        };
        let mut output = match parse_output(value) {
            Ok(output) => output,
            Err(error) => return self.fail(error),
        };
        self.st.turn += 1;
        self.st.turns += 1;
        let prefix = format!("call_{}_{}", self.st.attempt, self.st.turn);
        let (mut message, mut calls) = assistant_message(&output, &prefix);
        // A reply larger than the whole conversation may be cannot be part of it: its text is
        // cut, its own content is not sent back, and its calls are not run (the attempt ends as
        // at the history cap). The state stays bounded whatever a provider returns.
        let oversized = json_size(&message) > self.max_history();
        let dropped_calls = oversized && !calls.is_empty();
        if oversized {
            output.text = truncate(&output.text, self.max_result());
            output.tool_calls.clear();
            output.raw = None;
            (message, calls) = assistant_message(&output, &prefix);
        }
        self.st.messages.push(message);
        if !output.text.trim().is_empty() {
            self.st.summary = truncate(&output.text, self.max_result());
        }
        if output.stop == StopReason::Refusal {
            return self.fail(
                blocked("the model refused the task", "refusal")
                    .with_data("text", truncate(&output.text, 2000)),
            );
        }
        if dropped_calls {
            return self.end_attempt("history");
        }
        if !calls.is_empty() {
            self.st.calls = calls;
            return self.next_call();
        }
        if output.stop == StopReason::MaxTokens {
            if self.st.continues < MAX_CONTINUATIONS {
                self.st.continues += 1;
                self.st.outbox.push(text_block(CONTINUE));
                return self.model_call();
            }
            return self.end_attempt("max_tokens");
        }
        self.end_attempt("end")
    }

    fn unknown_tool(&self, name: &str) -> String {
        format!(
            "error not_found: there is no tool named {name:?} here. The tools are: {}.",
            if self.lp.offered.is_empty() {
                "none".to_owned()
            } else {
                self.lp.offered.join(", ")
            }
        )
    }

    /// Answer or dispatch the next proposed call. Once the conversation is over its size cap
    /// the remaining calls are not run: the attempt ends (their results could not be sent).
    fn next_call(&mut self) -> Result<Action, ErrorObject> {
        let mut size = self.pending_size();
        while let Some(call) = self.st.calls.first().cloned() {
            if !self.st.messages.is_empty() && size > self.max_history() {
                return self.end_attempt("history");
            }
            if !self.lp.offered.contains(&call.name) {
                self.st.calls.remove(0);
                let text = self.unknown_tool(&call.name);
                let block = tool_result(&call.id, text, true);
                size += json_size(&block) + 1;
                self.st.outbox.push(block);
                continue;
            }
            self.st.phase = Phase::Tool;
            return tool_action(&call.name, call.args);
        }
        self.model_call()
    }

    fn on_tool(
        &mut self,
        name: &Name,
        result: &Result<ToolOutput, ErrorObject>,
    ) -> Result<Action, ErrorObject> {
        let call = match self.st.calls.first() {
            Some(call) if call.name == name.as_str() => self.st.calls.remove(0),
            Some(call) => return Err(mismatch(&call.name.clone(), name)),
            None => return Err(errors::internal("no tool call is in flight")),
        };
        let limit = if self.pending_size() > self.max_history() {
            OVERFLOW_RESULT_BYTES
        } else {
            self.max_result()
        };
        let block = match result {
            Ok(output) => tool_result(
                &call.id,
                truncate(
                    &render_tool_output(&output.value, output.evidence.as_deref()),
                    limit,
                ),
                false,
            ),
            Err(error) => tool_result(&call.id, truncate(&render_error(error), limit), true),
        };
        self.st.outbox.push(block);
        if let Err(error) = result {
            if let Some(action) = self.note_denial(name.as_str(), error) {
                return Ok(action);
            }
        }
        self.next_call()
    }

    /// The attempt ends (`end`: the model ended its turn; `max_turns`, `max_tokens`, `history`:
    /// it was cut off): run the checks. Without checks only a model that ended its turn
    /// finishes; work that was cut off has nothing to confirm it, so the loop stops with
    /// `blocked` and the ending as `data.reason`.
    fn end_attempt(&mut self, reason: &str) -> Result<Action, ErrorObject> {
        self.st.ended = Some(reason.to_owned());
        self.st.calls.clear();
        let checks = self.all_checks();
        if !checks.is_empty() {
            return self.begin_sweep(Purpose::Attempt, checks);
        }
        let message = match reason {
            "end" => return self.finish(Vec::new()),
            "max_turns" => format!(
                "the model did not end its turn within max_turns ({}), and no checks are \
                 configured to verify the work",
                self.lp.options.max_turns
            ),
            "max_tokens" => format!(
                "the model's reply was cut off at max_tokens {} times in a row, and no checks \
                 are configured to verify the work",
                1 + MAX_CONTINUATIONS
            ),
            _ => "the conversation reached max_history_bytes before the model ended its turn, \
                  and no checks are configured to verify the work"
                .to_owned(),
        };
        let turns = self.st.turns;
        self.fail(blocked(message, reason).with_data("turns", turns))
    }

    fn after_failed_attempt(&mut self, results: Vec<CheckResult>) -> Result<Action, ErrorObject> {
        let failing: Vec<CheckResult> = results.into_iter().filter(|r| !r.passed).collect();
        self.st.failing = failing.clone();
        let total = self.total_attempts();
        if self.st.attempt >= total {
            let attempts = self.st.attempt;
            let checks: Vec<Value> = failing.iter().map(to_json).collect();
            return self.fail(
                blocked(
                    format!("checks still fail after {attempts} attempts"),
                    "checks_failed",
                )
                .with_data("attempts", attempts)
                .with_data("checks", checks),
            );
        }
        self.st.attempt += 1;
        self.st.turn = 0;
        self.st.continues = 0;
        self.st.calls.clear();
        let ended_by_history = self.st.ended.as_deref() == Some("history");
        self.st.ended = None;
        let feedback = format!(
            "The checks fail (attempt {} of {total} starts now). Fix the failures, then end your \
             turn with a short summary.\n{}",
            self.st.attempt,
            checks_text(&failing, self.max_result())
        );
        if !ended_by_history {
            self.st.outbox.push(text_block(feedback));
            if self.pending_size() <= self.max_history() {
                return self.model_call();
            }
        }
        // A fresh conversation, from a recap.
        self.st.messages.clear();
        self.st.outbox.clear();
        if self.lp.known.contains_key(DIFF_TOOL) {
            self.st.phase = Phase::Diff;
            return tool_action(DIFF_TOOL, Map::new());
        }
        let recap = self.recap(None);
        self.st.outbox.push(text_block(recap));
        self.model_call()
    }

    fn on_diff(
        &mut self,
        name: &Name,
        result: &Result<ToolOutput, ErrorObject>,
    ) -> Result<Action, ErrorObject> {
        if name.as_str() != DIFF_TOOL {
            return Err(mismatch(DIFF_TOOL, name));
        }
        let diff = match result {
            Ok(output) => {
                let text = output
                    .value
                    .get("text")
                    .and_then(Value::as_str)
                    .map_or_else(|| render_value(&output.value), str::to_owned);
                if text.is_empty() {
                    "(no changes)".to_owned()
                } else {
                    truncate(&text, self.max_result())
                }
            }
            Err(error) => truncate(
                &format!("(the diff is not available: {})", render_error(error)),
                self.max_result(),
            ),
        };
        if let Err(error) = result {
            if let Some(action) = self.note_denial(DIFF_TOOL, error) {
                return Ok(action);
            }
        }
        let recap = self.recap(Some(diff));
        self.st.outbox = vec![text_block(recap)];
        self.model_call()
    }

    /// The first message of a fresh conversation: the task, the diff so far and the failing
    /// checks, within [`opening_budget`] like the first message of the run.
    fn recap(&self, diff: Option<String>) -> String {
        let task = self.task_text();
        let budget = opening_budget(self.lp.options.max_history_bytes);
        let parts = usize::from(diff.is_some()) + self.st.failing.len();
        let fixed = task.len()
            + 512
            + self
                .st
                .failing
                .iter()
                .map(|result| 128 + result.name.len() + result.summary.len())
                .sum::<usize>();
        let share = part_share(budget, fixed, parts).min(self.max_result());
        let mut text = task;
        text.push_str(&format!(
            "\n\nThis is attempt {} of {}. The conversation of the previous attempt was dropped \
             because it reached its size limit; the workspace keeps every change made so far.",
            self.st.attempt,
            self.total_attempts()
        ));
        if let Some(diff) = diff {
            let diff = neutralize_tags(&truncate(&diff, share), &MESSAGE_TAGS);
            text.push_str(&format!(
                "\n\nThe changes so far, from the start of the run:\n<diff>\n{diff}"
            ));
            if !diff.ends_with('\n') {
                text.push('\n');
            }
            text.push_str("</diff>");
        }
        text.push_str("\n\nThese checks fail:\n");
        text.push_str(&checks_text(&self.st.failing, share));
        text.push_str("Fix the failures, then end your turn with a short summary.");
        truncate(&text, budget)
    }

    fn finish(&mut self, results: Vec<CheckResult>) -> Result<Action, ErrorObject> {
        self.st.phase = Phase::Finish;
        let output = json!({
            "summary": self.st.summary,
            "checks": results.iter().map(CheckResult::brief).collect::<Vec<_>>(),
            "attempts": self.st.attempt,
        });
        self.st.passed = results;
        Ok(Action::finish(output))
    }

    fn on_rejected(&mut self, error: &ErrorObject) -> Result<Action, ErrorObject> {
        if error.code != ErrorCode::VerificationFailed {
            return self.fail(error.clone());
        }
        let missing: Vec<String> = error
            .data_member("missing")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|name| Name::is_valid(name))
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        if self.st.verified || missing.is_empty() {
            return self.fail(
                ErrorObject::new(
                    ErrorCode::VerificationFailed,
                    "the verification gate still rejects the result after the missing checks ran",
                )
                .with_data("missing", missing)
                .with_cause(error),
            );
        }
        self.st.verified = true;
        let configured = self.all_checks();
        let mut checks = Vec::new();
        for name in &missing {
            let check = match configured.iter().find(|check| check.evidence == *name) {
                Some(check) => check.clone(),
                None => Check::Evidence(name.clone()).resolve(&self.lp.known),
            };
            if !self.lp.known.contains_key(&check.tool) {
                return self.fail(
                    ErrorObject::new(
                        ErrorCode::VerificationFailed,
                        format!(
                            "the verification gate asks for evidence {name}, and no known tool \
                             produces it"
                        ),
                    )
                    .with_data("missing", missing.clone())
                    .with_cause(error),
                );
            }
            if !configured.iter().any(|known| known.evidence == *name) {
                self.st.learned.push(name.clone());
            }
            checks.push(check);
        }
        self.begin_sweep(Purpose::Verify, checks)
    }
}

/// Whether a check's call failed in a way no change to the code can repair: the tool or its
/// profile does not exist for the run (`not_found`, as the `check` tool of `reins-tools` reports
/// an unknown profile), its arguments are refused (`validation_failed`), or it needs isolation
/// the machine does not provide (`isolation_unavailable`).
fn unavailable(error: &ErrorObject) -> bool {
    matches!(
        error.code,
        ErrorCode::NotFound | ErrorCode::ValidationFailed | ErrorCode::IsolationUnavailable
    )
}

/// The text of a file a read tool returned: its `content` when it is text, the rendered value
/// otherwise.
pub(crate) fn file_text(value: &Value) -> String {
    let binary = value.get("encoding").and_then(Value::as_str) == Some("base64");
    match value.get("content").and_then(Value::as_str) {
        Some(content) if !binary => content.to_owned(),
        _ => render_value(value),
    }
}
