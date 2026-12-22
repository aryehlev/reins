//! The read-only reviewer: `coding.review`.
//!
//! [`ReviewLoop`] is a different [`Controller`] from the coding loop, with model role `reviewer`
//! by default. It inspects changes through read-only tools and ends by calling the pseudo-tool
//! [`SUBMIT`] (`review.submit`), which is offered to the model but never dispatched: the
//! controller handles it itself. Its whole state lives in the JSON controller state, like the
//! loop's.
//!
//! # Input
//!
//! `{"task": string, "context"?: string, "changes"?: string, "from"?: string,
//! "paths"?: [string]}`. `changes` is a diff to review, as text; `from` is a revision of the
//! workspace, and the first action is then `workspace.diff {"from": from}`, whose text joins the
//! first message (when the diff fails, the review fails with the tool's error code and
//! `data.path` `/from`: a review of an error message would say nothing about the changes; a
//! directory workspace knows the revisions of every run over the same directory in its state
//! directory); `paths` are files read before the first model call. The first message takes at
//! most half of `max_history_bytes`, and the changes and files cannot open or close its tags
//! ([`crate::chat::neutralize_tags`]).
//!
//! # Guarantees and their enforcement
//!
//! The reviewer is read-only by four independent layers:
//!
//! 1. **Controller refusal.** [`Review::build`] refuses to offer a tool whose specification
//!    declares an effect other than `fs.read` (unless [`Review::allow_effects`] says otherwise),
//!    and a call to a tool that is not offered is answered locally with an error `tool_result`:
//!    nothing is dispatched.
//! 2. **Grants.** `ReviewAgent` (feature `tools`) runs with workspace grants `fs.read` only.
//! 3. **Policy.** `ReviewAgent`'s policy denies `fs.write` and `exec`.
//! 4. **Engine intersection.** The engine checks every tool action against the workspace's
//!    grants and the policy whatever the controller proposes, so a controller with
//!    `allow_effects` still cannot write under `fs.read` grants.
//!
//! # Submissions
//!
//! A `review.submit` call carries `{"summary", "findings": [...]}`
//! (`review-output.schema.json#/$defs/Submission`). The reviewer validates it against the
//! schema, then checks every location with `workspace.read` (the file exists, `line` and
//! `end_line` are within it; one read per distinct path, at most [`MAX_CHECKED_PATHS`]). A path
//! that cannot name a file of the workspace (absolute, a drive, a backslash, a `..` component,
//! control characters; see [`path_problem`]) is invalid without any read, so a submission never
//! makes the reviewer read outside the workspace. An invalid submission is answered with
//! an error `tool_result` listing the problems, and the model may resubmit, at most
//! `max_corrections` times; after that, findings whose locations are still invalid move to
//! `unverified` with the problem. Line numbers written as whole floats (`2.0`) are checked and
//! reported as integers. The `finish` output is `{"summary", "findings", "unverified"}`
//! (`review-output.schema.json`). A model that ends its turn without submitting is reminded at
//! most twice; then the review ends with `data.reason` `no_findings_submitted`. A reply larger
//! than `max_history_bytes` is not kept and its calls are not handled: the review ends with
//! `data.reason` `history`.
//!
//! A review that cannot go on (`max_turns`, `history`, `no_findings_submitted`,
//! `invalid_submission`) finishes with the last submission it checked and sent back for
//! corrections, if there is one (its valid findings in `findings`, the rest in `unverified`);
//! otherwise it fails with `blocked` and that `data.reason`.
//!
//! The reviewer also dispatches `workspace.read` (files of `paths`, location checks) and
//! `workspace.diff` (for `from`) when they are not offered; they are held to the same rule:
//! building fails when `workspace.read` declares an effect besides `fs.read` (and
//! `allow_effects`), and `from` fails when `workspace.diff` does.

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use reins_core::controller::{Controller, DecideCall, Decision};
use reins_core::error::errors;
use reins_protocol::capability::CapabilitySet;
use reins_protocol::common::{EffectClass, JsonSchema, ToolSpec};
use reins_protocol::controller::{Action, ControllerEvent, ToolOutput};
use reins_protocol::model::{ChatTool, StopReason};
use reins_protocol::schema::CompiledSchema;
use reins_protocol::{ErrorCode, ErrorObject, Name};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::chat::{
    assistant_message, bounded_error, chat_tool, json_size, list_size, neutralize_tags,
    parse_output, render_error, render_tool_output, text_block, to_json, tool_result, truncate,
    user_message, ProposedCall, MESSAGE_TAGS,
};
use crate::options::{ReviewOptions, Schema};
use crate::prompts;
use crate::repair::{
    blocked, file_section, file_text, mismatch, opening_budget, part_share, CONTINUE, DIFF_TOOL,
    MAX_CAUSE_BYTES, MAX_CONTINUATIONS, MAX_READS, OVERFLOW_RESULT_BYTES, READ_TOOL,
};

/// The built-in name under which [`register`](fn@crate::register) offers the reviewer.
pub const REVIEW: &str = "coding.review";

/// The pseudo-tool the reviewer submits its findings with. It is offered to the model and never
/// dispatched.
pub const SUBMIT: &str = "review.submit";

/// The tools offered by default, as far as their specifications are known.
pub const DEFAULT_TOOLS: [&str; 4] = [
    "workspace.read",
    "workspace.list",
    "workspace.search",
    "workspace.diff",
];

/// The most distinct files whose locations one submission gets checked (one read each); the
/// findings in further files are invalid ("not checked").
pub const MAX_CHECKED_PATHS: usize = 64;

/// The longest path of a finding, in bytes.
pub const MAX_PATH_BYTES: usize = 1024;

/// The largest line number a finding may give: 2^53 - 1, the largest integer every JSON
/// implementation reads exactly (`maximum` of `line` and `end_line` in the submission schema).
pub const MAX_LINE: u64 = (1 << 53) - 1;

/// How often a model that ends its turn without submitting is reminded.
pub const MAX_REMINDERS: u64 = 2;

/// The reminder.
pub const REMINDER: &str = "You ended your turn without submitting. Call review.submit with \
     your summary and findings (an empty list when you found nothing).";

/// The input schema of `review.submit`: `$defs/Submission` of `review-output.schema.json`, with
/// its references resolved so that it stands alone.
pub fn submission_schema() -> &'static Value {
    static SCHEMA: OnceLock<Value> = OnceLock::new();
    SCHEMA.get_or_init(|| {
        let output = Schema::ReviewOutput.json();
        let defs = &output["$defs"];
        let mut finding = defs["Finding"].clone();
        finding["properties"]["severity"] = defs["Severity"].clone();
        let mut submission = defs["Submission"].clone();
        submission["properties"]["findings"]["items"] = finding;
        let mut schema = Map::new();
        schema.insert(
            "$schema".into(),
            json!("https://json-schema.org/draft/2020-12/schema"),
        );
        if let Value::Object(members) = submission {
            schema.extend(members);
        }
        Value::Object(schema)
    })
}

fn compiled_submission() -> &'static CompiledSchema {
    static COMPILED: OnceLock<CompiledSchema> = OnceLock::new();
    COMPILED.get_or_init(|| {
        CompiledSchema::compile(submission_schema())
            .expect("the submission schema of the crate compiles")
    })
}

/// The `ChatTool` of [`SUBMIT`].
pub fn submit_tool() -> ChatTool {
    ChatTool {
        name: Name::new(SUBMIT).expect("a valid name"),
        description: "Submit the review: an overall summary and every finding with its location \
                      (path relative to the workspace root, 1-based line, optional end_line), \
                      severity, title, detail and optional suggestion. Locations are checked \
                      against the workspace; invalid ones come back as an error to correct."
            .into(),
        input_schema: JsonSchema::new(submission_schema().clone())
            .expect("the submission schema is an object"),
    }
}

/// Builds the read-only reviewer.
///
/// ```
/// use reins_coding::Review;
/// use reins_core::tool::{ScriptedTool, Tool};
/// use reins_protocol::common::EffectClass;
///
/// let read = ScriptedTool::new("workspace.read", vec![EffectClass::FsRead], true);
/// let reviewer = Review::new().tools(&[read.spec()]).build().unwrap();
/// # let _ = reviewer;
/// ```
#[derive(Clone, Debug, Default)]
pub struct Review {
    options: ReviewOptions,
    specs: BTreeMap<String, ToolSpec>,
}

impl Review {
    /// The reviewer with default options: role `reviewer`, no known tools.
    pub fn new() -> Self {
        Self::default()
    }

    /// The reviewer from JSON options (`review-options.schema.json`; `None` is `{}`).
    pub fn from_options(options: Option<&Map<String, Value>>) -> Result<Self, ErrorObject> {
        Ok(Self::with_options(ReviewOptions::from_json(options)?))
    }

    /// The reviewer with typed options.
    pub fn with_options(options: ReviewOptions) -> Self {
        Self {
            options,
            specs: BTreeMap::new(),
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

    /// The tools offered to the model besides `review.submit` (option `tools`).
    #[must_use]
    pub fn offer<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.options.tools = Some(names.into_iter().map(Into::into).collect());
        self
    }

    /// Make tool specifications known (from `Tool::spec()`); see [`Repair::tools`](crate::Repair::tools).
    #[must_use]
    pub fn tools(mut self, specs: &[ToolSpec]) -> Self {
        for spec in specs {
            self.specs
                .insert(spec.name.as_str().to_owned(), spec.clone());
        }
        self
    }

    /// Allow offered tools to declare these effect classes besides `fs.read` (option
    /// `allow_effects`).
    ///
    /// **Unsafe for a reviewer meant to be read-only**: the controller then no longer refuses
    /// such tools, and only the grants and the policy of the run keep the workspace unchanged.
    #[must_use]
    pub fn allow_effects(mut self, effects: &[EffectClass]) -> Self {
        for effect in effects {
            if !self.options.allow_effects.contains(effect) {
                self.options.allow_effects.push(*effect);
            }
        }
        self
    }

    /// Model turns before the reviewer gives up (option `max_turns`).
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

    /// Provider options of every chat request (option `model_options`).
    #[must_use]
    pub fn model_options(mut self, options: Map<String, Value>) -> Self {
        self.options.model_options = Some(options);
        self
    }

    /// Rounds of corrections of invalid locations (option `max_corrections`).
    #[must_use]
    pub fn max_corrections(mut self, rounds: u64) -> Self {
        self.options.max_corrections = rounds;
        self
    }

    /// The options.
    pub fn options(&self) -> &ReviewOptions {
        &self.options
    }

    /// Build the controller as its concrete type. Fails with `validation_failed` (stage
    /// `config`) when the options are out of range, `workspace.read` (which checks locations)
    /// has no known specification, an offered tool has none, is named `review.submit`, or
    /// declares an effect other than `fs.read` and those in `allow_effects`.
    pub fn build_loop(&self) -> Result<ReviewLoop, ErrorObject> {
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
        Schema::ReviewOptions.validate(&Value::Object(self.options.to_json()), "config")?;
        let role = Name::new(self.options.model.as_str())
            .map_err(|error| config("/model", error.to_string()))?;
        if !self.specs.contains_key(READ_TOOL) {
            return Err(config(
                "",
                format!("the reviewer checks locations with {READ_TOOL}, whose specification is not known; pass it with tools()"),
            ));
        }
        let offered: Vec<String> = match &self.options.tools {
            Some(names) => names.clone(),
            None => DEFAULT_TOOLS
                .iter()
                .filter(|name| self.specs.contains_key(**name))
                .map(|name| (*name).to_owned())
                .collect(),
        };
        let mut allowed = vec![EffectClass::FsRead];
        allowed.extend(self.options.allow_effects.iter().copied());
        // The reviewer dispatches workspace.read itself (the files of `paths` and the location
        // checks), offered or not: it must be as read-only as an offered tool.
        if let Some(effect) = self.specs[READ_TOOL]
            .effects
            .iter()
            .find(|effect| !allowed.contains(effect))
        {
            return Err(config(
                "",
                format!(
                    "the reviewer checks locations with {READ_TOOL}, whose specification declares \
                     the effect {effect}; the reviewer dispatches only read-only tools \
                     (allow_effects lifts this, unsafe)"
                ),
            ));
        }
        // workspace.diff (for `from`) likewise; one that is not read-only is treated as unknown.
        let diff = self
            .specs
            .get(DIFF_TOOL)
            .is_some_and(|spec| spec.effects.iter().all(|effect| allowed.contains(effect)));
        for (index, name) in offered.iter().enumerate() {
            let path = format!("/tools/{index}");
            if name == SUBMIT {
                return Err(config(
                    &path,
                    format!("{SUBMIT} is the reviewer's own pseudo-tool and cannot be offered as a tool"),
                ));
            }
            let Some(spec) = self.specs.get(name) else {
                return Err(config(
                    &path,
                    format!("the tool {name} is offered but its specification is not known; pass it with tools()"),
                ));
            };
            if let Some(effect) = spec.effects.iter().find(|effect| !allowed.contains(effect)) {
                return Err(config(
                    &path,
                    format!(
                        "the tool {name} declares the effect {effect}, and the reviewer offers only \
                         read-only tools; allow_effects lifts this (unsafe)"
                    ),
                ));
            }
        }
        let mut tools: Vec<ChatTool> = offered
            .iter()
            .filter_map(|name| self.specs.get(name))
            .map(chat_tool)
            .collect();
        tools.push(submit_tool());
        let system = prompts::compose(
            prompts::review(SUBMIT),
            self.options.system.as_deref(),
            self.options.instructions.as_deref(),
        );
        Ok(ReviewLoop {
            options: self.options.clone(),
            role,
            system,
            offered,
            tools,
            diff,
        })
    }

    /// Build the controller.
    pub fn build(&self) -> Result<Arc<dyn Controller>, ErrorObject> {
        Ok(Arc::new(self.build_loop()?))
    }
}

/// The read-only reviewer, built by [`Review`]. See the [module documentation](self).
#[derive(Clone, Debug)]
pub struct ReviewLoop {
    options: ReviewOptions,
    role: Name,
    system: String,
    offered: Vec<String>,
    tools: Vec<ChatTool>,
    /// Whether `workspace.diff` is known and read-only (needed for `from`).
    diff: bool,
}

impl ReviewLoop {
    /// The options it was built with.
    pub fn options(&self) -> &ReviewOptions {
        &self.options
    }

    /// The system prompt it sends.
    pub fn system(&self) -> &str {
        &self.system
    }

    /// The names of the tools offered to the model, without `review.submit`.
    pub fn offered(&self) -> &[String] {
        &self.offered
    }

    /// Decide: the pure decision function of the reviewer.
    pub fn decide_now(&self, call: &DecideCall) -> Result<Decision, ErrorObject> {
        let state: State =
            serde_json::from_value(Value::Object(call.state.clone())).map_err(|error| {
                errors::internal(format!("the state is not a state of the reviewer: {error}"))
            })?;
        let input = match ReviewInput::parse(&call.input) {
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
            _ => return Err(errors::internal("the reviewer state did not serialize")),
        };
        Ok(Decision::new(state, action))
    }

    fn request(&self, messages: &[Value]) -> Map<String, Value> {
        let mut request = Map::new();
        if !self.system.is_empty() {
            request.insert("system".into(), Value::String(self.system.clone()));
        }
        request.insert("messages".into(), Value::Array(messages.to_vec()));
        request.insert("tools".into(), to_json(&self.tools));
        request.insert("max_tokens".into(), json!(self.options.max_tokens));
        if let Some(options) = &self.options.model_options {
            request.insert("options".into(), Value::Object(options.clone()));
        }
        request
    }
}

#[async_trait]
impl Controller for ReviewLoop {
    async fn decide(&self, call: DecideCall) -> Result<Decision, ErrorObject> {
        self.decide_now(&call)
    }

    fn capabilities(&self) -> CapabilitySet {
        CapabilitySet::base()
    }
}

// ---------------------------------------------------------------------------------------------
// Input and state

struct ReviewInput {
    task: String,
    context: Option<String>,
    changes: Option<String>,
    from: Option<String>,
    paths: Vec<String>,
}

impl ReviewInput {
    fn parse(input: &Value) -> Result<Self, ErrorObject> {
        let bad = |path: &str, reason: &str| errors::validation_failed_at("input", path, reason);
        let object = input
            .as_object()
            .ok_or_else(|| bad("", "the input must be an object with a member task"))?;
        let task = object
            .get("task")
            .and_then(Value::as_str)
            .ok_or_else(|| bad("/task", "the input needs a member task, a string"))?
            .to_owned();
        let text = |member: &str| -> Result<Option<String>, ErrorObject> {
            match object.get(member) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(text)) => Ok(Some(text.clone())),
                Some(_) => Err(bad(&format!("/{member}"), "must be a string")),
            }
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
        Ok(Self {
            task,
            context: text("context")?,
            changes: text("changes")?,
            from: text("from")?,
            paths,
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    #[default]
    Start,
    Diff,
    Read,
    Model,
    Tool,
    Locate,
    Finish,
}

impl Phase {
    fn as_str(self) -> &'static str {
        match self {
            Phase::Start => "start",
            Phase::Diff => "diff",
            Phase::Read => "read",
            Phase::Model => "model",
            Phase::Tool => "tool",
            Phase::Locate => "locate",
            Phase::Finish => "finish",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct FileText {
    path: String,
    text: String,
}

/// What a location read found out about one path.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct PathFacts {
    path: String,
    /// The number of lines, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    lines: Option<u64>,
    /// Why no location in this file is valid.
    #[serde(skip_serializing_if = "Option::is_none")]
    problem: Option<String>,
}

/// A submission whose locations are being checked.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Pending {
    /// The `tool_use` identifier of the `review.submit` call.
    id: String,
    summary: String,
    findings: Vec<Value>,
    /// Paths still to read; the first is in flight in phase `locate`.
    queue: Vec<String>,
    facts: Vec<PathFacts>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct State {
    phase: Phase,
    turn: u64,
    continues: u64,
    reminders: u64,
    corrections: u64,
    messages: Vec<Value>,
    outbox: Vec<Value>,
    calls: Vec<ProposedCall>,
    reads: Vec<String>,
    files: Vec<FileText>,
    #[serde(skip_serializing_if = "Option::is_none")]
    diff: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pending: Option<Pending>,
    /// The output of the last submission that matched the schema and was sent back for
    /// corrections: what the review ends with when it cannot go on.
    #[serde(skip_serializing_if = "Option::is_none")]
    judged: Option<Value>,
}

// ---------------------------------------------------------------------------------------------
// The state machine

struct Step<'a> {
    lp: &'a ReviewLoop,
    input: &'a ReviewInput,
    st: State,
}

fn tool_action(name: &str, args: Map<String, Value>) -> Result<Action, ErrorObject> {
    let name = Name::new(name).map_err(|error| {
        errors::internal(format!("the reviewer built a bad tool name: {error}"))
    })?;
    Ok(Action::tool(name, args))
}

impl Step<'_> {
    fn on_event(&mut self, event: &ControllerEvent) -> Result<Action, ErrorObject> {
        match (self.st.phase, event) {
            (Phase::Start, ControllerEvent::Start) => self.start(),
            (Phase::Diff, ControllerEvent::Tool { name, result }) => self.on_diff(name, result),
            (Phase::Read, ControllerEvent::Tool { name, result }) => self.on_read(name, result),
            (Phase::Model, ControllerEvent::Model { result, .. }) => self.on_model(result),
            (Phase::Tool, ControllerEvent::Tool { name, result }) => self.on_tool(name, result),
            (Phase::Locate, ControllerEvent::Tool { name, result }) => self.on_locate(name, result),
            (phase, event) => Err(errors::internal(format!(
                "the reviewer has no rule for a {} event in phase {}",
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

    fn pending_size(&self) -> usize {
        let mut size = list_size(&self.st.messages);
        if !self.st.outbox.is_empty() {
            size += 1 + json_size(&user_message(self.st.outbox.clone()));
        }
        size
    }

    fn fail(&mut self, error: ErrorObject) -> Result<Action, ErrorObject> {
        self.st.phase = Phase::Finish;
        Ok(Action::fail(error))
    }

    /// The review cannot go on (no turn left, the conversation at its cap, no resubmission
    /// after the reminders, a resubmission that still breaks the schema). A submission that
    /// matched the schema and was sent back for corrections ends the review: its checked
    /// findings, and the others in `unverified` with their problems, as when the corrections
    /// run out. Without one the review fails with `error`.
    fn stop(&mut self, error: ErrorObject) -> Result<Action, ErrorObject> {
        match self.st.judged.take() {
            Some(output) => {
                self.st.phase = Phase::Finish;
                Ok(Action::finish(output))
            }
            None => self.fail(error),
        }
    }

    fn start(&mut self) -> Result<Action, ErrorObject> {
        if let Some(from) = &self.input.from {
            if !self.lp.diff {
                return self.fail(errors::validation_failed_at(
                    "input",
                    "/from",
                    format!(
                        "from needs the tool {DIFF_TOOL}, whose specification is not known or \
                         declares effects the reviewer does not allow"
                    ),
                ));
            }
            self.st.phase = Phase::Diff;
            return tool_action(DIFF_TOOL, args(json!({"from": from})));
        }
        self.begin_reads()
    }

    fn on_diff(
        &mut self,
        name: &Name,
        result: &Result<ToolOutput, ErrorObject>,
    ) -> Result<Action, ErrorObject> {
        if name.as_str() != DIFF_TOOL {
            return Err(mismatch(DIFF_TOOL, name));
        }
        let text = match result {
            Ok(output) => {
                let text = output
                    .value
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if text.is_empty() {
                    "(no changes)".to_owned()
                } else {
                    truncate(text, self.max_result())
                }
            }
            Err(error) => {
                // Reviewing an error message instead of the changes would end in a review that
                // says nothing about them: the run fails with the tool's error.
                let from = self.input.from.clone().unwrap_or_default();
                return self.fail(
                    ErrorObject::new(
                        error.code.clone(),
                        format!(
                            "the changes from revision {from} cannot be shown: {}",
                            truncate(&error.message, MAX_CAUSE_BYTES)
                        ),
                    )
                    .with_data("path", "/from")
                    .with_cause(&bounded_error(error, MAX_CAUSE_BYTES)),
                );
            }
        };
        self.st.diff = Some(text);
        self.begin_reads()
    }

    fn begin_reads(&mut self) -> Result<Action, ErrorObject> {
        self.st.reads = self.input.paths.iter().take(MAX_READS).cloned().collect();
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
        self.next_read()
    }

    /// The first message: the task, the changes and the files of `paths`, within
    /// [`opening_budget`] like the coding loop's (each piece cut to an equal share when they do
    /// not fit, the whole text as a last resort). The changes and the files are repository
    /// content: the message's tags in them are neutralized.
    fn first_model_call(&mut self) -> Result<Action, ErrorObject> {
        let mut text = self.input.task.clone();
        if let Some(context) = &self.input.context {
            text.push_str(&format!("\n\n<context>\n{context}\n</context>"));
        }
        let mut changes = Vec::new();
        if let Some(diff) = &self.input.changes {
            changes.push(truncate(diff, self.max_result()));
        }
        if let Some(diff) = self.st.diff.take() {
            changes.push(diff);
        }
        let files = std::mem::take(&mut self.st.files);
        let budget = opening_budget(self.lp.options.max_history_bytes);
        let fixed = text.len()
            + 256
            + 128 * (changes.len() + files.len())
            + files.iter().map(|file| file.path.len()).sum::<usize>();
        let share = part_share(budget, fixed, changes.len() + files.len()).min(self.max_result());
        for diff in changes {
            let diff = neutralize_tags(&truncate(&diff, share), &MESSAGE_TAGS);
            text.push_str(&format!("\n\nThe changes to review:\n<changes>\n{diff}"));
            if !diff.ends_with('\n') {
                text.push('\n');
            }
            text.push_str("</changes>");
        }
        if !files.is_empty() {
            text.push_str("\n\nFiles to read first:\n");
            for file in files {
                text.push_str(&file_section(&file.path, &file.text, share));
            }
        }
        self.st.outbox.push(text_block(truncate(&text, budget)));
        self.model_call()
    }

    fn model_call(&mut self) -> Result<Action, ErrorObject> {
        if self.st.turn >= self.lp.options.max_turns {
            let turns = self.st.turn;
            return self.stop(
                blocked(
                    format!("the reviewer used its {turns} turns without a valid submission"),
                    "max_turns",
                )
                .with_data("turns", turns),
            );
        }
        if !self.st.messages.is_empty() && self.pending_size() > self.max_history() {
            return self.stop(blocked(
                "the review conversation reached max_history_bytes without a valid submission",
                "history",
            ));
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
        let output = match parse_output(value) {
            Ok(output) => output,
            Err(error) => return self.fail(error),
        };
        self.st.turn += 1;
        let prefix = format!("review_{}", self.st.turn);
        let (message, calls) = assistant_message(&output, &prefix);
        // A reply larger than the whole conversation may be is not kept, and its calls (a
        // submission included) are not handled: the state stays bounded whatever a provider
        // returns.
        let size = json_size(&message);
        if size > self.max_history() {
            return self.stop(
                blocked(
                    format!("the reviewer's reply ({size} bytes) is larger than max_history_bytes"),
                    "history",
                )
                .with_data("text", truncate(&output.text, 2000)),
            );
        }
        self.st.messages.push(message);
        if output.stop == StopReason::Refusal {
            return self.fail(
                blocked("the model refused the review", "refusal")
                    .with_data("text", truncate(&output.text, 2000)),
            );
        }
        if !calls.is_empty() {
            self.st.calls = calls;
            return self.next_call();
        }
        if output.stop == StopReason::MaxTokens && self.st.continues < MAX_CONTINUATIONS {
            self.st.continues += 1;
            self.st.outbox.push(text_block(CONTINUE));
            return self.model_call();
        }
        if self.st.reminders < MAX_REMINDERS {
            self.st.reminders += 1;
            self.st.outbox.push(text_block(REMINDER));
            return self.model_call();
        }
        let reminders = self.st.reminders;
        self.stop(
            blocked(
                format!("the reviewer ended its turn without submitting findings, after {reminders} reminders"),
                "no_findings_submitted",
            ),
        )
    }

    fn next_call(&mut self) -> Result<Action, ErrorObject> {
        while let Some(call) = self.st.calls.first().cloned() {
            if call.name == SUBMIT {
                self.st.calls.remove(0);
                if let Some(action) = self.submit(call)? {
                    return Ok(action);
                }
                continue;
            }
            if !self.lp.offered.contains(&call.name) {
                self.st.calls.remove(0);
                let mut available = self.lp.offered.clone();
                available.push(SUBMIT.to_owned());
                let text = format!(
                    "error not_found: there is no tool named {:?} here; this reviewer is read-only. \
                     The tools are: {}.",
                    call.name,
                    available.join(", ")
                );
                self.st.outbox.push(tool_result(&call.id, text, true));
                continue;
            }
            // Over the size cap the conversation cannot go on: the results of further calls
            // could not be sent, so they are not run (a turn of thousands of calls stops here).
            if !self.st.messages.is_empty() && self.pending_size() > self.max_history() {
                return self.stop(blocked(
                    "the review conversation reached max_history_bytes without a valid submission",
                    "history",
                ));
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
        self.next_call()
    }

    /// Handle a `review.submit` call: validate it, then start the location reads. `None` when
    /// the call was answered locally and the queue goes on.
    fn submit(&mut self, call: ProposedCall) -> Result<Option<Action>, ErrorObject> {
        let submission = Value::Object(call.args.clone());
        if let Err(issues) = compiled_submission().validate(&submission) {
            let problems: Vec<String> = issues
                .iter()
                .map(|issue| {
                    let at = if issue.path.is_empty() {
                        "/"
                    } else {
                        issue.path.as_str()
                    };
                    format!("{at}: {}", issue.message)
                })
                .collect();
            if self.st.corrections < self.lp.options.max_corrections {
                self.st.corrections += 1;
                let text = format!(
                    "error validation_failed: the submission does not match the schema of {SUBMIT}:\n- {}\nSubmit again with every finding.",
                    problems.join("\n- ")
                );
                self.st.outbox.push(tool_result(&call.id, text, true));
                return Ok(None);
            }
            let action = self.stop(
                blocked(
                    "the reviewer's submission does not match the submission schema",
                    "invalid_submission",
                )
                .with_data("problems", problems),
            )?;
            return Ok(Some(action));
        }
        let summary = call
            .args
            .get("summary")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let mut findings: Vec<Value> = call
            .args
            .get("findings")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for finding in &mut findings {
            whole_lines(finding);
        }
        let mut queue: Vec<String> = Vec::new();
        let mut facts: Vec<PathFacts> = Vec::new();
        for finding in &findings {
            let Some(path) = finding.get("path").and_then(Value::as_str) else {
                continue;
            };
            if queue.iter().any(|known| known == path)
                || facts.iter().any(|known| known.path == path)
            {
                continue;
            }
            // A path that cannot name a file of the workspace is not read at all.
            let problem = match path_problem(path) {
                Some(problem) => Some(problem.to_owned()),
                None if queue.len() >= MAX_CHECKED_PATHS => Some(format!(
                    "not checked: the findings of one submission may be in at most \
                     {MAX_CHECKED_PATHS} files"
                )),
                None => None,
            };
            match problem {
                Some(problem) => facts.push(PathFacts {
                    path: path.to_owned(),
                    lines: None,
                    problem: Some(problem),
                }),
                None => queue.push(path.to_owned()),
            }
        }
        self.st.pending = Some(Pending {
            id: call.id,
            summary,
            findings,
            queue,
            facts,
        });
        self.next_locate().map(Some)
    }

    fn next_locate(&mut self) -> Result<Action, ErrorObject> {
        let pending = self
            .st
            .pending
            .as_ref()
            .ok_or_else(|| errors::internal("no submission is being checked"))?;
        if let Some(path) = pending.queue.first() {
            self.st.phase = Phase::Locate;
            return tool_action(
                READ_TOOL,
                args(json!({"path": path, "start_line": 1, "end_line": 1})),
            );
        }
        self.judge_submission()
    }

    fn on_locate(
        &mut self,
        name: &Name,
        result: &Result<ToolOutput, ErrorObject>,
    ) -> Result<Action, ErrorObject> {
        let pending = self
            .st
            .pending
            .as_mut()
            .ok_or_else(|| errors::internal("no submission is being checked"))?;
        if name.as_str() != READ_TOOL || pending.queue.is_empty() {
            return Err(mismatch(READ_TOOL, name));
        }
        let path = pending.queue.remove(0);
        let facts = match result {
            Err(error) if error.code == ErrorCode::NotFound => PathFacts {
                path,
                lines: None,
                problem: Some("the file does not exist in the workspace".into()),
            },
            Err(error) => PathFacts {
                path,
                lines: None,
                problem: Some(format!(
                    "the file could not be read ({}: {})",
                    error.code.as_str(),
                    truncate(&error.message, MAX_CAUSE_BYTES)
                )),
            },
            Ok(output) => line_facts(path, &output.value),
        };
        pending.facts.push(facts);
        self.next_locate()
    }

    fn judge_submission(&mut self) -> Result<Action, ErrorObject> {
        let pending = self
            .st
            .pending
            .take()
            .ok_or_else(|| errors::internal("no submission is being checked"))?;
        let mut valid = Vec::new();
        let mut invalid: Vec<(usize, Value, String)> = Vec::new();
        for (index, finding) in pending.findings.iter().enumerate() {
            match location_problem(finding, &pending.facts) {
                None => valid.push(finding.clone()),
                Some(problem) => invalid.push((index, finding.clone(), problem)),
            }
        }
        let unverified: Vec<Value> = invalid
            .iter()
            .map(|(_, finding, problem)| {
                let mut finding = finding.clone();
                finding["problem"] = Value::String(problem.clone());
                finding
            })
            .collect();
        let output = json!({
            "summary": pending.summary,
            "findings": valid,
            "unverified": unverified,
        });
        if invalid.is_empty() || self.st.corrections >= self.lp.options.max_corrections {
            self.st.phase = Phase::Finish;
            return Ok(Action::finish(output));
        }
        // Sent back for corrections; if the review cannot go on, it ends with this.
        self.st.judged = Some(output);
        self.st.corrections += 1;
        let mut text = format!(
            "error validation_failed: {} of {} findings have invalid locations:",
            invalid.len(),
            pending.findings.len()
        );
        for (index, finding, problem) in &invalid {
            let path = finding.get("path").and_then(Value::as_str).unwrap_or("");
            let line = finding.get("line").cloned().unwrap_or(Value::Null);
            text.push_str(&format!(
                "\n- findings[{index}] ({path}, line {line}): {problem}"
            ));
        }
        text.push_str(&format!(
            "\nCall {SUBMIT} again with the complete list (all findings, the locations corrected)."
        ));
        self.st.outbox.push(tool_result(&pending.id, text, true));
        self.next_call()
    }
}

fn args(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(members) => members,
        _ => Map::new(),
    }
}

/// Why `path` cannot name a file of the workspace, if it cannot: findings are located by
/// workspace-relative paths with `/` separators, so an absolute path, a drive, a backslash, a
/// `..` component or a control character is refused before anything is read.
pub fn path_problem(path: &str) -> Option<&'static str> {
    if path.chars().any(char::is_control) {
        return Some("the path contains control characters");
    }
    if path.len() > MAX_PATH_BYTES {
        return Some("the path is too long");
    }
    let bytes = path.as_bytes();
    if path.starts_with('/')
        || (bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic())
    {
        return Some("the path must be relative to the workspace root");
    }
    if path.contains('\\') {
        return Some("the path must use / as its separator");
    }
    if path.split('/').any(|component| component == "..") {
        return Some("the path must not leave the workspace (a .. component)");
    }
    None
}

/// What a `workspace.read {path, start_line: 1, end_line: 1}` says about a path.
fn line_facts(path: String, value: &Value) -> PathFacts {
    if value.get("encoding").and_then(Value::as_str) == Some("base64") {
        return PathFacts {
            path,
            lines: None,
            problem: Some("the file is not a text file".into()),
        };
    }
    let lines = value
        .get("total_lines")
        .and_then(Value::as_u64)
        .or_else(|| {
            // A read tool without total_lines: count the lines when the content is complete.
            let complete = value.get("truncated").and_then(Value::as_bool) == Some(false)
                && value.get("start_line").is_none();
            value
                .get("content")
                .and_then(Value::as_str)
                .filter(|_| complete)
                .map(|content| content.lines().count() as u64)
        });
    PathFacts {
        path,
        lines,
        problem: None,
    }
}

/// `line` and `end_line` of a finding as integers: the submission schema types them as
/// integers, which JSON Schema lets a number such as `12.0` be. Such a number within
/// [`MAX_LINE`] becomes the integer it stands for, so the location checks read it and the
/// output carries integers.
fn whole_lines(finding: &mut Value) {
    for member in ["line", "end_line"] {
        let Some(value) = finding.get(member) else {
            continue;
        };
        if value.is_u64() {
            continue;
        }
        if let Some(number) = value.as_f64() {
            if number.fract() == 0.0 && (1.0..=MAX_LINE as f64).contains(&number) {
                // Exact: an integral f64 up to 2^53 converts without loss.
                finding[member] = json!(number as u64);
            }
        }
    }
}

/// Why the location of a finding is invalid, if it is.
fn location_problem(finding: &Value, facts: &[PathFacts]) -> Option<String> {
    let Some(path) = finding.get("path").and_then(Value::as_str) else {
        return Some("the finding has no path".into());
    };
    let Some(line) = finding.get("line").and_then(Value::as_u64) else {
        return Some("line is not a whole number from 1".into());
    };
    let end = match finding.get("end_line") {
        None => None,
        Some(value) => match value.as_u64() {
            Some(end) => Some(end),
            None => return Some("end_line is not a whole number from 1".into()),
        },
    };
    let Some(facts) = facts.iter().find(|facts| facts.path == path) else {
        return Some("the file was not checked".into());
    };
    if let Some(problem) = &facts.problem {
        return Some(problem.clone());
    }
    if let Some(end) = end {
        if end < line {
            return Some(format!("end_line {end} is before line {line}"));
        }
    }
    // Over the read tool's limit the line count is unknown: the file exists, which is all that
    // can be checked.
    let total = facts.lines?;
    let last = end.unwrap_or(line);
    if last > total {
        let which = if end.is_some() { "end_line" } else { "line" };
        return Some(format!(
            "{which} {last} is past the end of the file ({total} lines)"
        ));
    }
    None
}
