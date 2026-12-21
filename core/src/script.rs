//! Controllers written as straight-line async code ("write the loop directly").
//!
//! ```
//! use reins_core::script::{self, ScriptContext};
//! use serde_json::json;
//!
//! let repair = script::controller(|ctx: ScriptContext| async move {
//!     let task = ctx.task()["task"].clone();
//!     let mut feedback = serde_json::Value::Null;
//!     for attempt in 1..=2 {
//!         let proposal = ctx.model("coder", json!({"task": task, "feedback": feedback})).await?;
//!         let report = ctx.tool("check_patch", json!({"patch": proposal["patch"]})).await?;
//!         if report.value["passed"] == true {
//!             return ctx.success(json!({"patch": proposal["patch"], "attempts": attempt}));
//!         }
//!         feedback = report.value["failure"].clone();
//!     }
//!     ctx.blocked("check_patch still fails", json!({"failure": feedback}))
//! });
//! # let _ = repair;
//! ```
//!
//! This module is the reference implementation of section 6.8 of the protocol specification
//! (`protocol/README.md`, revision 1.4), "Script controllers and the journal". The Go, Python and
//! TypeScript bindings implement the same section, and every one of them replays the fixtures of
//! `protocol/fixtures/journal/` with the reference script `journal-echo` in its tests
//! (`core/tests/script_fixtures.rs` here), so a journal written by one language is read by the
//! others.
//!
//! # How it works: deterministic journal replay
//!
//! A script controller is an ordinary [`Controller`]: it receives decide calls and returns
//! decisions, and it has no privilege the engine would not grant a worker. The controller state
//! holds a **journal**: one entry per completed action, recording what the script asked for and
//! the outcome. On every decide call the controller appends the outcome of the previous action to
//! the journal and runs the script **from the beginning**: each `ctx.model`, `ctx.tool`,
//! `ctx.input`, `ctx.checkpoint`, `ctx.spawn` or `ctx.join` that has a journal entry returns the
//! recorded outcome at once;
//! the first one without an entry becomes the decision's action, and the script is suspended
//! there (its future is dropped). When the script returns, its result becomes `finish` or `fail`.
//! Because the journal is part of the state, which the engine stores with every accepted
//! decision, a script survives crashes, approvals that take a week and moves between processes
//! exactly like any other controller.
//!
//! The state is `{"journal": [...], "pending"?: {...}}` and nothing else (section 6.8.2): an entry
//! is the controller event that answered an action plus `args`, the digest of what was asked for
//! (section 6.8.4: SHA-256 of the RFC 8785 form of the arguments; a tool on a named workspace adds
//! the member `"\u0000workspace"`; `input` hashes `{"prompt"}` and its `"schema"` when given;
//! `checkpoint` hashes `{"label"}`; `spawn` hashes `{"children"}` and `join` `{"runs"}`, or `{}`
//! without runs). [`action_digest`] computes it.
//!
//! # The determinism rule
//!
//! Given the same task input and the same outcomes, a script must ask for the same actions in the
//! same order with the same arguments. Concretely, a script must not branch on the clock, random
//! numbers, environment variables, files, network responses or any other source that the engine
//! does not record; everything it learns must come from `ctx`. When a replay asks for something
//! different from what the journal records, the decide call fails with `internal`, `data.reason`
//! `not_deterministic` and `data.step` the journal index ("the script is not deterministic …"),
//! and the run fails with `controller_failed`, instead of silently continuing from a wrong
//! position.
//!
//! A script must also await nothing but `ctx` futures: the controller polls the script once with
//! a no-op waker, so a script that awaits a timer, a channel or I/O never reaches its next action
//! and the decide call fails with `data.reason` `awaited_outside`.
//!
//! # Errors
//!
//! Every error [`ScriptController::decide_now`] returns has code `internal` and a `data.reason`
//! (section 6.8.7), one of [`ScriptErrorReason`]: `not_deterministic` (with `data.step`),
//! `unexpected_event`, `bad_journal`, `bad_arguments`, `awaited_outside` and `journal_limit` (with
//! `data.limit` and `data.size`). Messages are for people and not normative. Arguments that
//! cannot be hashed (not a JSON object or `null`), a name or workspace ID that is not valid, an
//! input schema that is not a schema, a `spawn` without children or with a child that is not a
//! child specification (section 6.4), or a `join` whose runs are empty or name a run twice are
//! `bad_arguments`: the decide call fails, the script does not see an error it could catch.
//!
//! # Cost
//!
//! Replaying from the start makes the n-th decision re-run the n-1 steps before it in memory:
//! O(n²) script work over a run of n steps, but no effect is ever executed twice (outcomes come
//! from the journal) and nothing is sent anywhere. For the step counts that budgets allow (tens
//! to hundreds) this is negligible next to a single model call.
//!
//! # The journal bound
//!
//! The journal grows with every action and travels in every decide request, so it is bounded:
//! the RFC 8785 length of the state a decision writes is at most [`DEFAULT_JOURNAL_LIMIT`] bytes
//! (1 MiB) by default. [`ScriptController::with_journal_limit`] changes it, clamped into
//! [`MIN_JOURNAL_LIMIT`]`..=`[`MAX_JOURNAL_LIMIT`] (1 KiB to 8 MiB). A decision that would make
//! the state longer fails the decide call with `data.reason` `journal_limit`, which fails the run
//! with `controller_failed`. Large model outputs and tool values count in full, and so do the
//! results of a `join`, with the children's outputs, diffs and evidence: a script that joins large
//! outputs needs a larger bound, or joins fewer children at a time.
//!
//! # Child runs
//!
//! [`ScriptContext::spawn`] creates child runs and [`ScriptContext::join`] waits for them
//! (capability `children`, section 6.8.9 and 10.11). Both are journaled like the other actions.
//! The runtime derives the run IDs of the children from the `spawn` (`<effect>/<key>`), so a replay
//! returns the IDs the journal recorded, and a script may name them in a later `join`. A refusal,
//! for example `validation_failed` with `data.reason` `fan_out`, is the action's error, which the
//! script sees and may handle.
//!
//! # Tools of MCP servers that ask for input
//!
//! [`ScriptContext::mcp_call`] calls the tool `mcp.<server>.<tool>` and, while the call fails with
//! `tool_failed` and `data.reason` `input_required`, answers the server's requests: an elicitation
//! with an `input` action, a sampling request with a `model` action, then the companion tool
//! `mcp.<server>` with the continuation and the responses (section 6.8.8). It answers at most
//! [`DEFAULT_MCP_ROUNDS`] rounds; [`ScriptContext::mcp_call_with_rounds`] sets another number,
//! clamped into `1..=`[`MAX_MCP_ROUNDS`].
//!
//! # Structured model calls
//!
//! [`ScriptContext::structured`] asks a model role for one JSON value that satisfies a schema
//! (section 7.7, revision 1.4): the request is `{"messages": [{"role": "user", "content": <the RFC
//! 8785 JSON of the fields>}], "structured": {"name", "schema"}}`, journaled as an ordinary `model`
//! entry (section 6.8.3), and the result is the output's `structured`. Every binding builds the
//! same request, so the journals of one binding replay in another.
//!
//! # Run information
//!
//! With the capability `run_info` (revision 1.4) every decide request carries the run's tools,
//! the chat features of each model role, `verify`, `grants` and the controller's `options`
//! (section 6.1). [`ScriptContext::run_info`] returns it; [`ScriptContext::tools`],
//! [`ScriptContext::verify_require`] and [`ScriptContext::features`] read parts of it. Like the
//! task input it is not journaled (section 6.8.1): a replay reads the run information of the
//! request being decided.
//!
//! # What a script can use
//!
//! The script controller negotiates `emit`, `input`, `checkpoint`, `workspaces`, `children` and
//! `run_info` besides the base capabilities. It does not negotiate `signal` (a signal's arrival is
//! not part of the journal), `verify` (a `finish` that the verification gate rejects fails the run
//! with `verification_failed`) or `deadline` (a script decides at once).

use std::future::Future;
use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};

use async_trait::async_trait;
use reins_protocol::capability::{Capability, CapabilitySet};
use reins_protocol::common::{BoundEvidence, ChatFeatureSet, JsonSchema, ToolSpec};
use reins_protocol::controller::RunInfo as WireRunInfo;
use reins_protocol::controller::{
    Action, ChildResult, ChildSpec, ControllerEvent, Joined, Spawned, SpawnedChild, ToolOutput,
};
use reins_protocol::ident::{Digest, Name, RunId, WorkspaceId};
use reins_protocol::schema::Definition;
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::{json, Map, Value};

use crate::controller::{Controller, DecideCall, Decision};
use crate::hash::{args_hash, canonical_json};

/// The default bound of the state a script controller writes: 1 MiB, measured as the length of
/// its RFC 8785 form (section 6.8.7).
pub const DEFAULT_JOURNAL_LIMIT: usize = 1 << 20;

/// The smallest journal bound [`ScriptController::with_journal_limit`] sets: 1 KiB.
pub const MIN_JOURNAL_LIMIT: usize = 1 << 10;

/// The largest journal bound [`ScriptController::with_journal_limit`] sets: 8 MiB.
pub const MAX_JOURNAL_LIMIT: usize = 8 << 20;

/// The rounds of input [`ScriptContext::mcp_call`] answers before it gives up (section 6.8.8).
pub const DEFAULT_MCP_ROUNDS: usize = 8;

/// The most rounds of input [`ScriptContext::mcp_call_with_rounds`] answers.
pub const MAX_MCP_ROUNDS: usize = 64;

/// What a script returns: how the run ends.
#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    /// `finish` with this output, for the run's default workspace or the one named.
    Success {
        /// The run's structured output.
        output: Value,
        /// The workspace that holds the candidate revision (capability `workspaces`).
        workspace: Option<WorkspaceId>,
    },
    /// `fail` with this error.
    Fail(ErrorObject),
}

/// The result of a script. An `Err` (for example from `?` on a failed action) fails the run
/// with `blocked`, the error being `data.cause`.
pub type ScriptResult = Result<Outcome, ErrorObject>;

/// Why a script controller refused a decide call: the `data.reason` of the `internal` error it
/// returns (specification section 6.8.7).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScriptErrorReason {
    /// A replayed action differs from the journal entry at `data.step`, or the script ended
    /// before the end of its journal (`data.step` is then the first entry it did not reach).
    NotDeterministic,
    /// The event does not answer the pending action: a `start` while an action is pending, an
    /// event of another type or name, or an event when nothing is pending (other than a `finish`
    /// the verification gate rejected).
    UnexpectedEvent,
    /// The state is not a script's state: a member other than `journal` and `pending`, a
    /// `journal` that is not an array of entries, a `pending` that is not an action, or an
    /// entry whose outcome cannot be read.
    BadJournal,
    /// The script asked for an action whose arguments cannot be hashed (not a JSON object or
    /// `null`), or named a model role, tool, workspace or custom event with a value that is not
    /// one, or gave an input schema that is not a schema.
    BadArguments,
    /// The script awaited something other than its context.
    AwaitedOutside,
    /// The state the decision would write is longer than the journal bound (`data.limit`,
    /// `data.size`, both in bytes of the RFC 8785 form).
    JournalLimit,
}

impl ScriptErrorReason {
    /// Every reason, in the order of the specification.
    pub const ALL: &'static [ScriptErrorReason] = &[
        ScriptErrorReason::NotDeterministic,
        ScriptErrorReason::UnexpectedEvent,
        ScriptErrorReason::BadJournal,
        ScriptErrorReason::BadArguments,
        ScriptErrorReason::AwaitedOutside,
        ScriptErrorReason::JournalLimit,
    ];

    /// The value of `data.reason`.
    pub const fn as_str(self) -> &'static str {
        match self {
            ScriptErrorReason::NotDeterministic => "not_deterministic",
            ScriptErrorReason::UnexpectedEvent => "unexpected_event",
            ScriptErrorReason::BadJournal => "bad_journal",
            ScriptErrorReason::BadArguments => "bad_arguments",
            ScriptErrorReason::AwaitedOutside => "awaited_outside",
            ScriptErrorReason::JournalLimit => "journal_limit",
        }
    }

    /// The reason of an error a script controller returned: its code is `internal` and its
    /// `data.reason` one of the reasons.
    pub fn of(error: &ErrorObject) -> Option<Self> {
        if error.code != ErrorCode::Internal {
            return None;
        }
        let reason = error.data_member("reason")?.as_str()?;
        Self::ALL
            .iter()
            .copied()
            .find(|known| known.as_str() == reason)
    }
}

/// The `internal` error of a script controller, with `data.reason` and the other members.
fn script_error(
    reason: ScriptErrorReason,
    message: String,
    mut data: Map<String, Value>,
) -> ErrorObject {
    data.insert("reason".to_owned(), json!(reason.as_str()));
    let mut error = ErrorObject::new(ErrorCode::Internal, message);
    error.data = Some(data);
    error
}

fn not_deterministic(step: usize, message: String) -> ErrorObject {
    script_error(
        ScriptErrorReason::NotDeterministic,
        format!("the script is not deterministic: {message}"),
        Map::from_iter([("step".to_owned(), json!(step))]),
    )
}

fn bad_arguments(message: String) -> ErrorObject {
    script_error(ScriptErrorReason::BadArguments, message, Map::new())
}

fn bad_journal(message: impl Into<String>) -> ErrorObject {
    script_error(ScriptErrorReason::BadJournal, message.into(), Map::new())
}

fn unexpected_event(message: String) -> ErrorObject {
    script_error(ScriptErrorReason::UnexpectedEvent, message, Map::new())
}

/// The object whose digest is the `args` of a journal entry for `action` (section 6.8.4).
fn keyed_args(action: &Action) -> Option<Map<String, Value>> {
    match action {
        Action::Model { args, .. } => Some(args.clone()),
        Action::Tool {
            args, workspace, ..
        } => {
            let mut keyed = args.clone();
            if let Some(workspace) = workspace {
                keyed.insert("\u{0}workspace".to_owned(), json!(workspace));
            }
            Some(keyed)
        }
        Action::Input { prompt, schema, .. } => {
            let mut keyed = Map::from_iter([("prompt".to_owned(), json!(prompt))]);
            if let Some(schema) = schema {
                keyed.insert("schema".to_owned(), schema.as_value().clone());
            }
            Some(keyed)
        }
        Action::Checkpoint { label } => Some(Map::from_iter([("label".to_owned(), json!(label))])),
        Action::Spawn { children } => {
            Some(Map::from_iter([("children".to_owned(), json!(children))]))
        }
        Action::Join { runs: None } => Some(Map::new()),
        Action::Join { runs: Some(runs) } => {
            Some(Map::from_iter([("runs".to_owned(), json!(runs))]))
        }
        Action::Finish { .. } | Action::Fail { .. } => None,
    }
}

/// The `args` digest a journal records for an action (section 6.8.4): SHA-256 of the RFC 8785
/// form of the action's arguments, with `"\u0000workspace"` added for a tool on a named
/// workspace; `{"prompt"}`, plus `"schema"` when one is given, for `input`; `{"label"}` (`null`
/// without a label) for `checkpoint`; `{"children"}` for `spawn`; `{"runs"}`, or `{}` without
/// runs, for `join`. `None` for an action a journal does not record (`finish`, `fail`).
pub fn action_digest(action: &Action) -> Option<Digest> {
    keyed_args(action).map(|keyed| args_hash(&keyed))
}

/// The length in bytes of the RFC 8785 form of a state: what the journal bound measures.
pub fn journal_size(state: &Map<String, Value>) -> usize {
    canonical_json(&Value::Object(state.clone())).len()
}

/// One action the script asked for, as recorded in the journal.
#[derive(Clone, Debug, PartialEq)]
struct Request {
    kind: &'static str,
    name: Option<String>,
    args: String,
    action: Action,
}

impl Request {
    fn new(action: Action) -> Self {
        let (kind, name) = match &action {
            Action::Model { name, .. } => ("model", Some(name.to_string())),
            Action::Tool { name, .. } => ("tool", Some(name.to_string())),
            Action::Input { .. } => ("input", None),
            Action::Spawn { .. } => ("spawn", None),
            Action::Join { .. } => ("join", None),
            _ => ("checkpoint", None),
        };
        let args = action_digest(&action)
            .expect("a script asks only for actions a journal records")
            .to_string();
        Request {
            kind,
            name,
            args,
            action,
        }
    }

    fn pending(&self) -> Value {
        let mut pending = Map::from_iter([("type".to_owned(), json!(self.kind))]);
        if let Some(name) = &self.name {
            pending.insert("name".to_owned(), json!(name));
        }
        pending.insert("args".to_owned(), json!(self.args));
        Value::Object(pending)
    }
}

/// The outcome a journal entry records.
struct Recorded {
    value: Value,
    evidence: Option<Vec<BoundEvidence>>,
}

#[derive(Default)]
struct Replay {
    journal: Vec<Value>,
    cursor: usize,
    /// The first action without an outcome.
    requested: Option<Request>,
    /// Custom events emitted after the last journaled outcome.
    emits: Vec<(Name, Option<Value>)>,
    /// Why the replay cannot continue. The first reason is kept.
    broken: Option<ErrorObject>,
}

impl Replay {
    fn break_with(&mut self, error: ErrorObject) {
        if self.broken.is_none() {
            self.broken = Some(error);
        }
    }
}

/// What a script receives. Cloning it is cheap; every clone drives the same replay.
#[derive(Clone)]
pub struct ScriptContext {
    input: Arc<Value>,
    run: Arc<str>,
    run_info: Option<Arc<WireRunInfo>>,
    replay: Arc<Mutex<Replay>>,
}

impl std::fmt::Debug for ScriptContext {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ScriptContext")
            .field("run", &self.run)
            .finish_non_exhaustive()
    }
}

/// The arguments of a model or tool call as an object: `null` is `{}` (section 6.8.4).
fn object(args: Value, what: &str) -> Result<Map<String, Value>, ErrorObject> {
    match args {
        Value::Object(map) => Ok(map),
        Value::Null => Ok(Map::new()),
        other => Err(bad_arguments(format!(
            "the arguments of {what} must be a JSON object, not {other}"
        ))),
    }
}

/// `text` in double quotes, for a message: printable ASCII as it is, `\0`, `\t`, `\r`, `\n`, `\\`
/// and `\"` escaped, every other character as `\u{hex}`. The bindings quote the same way, so the
/// languages write the same message; `{:?}` depends on the Unicode tables of the toolchain.
fn quoted(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for character in text.chars() {
        match character {
            '\0' => out.push_str("\\0"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            '\n' => out.push_str("\\n"),
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            ' '..='~' => out.push(character),
            other => out.push_str(&format!("\\u{{{:x}}}", u32::from(other))),
        }
    }
    out.push('"');
    out
}

/// The JSON of `value` [`quoted`] for a message: its first 80 characters, and `…` when there are
/// more.
fn quoted_start(value: &Value) -> String {
    let written = value.to_string();
    let start: String = written.chars().take(80).collect();
    let more = if start.len() < written.len() {
        "\u{2026}"
    } else {
        ""
    };
    format!("{}{more}", quoted(&start))
}

fn parse_name(text: &str) -> Result<Name, ErrorObject> {
    text.parse()
        .map_err(|_| bad_arguments(format!("{} is not a valid name", quoted(text))))
}

fn parse_workspace(text: &str) -> Result<WorkspaceId, ErrorObject> {
    text.parse()
        .map_err(|_| bad_arguments(format!("{} is not a workspace ID", quoted(text))))
}

/// What a journal entry records, or why it cannot be read.
fn read_entry(
    entry: &Value,
    position: usize,
) -> Result<Result<Recorded, ErrorObject>, ErrorObject> {
    if let Some(error) = entry.get("error").filter(|error| !error.is_null()) {
        return match serde_json::from_value::<ErrorObject>(error.clone()) {
            Ok(error) => Ok(Err(error)),
            Err(_) => Err(bad_journal(format!(
                "journal entry {position} holds an unreadable error"
            ))),
        };
    }
    let evidence = match entry.get("evidence").filter(|evidence| !evidence.is_null()) {
        None => None,
        Some(evidence) => Some(
            serde_json::from_value::<Vec<BoundEvidence>>(evidence.clone()).map_err(|_| {
                bad_journal(format!(
                    "journal entry {position} holds unreadable evidence"
                ))
            })?,
        ),
    };
    Ok(Ok(Recorded {
        value: entry.get("value").cloned().unwrap_or(Value::Null),
        evidence,
    }))
}

impl ScriptContext {
    fn lock(&self) -> MutexGuard<'_, Replay> {
        self.replay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The task input, identical in every replay.
    pub fn task(&self) -> &Value {
        &self.input
    }

    /// The run's ID.
    pub fn run(&self) -> &str {
        &self.run
    }

    /// The run information of the request being decided (capability `run_info`, section 6.1);
    /// `None` when the request carries none. Not journaled, like the task input.
    pub fn run_info(&self) -> Option<&WireRunInfo> {
        self.run_info.as_deref()
    }

    /// The run's tools, from the run information; empty without it.
    pub fn tools(&self) -> &[ToolSpec] {
        self.run_info().map_or(&[], |info| info.tools.as_slice())
    }

    /// The checks the verification gate requires (`verify.require`), from the run information;
    /// empty without it or without `verify`.
    pub fn verify_require(&self) -> &[Name] {
        self.run_info().map_or(&[], WireRunInfo::verify_require)
    }

    /// The chat features of the model role `role`, from the run information; `None` without it
    /// or for a role the run does not configure.
    pub fn features(&self, role: &str) -> Option<ChatFeatureSet> {
        self.run_info()?.features(role)
    }

    /// Stop the replay with `error` (the decide call fails with it) and never resume.
    async fn refuse<T>(&self, error: ErrorObject) -> T {
        self.lock().break_with(error);
        std::future::pending().await
    }

    /// The journaled outcome of the next action, or suspension at this action.
    async fn perform(&self, request: Request) -> Result<Recorded, ErrorObject> {
        let recorded = {
            let mut replay = self.lock();
            if replay.broken.is_some() || replay.requested.is_some() {
                None
            } else if let Some(entry) = replay.journal.get(replay.cursor).cloned() {
                let position = replay.cursor;
                replay.cursor += 1;
                let recorded_type = entry.get("type").and_then(Value::as_str);
                let recorded_name = entry.get("name").and_then(Value::as_str);
                let recorded_args = entry.get("args").and_then(Value::as_str);
                let same = recorded_type == Some(request.kind)
                    && recorded_name == request.name.as_deref()
                    && recorded_args == Some(request.args.as_str());
                if !same {
                    replay.break_with(not_deterministic(
                        position,
                        format!(
                            "step {} asked for {} {} with arguments {}, but the journal records {} {} with arguments {}",
                            position + 1,
                            request.kind,
                            request.name.as_deref().unwrap_or("-"),
                            request.args,
                            recorded_type.unwrap_or("?"),
                            recorded_name.unwrap_or("-"),
                            recorded_args.unwrap_or("?"),
                        ),
                    ));
                    None
                } else {
                    match read_entry(&entry, position) {
                        Ok(outcome) => Some(outcome),
                        Err(error) => {
                            replay.break_with(error);
                            None
                        }
                    }
                }
            } else {
                replay.requested = Some(request);
                None
            }
        };
        match recorded {
            Some(outcome) => outcome,
            // Suspended here: the controller drops the future after this poll.
            None => std::future::pending().await,
        }
    }

    /// Ask the model role `role`; the complete output.
    pub async fn model(&self, role: &str, args: Value) -> Result<Value, ErrorObject> {
        let action = match (parse_name(role), object(args, "a model call")) {
            (Ok(name), Ok(args)) => Action::Model { name, args },
            (Err(error), _) | (_, Err(error)) => return self.refuse(error).await,
        };
        Ok(self.perform(Request::new(action)).await?.value)
    }

    /// Ask the model role `role` for one JSON value that satisfies `schema` (section 7.7,
    /// revision 1.4); the output's `structured`.
    ///
    /// The request is `{"messages": [{"role": "user", "content": <the RFC 8785 JSON of
    /// fields>}], "structured": {"name": name, "schema": schema}}`, journaled as an ordinary
    /// `model` entry. A name that is not valid, or a schema that is neither an object nor a
    /// boolean, is `bad_arguments`. An output without `structured` is `model_failed` with
    /// `data.reason` `no_structured_output`, as the runtime answers a provider that wrote none.
    /// So is a `structured` of `null`, as in every binding (section 6.8.3), even where the schema
    /// admits it: a script that must receive `null` asks for an object that wraps it.
    pub async fn structured(
        &self,
        role: &str,
        name: &str,
        fields: Value,
        schema: Value,
    ) -> Result<Value, ErrorObject> {
        if let Err(error) = parse_name(name) {
            return self.refuse(error).await;
        }
        if !matches!(schema, Value::Object(_) | Value::Bool(_)) {
            return self
                .refuse(bad_arguments(format!(
                    "the schema of the structured call {name} must be a JSON object or a boolean"
                )))
                .await;
        }
        let args = structured_request(&fields, name, schema);
        let output = self.model(role, args).await?;
        match output.get("structured") {
            Some(value) if !value.is_null() => Ok(value.clone()),
            _ => Err(ErrorObject::new(
                ErrorCode::ModelFailed,
                format!("the model role {role} answered the structured call {name} without a structured value"),
            )
            .with_data("reason", "no_structured_output")),
        }
    }

    /// Execute the tool `name` on the run's default workspace; its value and evidence.
    pub async fn tool(&self, name: &str, args: Value) -> Result<ToolOutput, ErrorObject> {
        self.tool_on(None, name, args).await
    }

    /// Execute the tool `name` on the workspace `workspace` (capability `workspaces`).
    pub async fn tool_in(
        &self,
        workspace: &str,
        name: &str,
        args: Value,
    ) -> Result<ToolOutput, ErrorObject> {
        match parse_workspace(workspace) {
            Ok(workspace) => self.tool_on(Some(workspace), name, args).await,
            Err(error) => self.refuse(error).await,
        }
    }

    async fn tool_on(
        &self,
        workspace: Option<WorkspaceId>,
        name: &str,
        args: Value,
    ) -> Result<ToolOutput, ErrorObject> {
        // The workspace is part of what is asked for: its ID is hashed with the arguments.
        let action = match (parse_name(name), object(args, "a tool call")) {
            (Ok(name), Ok(args)) => Action::Tool {
                name,
                args,
                workspace,
            },
            (Err(error), _) | (_, Err(error)) => return self.refuse(error).await,
        };
        let recorded = self.perform(Request::new(action)).await?;
        Ok(ToolOutput {
            value: recorded.value,
            evidence: recorded.evidence,
        })
    }

    /// Ask the host for information and suspend until it answers (capability `input`).
    pub async fn input(&self, prompt: &str) -> Result<Value, ErrorObject> {
        self.ask(prompt, None).await
    }

    /// Ask the host for information that satisfies `schema` (a JSON Schema: an object or a
    /// boolean) and suspend until it answers (capability `input`). The schema is part of what is
    /// asked for: it is hashed with the prompt.
    pub async fn input_with_schema(
        &self,
        prompt: &str,
        schema: Value,
    ) -> Result<Value, ErrorObject> {
        // `JsonSchema::new` consumes what it refuses, and its error quotes with `{:?}`.
        let shown = (!schema.is_object() && !schema.is_boolean()).then(|| quoted_start(&schema));
        match JsonSchema::new(schema) {
            Ok(schema) => self.ask(prompt, Some(schema)).await,
            Err(_) => {
                let shown = shown.unwrap_or_default();
                self.refuse(bad_arguments(format!(
                    "the schema of an input: invalid JSON Schema {shown}: expected a JSON object or a boolean"
                )))
                .await
            }
        }
    }

    async fn ask(&self, prompt: &str, schema: Option<JsonSchema>) -> Result<Value, ErrorObject> {
        let action = Action::Input {
            prompt: prompt.to_owned(),
            schema,
            deadline_ms: None,
        };
        Ok(self.perform(Request::new(action)).await?.value)
    }

    /// Record an explicit recovery point (capability `checkpoint`).
    pub async fn checkpoint(&self, label: Option<&str>) -> Result<(), ErrorObject> {
        let action = Action::Checkpoint {
            label: label.map(str::to_owned),
        };
        self.perform(Request::new(action)).await?;
        Ok(())
    }

    /// Create child runs (capability `children`, sections 6.8.9 and 10.11): the key and run ID of
    /// each, in the order of `children`. It does not wait for them; [`join`](Self::join) does. A
    /// refusal, such as `validation_failed`, is the error. An empty `children`, or a child that the
    /// schema of a child specification refuses (section 6.4: for example a budget member below its
    /// minimum, or a grant named twice), fails the decide call (`bad_arguments`).
    pub async fn spawn(&self, children: Vec<ChildSpec>) -> Result<Vec<SpawnedChild>, ErrorObject> {
        if children.is_empty() {
            return self
                .refuse(bad_arguments(
                    "a spawn creates at least one child".to_owned(),
                ))
                .await;
        }
        for (index, child) in children.iter().enumerate() {
            let problem = match serde_json::to_value(child) {
                Ok(value) => Definition::CHILD_SPEC
                    .validate(&value)
                    .err()
                    .map(|issues| issues.first().map(ToString::to_string).unwrap_or_default()),
                Err(error) => Some(error.to_string()),
            };
            if let Some(problem) = problem {
                return self
                    .refuse(bad_arguments(format!(
                        "the child {index} of a spawn is not a child specification: {problem}"
                    )))
                    .await;
            }
        }
        let recorded = self
            .perform(Request::new(Action::Spawn { children }))
            .await?;
        match serde_json::from_value::<Spawned>(recorded.value) {
            Ok(spawned) => Ok(spawned.children),
            Err(error) => {
                self.refuse(bad_journal(format!(
                    "a spawn entry does not hold the children of a spawn: {error}"
                )))
                .await
            }
        }
    }

    /// Wait for child runs to end (capability `children`, sections 6.8.9 and 10.11): their
    /// results, in the order of their spawns. `None` waits for every child that has not been
    /// joined. A refusal, such as `validation_failed` with `data.reason` `not_a_child`, is the
    /// error; a child that failed or was cancelled is a result, not an error. Runs that are empty
    /// or name a run twice fail the decide call (`bad_arguments`).
    pub async fn join(&self, runs: Option<Vec<RunId>>) -> Result<Vec<ChildResult>, ErrorObject> {
        if let Some(runs) = &runs {
            if runs.is_empty() {
                return self
                    .refuse(bad_arguments(
                        "a join that names runs names at least one".to_owned(),
                    ))
                    .await;
            }
            let mut seen = std::collections::BTreeSet::new();
            if let Some(twice) = runs.iter().find(|run| !seen.insert(run.as_str())) {
                return self
                    .refuse(bad_arguments(format!(
                        "the join names the run {twice} twice"
                    )))
                    .await;
            }
        }
        let recorded = self.perform(Request::new(Action::Join { runs })).await?;
        match serde_json::from_value::<Joined>(recorded.value) {
            Ok(joined) => Ok(joined.children),
            Err(error) => {
                self.refuse(bad_journal(format!(
                    "a join entry does not hold the results of a join: {error}"
                )))
                .await
            }
        }
    }

    /// Call the tool `tool` of the MCP server `server` (the tool `mcp.<server>.<tool>`) and answer
    /// the input it asks for, at most [`DEFAULT_MCP_ROUNDS`] rounds (section 6.8.8). See
    /// [`mcp_call_with_rounds`](Self::mcp_call_with_rounds).
    pub async fn mcp_call(
        &self,
        server: &str,
        tool: &str,
        args: Value,
    ) -> Result<ToolOutput, ErrorObject> {
        self.mcp_call_with_rounds(server, tool, args, DEFAULT_MCP_ROUNDS)
            .await
    }

    /// Call the tool `mcp.<server>.<tool>` with `args` and, while it fails with `tool_failed` and
    /// `data.reason` `input_required`, answer one round: each request of `data.input_requests`,
    /// in RFC 8785 order of its key, is an `input` action (`elicitation`, with its `prompt` and
    /// `schema`) or a `model` action (`sampling`, on its `role` with its `request`), and the
    /// responses go to the companion tool `mcp.<server>` with `data.continuation`. The outcome
    /// that ends the loop is returned: the tool's value, its error (an `input_required` whose
    /// requests cannot be read included), or the error of an `input` or `model` action. After
    /// `max_rounds` rounds (clamped into `1..=`[`MAX_MCP_ROUNDS`]) a server that still asks ends
    /// the call with `blocked`. Every step is an ordinary journaled action.
    pub async fn mcp_call_with_rounds(
        &self,
        server: &str,
        tool: &str,
        args: Value,
        max_rounds: usize,
    ) -> Result<ToolOutput, ErrorObject> {
        let rounds = max_rounds.clamp(1, MAX_MCP_ROUNDS);
        let companion = format!("mcp.{server}");
        let mut outcome = self.tool(&format!("{companion}.{tool}"), args).await;
        let mut answered = 0;
        loop {
            let Err(error) = &outcome else {
                return outcome;
            };
            let data = match (&error.code, &error.data) {
                (ErrorCode::ToolFailed, Some(data))
                    if data.get("reason").and_then(Value::as_str) == Some("input_required") =>
                {
                    data
                }
                _ => return outcome,
            };
            if answered == rounds {
                return Err(ErrorObject::new(
                    ErrorCode::Blocked,
                    format!("the MCP server {server} kept asking for input after {rounds} rounds"),
                ));
            }
            let Some((continuation, requests)) = input_requests(data) else {
                return outcome;
            };
            let mut responses = Map::new();
            for (key, request) in requests {
                let response = match request {
                    InputRequest::Elicitation {
                        prompt,
                        schema: None,
                    } => self.input(&prompt).await?,
                    InputRequest::Elicitation {
                        prompt,
                        schema: Some(schema),
                    } => self.input_with_schema(&prompt, schema).await?,
                    InputRequest::Sampling { role, request } => self.model(&role, request).await?,
                };
                responses.insert(key, response);
            }
            answered += 1;
            let args = json!({"continuation": continuation, "responses": responses});
            outcome = self.tool(&companion, args).await;
        }
    }

    /// Publish a custom event with the next decision (capability `emit`). Events emitted while
    /// replaying recorded steps were published when those steps were decided and are not
    /// repeated. A name that is not a valid name fails the decide call (`bad_arguments`).
    pub fn emit(&self, name: &str, data: Option<Value>) {
        let mut replay = self.lock();
        let name = match parse_name(name) {
            Ok(name) => name,
            Err(error) => return replay.break_with(error),
        };
        if replay.cursor == replay.journal.len()
            && replay.requested.is_none()
            && replay.broken.is_none()
        {
            replay.emits.push((name, data));
        }
    }

    /// End the run with `finish` and this output.
    pub fn success(&self, output: Value) -> ScriptResult {
        Ok(Outcome::Success {
            output,
            workspace: None,
        })
    }

    /// End the run with `finish` for the candidate in the workspace `workspace`. A value that is
    /// not a workspace ID fails the decide call (`bad_arguments`).
    pub fn success_in(&self, workspace: &str, output: Value) -> ScriptResult {
        let workspace = parse_workspace(workspace).inspect_err(|error| {
            self.lock().break_with(error.clone());
        })?;
        Ok(Outcome::Success {
            output,
            workspace: Some(workspace),
        })
    }

    /// Give up: `fail` with `blocked`, this message and `data` (an object becomes `data`;
    /// `null` means none; any other value becomes `data.detail`).
    pub fn blocked(&self, reason: &str, data: Value) -> ScriptResult {
        let mut error = ErrorObject::new(ErrorCode::Blocked, reason);
        error.data = match data {
            Value::Null => None,
            Value::Object(members) => Some(members),
            other => Some(Map::from_iter([("detail".to_owned(), other)])),
        };
        Ok(Outcome::Fail(error))
    }

    /// `fail` with this error.
    pub fn fail(&self, error: ErrorObject) -> ScriptResult {
        Ok(Outcome::Fail(error))
    }
}

/// One request of an MCP server's `input_required` failure (section 6.8.8).
enum InputRequest {
    /// Answered by an `input` action.
    Elicitation {
        prompt: String,
        schema: Option<Value>,
    },
    /// Answered by a `model` action.
    Sampling { role: String, request: Value },
}

/// The continuation and the requests of an `input_required` failure, in RFC 8785 order of their
/// keys (UTF-16 code units), or `None` when they cannot be read.
fn input_requests(data: &Map<String, Value>) -> Option<(String, Vec<(String, InputRequest)>)> {
    let continuation = data.get("continuation")?.as_str()?.to_owned();
    let requests = data.get("input_requests")?.as_object()?;
    if requests.is_empty() {
        return None;
    }
    let mut read = Vec::with_capacity(requests.len());
    for (key, request) in requests {
        let request = request.as_object()?;
        let parsed = match request.get("kind")?.as_str()? {
            "elicitation" => InputRequest::Elicitation {
                prompt: request.get("prompt")?.as_str()?.to_owned(),
                schema: match request.get("schema") {
                    None | Some(Value::Null) => None,
                    Some(schema @ (Value::Object(_) | Value::Bool(_))) => Some(schema.clone()),
                    Some(_) => return None,
                },
            },
            "sampling" => {
                let role = request.get("role")?.as_str()?;
                role.parse::<Name>().ok()?;
                let body = request.get("request").filter(|body| body.is_object())?;
                InputRequest::Sampling {
                    role: role.to_owned(),
                    request: body.clone(),
                }
            }
            _ => return None,
        };
        read.push((key.clone(), parsed));
    }
    read.sort_by(|(a, _), (b, _)| a.encode_utf16().cmp(b.encode_utf16()));
    Some((continuation, read))
}

/// The `args` of a structured model call (section 7.7): one user message whose content is the RFC
/// 8785 JSON of `fields`, and `structured` with `name` and `schema`.
pub fn structured_request(fields: &Value, name: &str, schema: Value) -> Value {
    json!({
        "messages": [{"role": "user", "content": canonical_json(fields)}],
        "structured": {"name": name, "schema": schema},
    })
}

type ScriptFn = dyn Fn(ScriptContext) -> std::pin::Pin<Box<dyn Future<Output = ScriptResult> + Send>>
    + Send
    + Sync;

/// A controller that runs a script by journal replay. See the module documentation.
pub struct ScriptController {
    script: Box<ScriptFn>,
    journal_limit: usize,
}

impl std::fmt::Debug for ScriptController {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ScriptController")
            .field("journal_limit", &self.journal_limit)
            .finish_non_exhaustive()
    }
}

/// A controller from a script: `script::controller(|ctx: ScriptContext| async move { ... })`.
pub fn controller<F, Fut>(script: F) -> ScriptController
where
    F: Fn(ScriptContext) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ScriptResult> + Send + 'static,
{
    ScriptController {
        script: Box::new(move |ctx| Box::pin(script(ctx))),
        journal_limit: DEFAULT_JOURNAL_LIMIT,
    }
}

/// Is `value` a journal entry or a pending action as section 6.8.2 requires of every reader: an
/// object with a `type` a journal records and an `args` digest.
fn recordable(value: &Value) -> bool {
    let kind = value.get("type").and_then(Value::as_str);
    let args = value.get("args").and_then(Value::as_str);
    matches!(
        kind,
        Some("model" | "tool" | "input" | "checkpoint" | "spawn" | "join")
    ) && args.is_some_and(Digest::is_valid)
}

/// The journal and pending action of a state, or `bad_journal`.
fn read_state(state: &Map<String, Value>) -> Result<(Vec<Value>, Option<&Value>), ErrorObject> {
    if let Some(member) = state
        .keys()
        .find(|member| !matches!(member.as_str(), "journal" | "pending"))
    {
        return Err(bad_journal(format!(
            "the script state has the member {}; it holds journal and pending only",
            quoted(member)
        )));
    }
    let journal = match state.get("journal") {
        None => Vec::new(),
        Some(Value::Array(entries)) if entries.iter().all(recordable) => entries.clone(),
        Some(Value::Array(_)) => {
            return Err(bad_journal(
                "an entry of the script journal is not an entry",
            ))
        }
        Some(_) => return Err(bad_journal("the script journal is not an array")),
    };
    let pending = state.get("pending");
    if pending.is_some_and(|pending| !recordable(pending)) {
        return Err(bad_journal(
            "the pending action of the script is not an action",
        ));
    }
    Ok((journal, pending))
}

impl ScriptController {
    /// Bound the state a decision writes to `bytes` of its RFC 8785 form, clamped into
    /// [`MIN_JOURNAL_LIMIT`]`..=`[`MAX_JOURNAL_LIMIT`].
    #[must_use]
    pub fn with_journal_limit(mut self, bytes: usize) -> Self {
        self.journal_limit = bytes.clamp(MIN_JOURNAL_LIMIT, MAX_JOURNAL_LIMIT);
        self
    }

    /// The journal bound in effect, in bytes.
    pub fn journal_limit(&self) -> usize {
        self.journal_limit
    }

    /// The decision for one call, synchronously. The script reads the call's own run
    /// information ([`DecideCall::run_info`], set by the engine once `run_info` is negotiated).
    pub fn decide_now(&self, call: &DecideCall) -> Result<Decision, ErrorObject> {
        self.decide_with_run_info(call, call.run_info.clone())
    }

    /// The decision for one call with the run information `run_info` in place of the call's own
    /// (capability `run_info`, section 6.1), synchronously: what [`ScriptContext::run_info`]
    /// returns. The journal records nothing of it.
    pub fn decide_with_run_info(
        &self,
        call: &DecideCall,
        run_info: Option<Arc<WireRunInfo>>,
    ) -> Result<Decision, ErrorObject> {
        let (mut journal, pending) = read_state(&call.state)?;
        // The outcome of the previous action completes the pending journal entry (section 6.8.5).
        match (&call.event, pending) {
            (ControllerEvent::Start, None) => {}
            (ControllerEvent::Start, Some(_)) => {
                return Err(unexpected_event(
                    "a start event for a script that already ran".to_owned(),
                ))
            }
            (event, Some(pending)) => {
                let waited = pending.get("type").and_then(Value::as_str);
                let waited_name = pending.get("name").and_then(Value::as_str);
                if Some(event.event_type()) != waited
                    || event.name().map(Name::as_str) != waited_name
                {
                    return Err(unexpected_event(format!(
                        "the outcome of {} {} arrived while the script waited for {} {}",
                        event.event_type(),
                        event.name().map_or("-", Name::as_str),
                        waited.unwrap_or("?"),
                        waited_name.unwrap_or("-"),
                    )));
                }
                let mut entry = match serde_json::to_value(event) {
                    Ok(Value::Object(entry)) => entry,
                    _ => return Err(unexpected_event("the event cannot be journaled".to_owned())),
                };
                entry.insert(
                    "args".into(),
                    pending.get("args").cloned().unwrap_or(Value::Null),
                );
                journal.push(Value::Object(entry));
            }
            (ControllerEvent::Finish { error }, None) => {
                // A finish the verification gate rejected (capability `verify`, which a script
                // does not negotiate itself, but a host may offer on a wider connection): the run
                // fails with the gate's error, as it does when `verify` is not negotiated.
                let state = Map::from_iter([("journal".to_owned(), Value::Array(journal))]);
                return self.decision(
                    state,
                    Action::Fail {
                        error: error.clone(),
                    },
                    Vec::new(),
                );
            }
            (event, None) => {
                return Err(unexpected_event(format!(
                    "a {} event without a pending script action",
                    event.event_type()
                )))
            }
        }

        let replay = Arc::new(Mutex::new(Replay {
            journal,
            ..Replay::default()
        }));
        let ctx = ScriptContext {
            input: Arc::new(call.input.clone()),
            run: Arc::from(call.run.as_str()),
            run_info,
            replay: replay.clone(),
        };
        let polled = {
            let mut future = pin!((self.script)(ctx));
            future
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
        };
        let mut replay = std::mem::take(
            &mut *replay
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        if let Some(error) = replay.broken.take() {
            return Err(error);
        }
        let (action, pending) = match polled {
            Poll::Ready(result) => {
                if replay.cursor < replay.journal.len() {
                    return Err(not_deterministic(
                        replay.cursor,
                        format!(
                            "the script ended after {} steps, but the journal records {}",
                            replay.cursor,
                            replay.journal.len()
                        ),
                    ));
                }
                let action = match result {
                    Ok(Outcome::Success { output, workspace }) => Action::Finish {
                        output: Some(output),
                        workspace,
                    },
                    Ok(Outcome::Fail(error)) => Action::Fail { error },
                    Err(cause) => {
                        let message = format!("a script action failed: {}", cause.message);
                        let mut error = ErrorObject::new(ErrorCode::Blocked, message);
                        error.data = Some(Map::from_iter([("cause".to_owned(), cause.to_value())]));
                        Action::Fail { error }
                    }
                };
                (action, None)
            }
            Poll::Pending => match replay.requested.take() {
                Some(request) => {
                    let pending = request.pending();
                    (request.action, Some(pending))
                }
                None => {
                    return Err(script_error(
                        ScriptErrorReason::AwaitedOutside,
                        "the script awaited something other than its context; scripts may only await ctx calls".to_owned(),
                        Map::new(),
                    ))
                }
            },
        };
        let mut state = Map::from_iter([("journal".to_owned(), Value::Array(replay.journal))]);
        if let Some(pending) = pending {
            state.insert("pending".into(), pending);
        }
        self.decision(state, action, replay.emits)
    }

    /// The decision, once its state is known to fit the journal bound.
    fn decision(
        &self,
        state: Map<String, Value>,
        action: Action,
        emits: Vec<(Name, Option<Value>)>,
    ) -> Result<Decision, ErrorObject> {
        let size = journal_size(&state);
        if size > self.journal_limit {
            return Err(script_error(
                ScriptErrorReason::JournalLimit,
                format!(
                    "the script journal needs {size} bytes, more than its limit of {} bytes",
                    self.journal_limit
                ),
                Map::from_iter([
                    ("limit".to_owned(), json!(self.journal_limit)),
                    ("size".to_owned(), json!(size)),
                ]),
            ));
        }
        let mut decision = Decision::new(state, action);
        for (name, data) in emits {
            decision = decision.with_emit(name, data);
        }
        Ok(decision)
    }
}

#[async_trait]
impl Controller for ScriptController {
    async fn decide(&self, call: DecideCall) -> Result<Decision, ErrorObject> {
        self.decide_now(&call)
    }

    fn capabilities(&self) -> CapabilitySet {
        CapabilitySet::base()
            .with(Capability::Emit)
            .with(Capability::Input)
            .with(Capability::Checkpoint)
            .with(Capability::Workspaces)
            .with(Capability::Children)
            .with(Capability::RunInfo)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reins_protocol::controller::{DecideRequest, ToolOutput as WireToolOutput};

    fn call(state: Map<String, Value>, event: ControllerEvent) -> DecideCall {
        let request = DecideRequest::new(
            "r/0".parse().unwrap(),
            "r".parse().unwrap(),
            json!({"n": 2}),
            state,
            event,
        );
        DecideCall::from_request(request, 0)
    }

    fn counter() -> ScriptController {
        controller(|ctx: ScriptContext| async move {
            let mut total = 0;
            for i in 0..ctx.task()["n"].as_i64().unwrap() {
                ctx.emit("x_step", Some(json!(i)));
                let value = ctx.model("coder", json!({"i": i})).await?;
                total += value["add"].as_i64().unwrap_or(0);
            }
            let report = ctx.tool("check", json!({"total": total})).await?;
            if report.value["ok"] == true {
                ctx.success(json!({"total": total}))
            } else {
                ctx.blocked("not ok", Value::Null)
            }
        })
    }

    fn action_type(decision: &Decision) -> Value {
        serde_json::to_value(&decision.action).unwrap()
    }

    fn model(add: i64) -> ControllerEvent {
        ControllerEvent::Model {
            name: "coder".parse().unwrap(),
            result: Ok(json!({"add": add})),
        }
    }

    fn reason(error: &ErrorObject) -> ScriptErrorReason {
        assert_eq!(error.code, ErrorCode::Internal, "{error:?}");
        ScriptErrorReason::of(error).unwrap_or_else(|| panic!("no reason: {error:?}"))
    }

    /// A state with one model entry for `{"i": 0}` and the given pending member.
    fn one_entry(pending: Option<Value>) -> Map<String, Value> {
        let digest = action_digest(&Action::Model {
            name: "coder".parse().unwrap(),
            args: json!({"i": 0}).as_object().unwrap().clone(),
        })
        .unwrap();
        let mut state = Map::from_iter([(
            "journal".to_owned(),
            json!([{"type": "model", "name": "coder", "value": {"add": 1}, "args": digest}]),
        )]);
        if let Some(pending) = pending {
            state.insert("pending".to_owned(), pending);
        }
        state
    }

    #[test]
    fn replay_feeds_recorded_outcomes_and_stops_at_the_first_new_action() {
        let script = counter();
        let first = script
            .decide_now(&call(Map::new(), ControllerEvent::Start))
            .unwrap();
        assert_eq!(
            action_type(&first),
            json!({"type": "model", "name": "coder", "args": {"i": 0}})
        );
        assert_eq!(first.emit.as_ref().unwrap().len(), 1);

        let second = script
            .decide_now(&call(first.state.clone(), model(3)))
            .unwrap();
        assert_eq!(
            action_type(&second),
            json!({"type": "model", "name": "coder", "args": {"i": 1}})
        );
        let emitted: Vec<Value> = second
            .emit
            .as_ref()
            .unwrap()
            .iter()
            .map(|item| item.data.clone().unwrap())
            .collect();
        assert_eq!(
            emitted,
            [json!(1)],
            "the replayed emit of step 0 is not repeated"
        );

        let third = script
            .decide_now(&call(second.state.clone(), model(4)))
            .unwrap();
        assert_eq!(
            action_type(&third),
            json!({"type": "tool", "name": "check", "args": {"total": 7}})
        );
        assert!(third.emit.is_none());

        let tool = ControllerEvent::Tool {
            name: "check".parse().unwrap(),
            result: Ok(WireToolOutput {
                value: json!({"ok": true}),
                evidence: None,
            }),
        };
        let fourth = script.decide_now(&call(third.state.clone(), tool)).unwrap();
        assert_eq!(
            action_type(&fourth),
            json!({"type": "finish", "output": {"total": 7}})
        );
        assert_eq!(fourth.state["journal"].as_array().unwrap().len(), 3);
        assert!(fourth.state.get("pending").is_none());
    }

    #[test]
    fn a_finish_the_gate_rejected_fails_with_the_gates_error() {
        let script = counter();
        let state = one_entry(None);
        let mut gate = ErrorObject::new(ErrorCode::VerificationFailed, "missing evidence");
        gate.data = Some(Map::from_iter([("missing".to_owned(), json!(["check"]))]));
        let rejected = ControllerEvent::Finish {
            error: gate.clone(),
        };
        let next = script.decide_now(&call(state.clone(), rejected)).unwrap();
        assert_eq!(
            action_type(&next),
            json!({"type": "fail", "error": gate.to_value()})
        );
        assert_eq!(next.state, state);
    }

    #[test]
    fn a_failed_action_propagates_with_the_question_mark() {
        let script = counter();
        let first = script
            .decide_now(&call(Map::new(), ControllerEvent::Start))
            .unwrap();
        let failed = ControllerEvent::Model {
            name: "coder".parse().unwrap(),
            result: Err(ErrorObject::new(ErrorCode::ModelFailed, "down")),
        };
        let next = script.decide_now(&call(first.state, failed)).unwrap();
        let action = action_type(&next);
        assert_eq!(action["type"], "fail");
        assert_eq!(action["error"]["code"], "blocked");
        assert_eq!(action["error"]["message"], "a script action failed: down");
        assert_eq!(action["error"]["data"]["cause"]["code"], "model_failed");
    }

    #[test]
    fn a_script_that_changes_its_mind_is_detected_at_its_step() {
        let script = counter();
        // The journal recorded a different request at index 0.
        let mut state = one_entry(Some(
            json!({"type": "model", "name": "coder", "args": action_digest(&Action::Model {
            name: "coder".parse().unwrap(),
            args: json!({"i": 1}).as_object().unwrap().clone(),
        }).unwrap()}),
        ));
        state["journal"][0]["args"] = json!(format!("sha256:{}", "0".repeat(64)));
        let error = script.decide_now(&call(state, model(1))).unwrap_err();
        assert_eq!(reason(&error), ScriptErrorReason::NotDeterministic);
        assert_eq!(error.data_member("step"), Some(&json!(0)));
        assert!(
            error.message.starts_with("the script is not deterministic"),
            "{}",
            error.message
        );
    }

    #[test]
    fn a_script_that_ends_before_its_journal_names_the_first_entry_it_did_not_reach() {
        let script = controller(|ctx: ScriptContext| async move { ctx.success(json!({})) });
        let error = script
            .decide_now(&call(one_entry(None), ControllerEvent::Start))
            .unwrap_err();
        assert_eq!(reason(&error), ScriptErrorReason::NotDeterministic);
        assert_eq!(error.data_member("step"), Some(&json!(0)));
    }

    #[test]
    fn events_that_do_not_answer_the_pending_action_are_unexpected() {
        let script = counter();
        let first = script
            .decide_now(&call(Map::new(), ControllerEvent::Start))
            .unwrap();
        // A start while an action is pending.
        let error = script
            .decide_now(&call(first.state.clone(), ControllerEvent::Start))
            .unwrap_err();
        assert_eq!(reason(&error), ScriptErrorReason::UnexpectedEvent);
        // An event of another type, and one of another name.
        let tool = ControllerEvent::Tool {
            name: "coder".parse().unwrap(),
            result: Ok(WireToolOutput {
                value: json!({}),
                evidence: None,
            }),
        };
        let error = script
            .decide_now(&call(first.state.clone(), tool))
            .unwrap_err();
        assert_eq!(reason(&error), ScriptErrorReason::UnexpectedEvent);
        let other = ControllerEvent::Model {
            name: "reviewer".parse().unwrap(),
            result: Ok(json!({})),
        };
        let error = script.decide_now(&call(first.state, other)).unwrap_err();
        assert_eq!(reason(&error), ScriptErrorReason::UnexpectedEvent);
        // An outcome when nothing is pending.
        let error = script
            .decide_now(&call(one_entry(None), model(1)))
            .unwrap_err();
        assert_eq!(reason(&error), ScriptErrorReason::UnexpectedEvent);
    }

    #[test]
    fn a_state_that_is_not_a_scripts_state_is_a_bad_journal() {
        let script = counter();
        let digest = format!("sha256:{}", "0".repeat(64));
        for state in [
            json!({"journal": [], "notes": 1}),
            json!({"journal": {"0": {}}}),
            json!({"journal": null}),
            json!({"journal": ["not an entry"]}),
            json!({"journal": [{"type": "model", "name": "coder", "args": {"i": 0}, "value": 1}]}),
            json!({"journal": [{"type": "fail", "args": digest, "value": 1}]}),
            json!({"journal": [], "pending": null}),
            json!({"journal": [], "pending": {"type": "model", "name": "coder", "args": "sha256:00"}}),
            json!({"journal": [], "pending": {"type": "finish", "args": digest}}),
        ] {
            let state = state.as_object().unwrap().clone();
            let error = script
                .decide_now(&call(state.clone(), model(1)))
                .unwrap_err();
            assert_eq!(reason(&error), ScriptErrorReason::BadJournal, "{state:?}");
        }
        // An entry whose error cannot be read is refused when the replay reaches it.
        let mut state = one_entry(Some(
            json!({"type": "model", "name": "coder", "args": digest}),
        ));
        state["journal"][0] = json!({
            "type": "model", "name": "coder", "args": state["journal"][0]["args"],
            "error": {"code": "not a code", "message": "m"}
        });
        let error = script.decide_now(&call(state, model(1))).unwrap_err();
        assert_eq!(reason(&error), ScriptErrorReason::BadJournal);
    }

    #[test]
    fn null_members_of_an_entry_are_absent() {
        // `name: null` on a model entry is no name, so the entry does not match `coder`.
        let script = counter();
        let mut state = one_entry(Some(
            json!({"type": "model", "name": "coder", "args": action_digest(&Action::Model {
            name: "coder".parse().unwrap(),
            args: json!({"i": 1}).as_object().unwrap().clone(),
        }).unwrap()}),
        ));
        state["journal"][0]["name"] = Value::Null;
        let error = script
            .decide_now(&call(state.clone(), model(1)))
            .unwrap_err();
        assert_eq!(reason(&error), ScriptErrorReason::NotDeterministic);
        assert_eq!(error.data_member("step"), Some(&json!(0)));
        // `evidence: null` and `error: null` are absent too: the entry is a value.
        state["journal"][0]["name"] = json!("coder");
        state["journal"][0]["evidence"] = Value::Null;
        state["journal"][0]["error"] = Value::Null;
        let next = script.decide_now(&call(state, model(1))).unwrap();
        assert_eq!(action_type(&next)["type"], "tool");
    }

    #[test]
    fn arguments_that_cannot_be_hashed_fail_the_decision() {
        let cases: Vec<ScriptController> = vec![
            controller(|ctx: ScriptContext| async move {
                ctx.model("coder", json!("text")).await?;
                ctx.success(json!({}))
            }),
            controller(|ctx: ScriptContext| async move {
                ctx.tool("not a name", json!({})).await?;
                ctx.success(json!({}))
            }),
            controller(|ctx: ScriptContext| async move {
                ctx.tool_in("not a workspace", "check", json!({})).await?;
                ctx.success(json!({}))
            }),
            controller(|ctx: ScriptContext| async move {
                ctx.input_with_schema("which?", json!("a string is no schema"))
                    .await?;
                ctx.success(json!({}))
            }),
            controller(|ctx: ScriptContext| async move {
                ctx.emit(".hidden", None);
                ctx.success(json!({}))
            }),
            controller(
                |ctx: ScriptContext| async move { ctx.success_in("not a workspace", json!({})) },
            ),
        ];
        for script in cases {
            let error = script
                .decide_now(&call(Map::new(), ControllerEvent::Start))
                .unwrap_err();
            assert_eq!(reason(&error), ScriptErrorReason::BadArguments, "{error:?}");
        }
    }

    #[test]
    fn the_input_digest_covers_the_schema() {
        let script = controller(|ctx: ScriptContext| async move {
            let answer = ctx
                .input_with_schema("which ending?", json!({"type": "string"}))
                .await?;
            ctx.success(answer)
        });
        let first = script
            .decide_now(&call(Map::new(), ControllerEvent::Start))
            .unwrap();
        assert_eq!(
            action_type(&first),
            json!({"type": "input", "prompt": "which ending?", "schema": {"type": "string"}})
        );
        let with = args_hash(
            json!({"prompt": "which ending?", "schema": {"type": "string"}})
                .as_object()
                .unwrap(),
        );
        let without = args_hash(json!({"prompt": "which ending?"}).as_object().unwrap());
        assert_eq!(first.state["pending"]["args"], json!(with.to_string()));
        assert_ne!(with, without);
    }

    #[test]
    fn the_journal_is_bounded_by_its_canonical_length() {
        let script = counter().with_journal_limit(MIN_JOURNAL_LIMIT);
        let first = script
            .decide_now(&call(Map::new(), ControllerEvent::Start))
            .unwrap();
        // 1.0 is written `1` in the canonical form and `1.0` by serde_json: the bound measures
        // the former.
        let value = |padding: usize| ControllerEvent::Model {
            name: "coder".parse().unwrap(),
            result: Ok(json!({"add": 1, "one": 1.0, "text": "x".repeat(padding)})),
        };
        let base = script
            .decide_now(&call(first.state.clone(), value(0)))
            .map(|decision| journal_size(&decision.state))
            .unwrap();
        let fits = MIN_JOURNAL_LIMIT - base;
        let exact = script
            .decide_now(&call(first.state.clone(), value(fits)))
            .unwrap();
        assert_eq!(journal_size(&exact.state), MIN_JOURNAL_LIMIT);
        assert!(serde_json::to_vec(&exact.state).unwrap().len() > MIN_JOURNAL_LIMIT);
        let error = script
            .decide_now(&call(first.state, value(fits + 1)))
            .unwrap_err();
        assert_eq!(reason(&error), ScriptErrorReason::JournalLimit);
        assert_eq!(error.data_member("limit"), Some(&json!(MIN_JOURNAL_LIMIT)));
        assert_eq!(
            error.data_member("size"),
            Some(&json!(MIN_JOURNAL_LIMIT + 1))
        );
        assert!(
            error
                .message
                .contains(&format!("more than its limit of {MIN_JOURNAL_LIMIT} bytes")),
            "{}",
            error.message
        );
    }

    #[test]
    fn the_journal_limit_is_clamped_into_its_bounds() {
        assert_eq!(counter().journal_limit(), DEFAULT_JOURNAL_LIMIT);
        assert_eq!(
            counter().with_journal_limit(0).journal_limit(),
            MIN_JOURNAL_LIMIT
        );
        assert_eq!(
            counter().with_journal_limit(usize::MAX).journal_limit(),
            MAX_JOURNAL_LIMIT
        );
        assert_eq!(counter().with_journal_limit(4096).journal_limit(), 4096);
    }

    #[test]
    fn a_script_must_only_await_its_context() {
        let script = controller(|_ctx: ScriptContext| async move {
            let (_sender, receiver) = tokio::sync::oneshot::channel::<()>();
            let _ = receiver.await;
            Ok(Outcome::Success {
                output: Value::Null,
                workspace: None,
            })
        });
        let error = script
            .decide_now(&call(Map::new(), ControllerEvent::Start))
            .unwrap_err();
        assert_eq!(reason(&error), ScriptErrorReason::AwaitedOutside);
        assert!(error.message.contains("only await ctx calls"));
    }

    /// The bindings test the same strings: a message is the same in every language, whatever the
    /// Unicode tables of its toolchain.
    #[test]
    fn quoted_text_is_ascii() {
        assert_eq!(
            quoted("a\"b\\\n\t\r\0'~\u{7f}\u{1f}"),
            r#""a\"b\\\n\t\r\0'~\u{7f}\u{1f}""#
        );
        assert_eq!(
            quoted("\u{e9}\u{ff9e}\u{1f3fb}"),
            r#""\u{e9}\u{ff9e}\u{1f3fb}""#
        );
        assert_eq!(quoted_start(&json!("caf\u{e9}")), r#""\"caf\u{e9}\"""#);
        // Cut after 80 characters, not bytes; the ellipsis is not part of what is quoted.
        assert_eq!(
            quoted_start(&json!("\u{e9}".repeat(79))),
            format!("\"\\\"{}\"\u{2026}", "\\u{e9}".repeat(79))
        );
        assert_eq!(
            quoted_start(&json!("x".repeat(78))),
            format!("\"\\\"{}\\\"\"", "x".repeat(78))
        );
    }

    #[test]
    fn a_long_journal_replays_in_bounded_time() {
        // 70 000 checkpoints (about 8 MB) under the largest bound: the decision replays them all
        // once, without copying the journal per step.
        let entries = 70_000;
        let script = controller(move |ctx: ScriptContext| async move {
            for _ in 0..entries {
                ctx.checkpoint(None).await?;
            }
            ctx.success(json!("done"))
        })
        .with_journal_limit(MAX_JOURNAL_LIMIT);
        let digest = action_digest(&Action::Checkpoint { label: None }).unwrap();
        let entry = json!({"type": "checkpoint", "value": {}, "args": digest});
        let state = Map::from_iter([
            ("journal".to_owned(), Value::Array(vec![entry; entries - 1])),
            (
                "pending".to_owned(),
                json!({"type": "checkpoint", "args": digest}),
            ),
        ]);
        let started = std::time::Instant::now();
        let done = script
            .decide_now(&call(
                state,
                ControllerEvent::Checkpoint {
                    result: Ok(reins_protocol::envelope::Empty {}),
                },
            ))
            .unwrap();
        assert_eq!(
            action_type(&done),
            json!({"type": "finish", "output": "done"})
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(30));
    }
}
