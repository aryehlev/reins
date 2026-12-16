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
//! # How it works: deterministic journal replay
//!
//! A script controller is an ordinary [`Controller`]: it receives decide calls and returns
//! decisions, and it has no privilege the engine would not grant a worker. The controller state
//! holds a **journal**: one entry per completed action, recording what the script asked for and
//! the outcome. On every decide call the controller appends the outcome of the previous action to
//! the journal and runs the script **from the beginning**: each `ctx.model`, `ctx.tool`,
//! `ctx.input` or `ctx.checkpoint` that has a journal entry returns the recorded outcome at once;
//! the first one without an entry becomes the decision's action, and the script is suspended
//! there (its future is dropped). When the script returns, its result becomes `finish` or `fail`.
//! Because the journal is part of the state, which the engine stores with every accepted
//! decision, a script survives crashes, approvals that take a week and moves between processes
//! exactly like any other controller.
//!
//! # The determinism rule
//!
//! Given the same task input and the same outcomes, a script must ask for the same actions in the
//! same order with the same arguments. Concretely, a script must not branch on the clock, random
//! numbers, environment variables, files, network responses or any other source that the engine
//! does not record; everything it learns must come from `ctx`. Every journal entry records the
//! action's type, name and the SHA-256 of its arguments; when a replay asks for something
//! different, the decide call fails with `internal` ("the script is not deterministic …") and the
//! run fails with `controller_failed`, instead of silently continuing from a wrong position.
//!
//! A script must also await nothing but `ctx` futures: the controller polls the script once with
//! a no-op waker, so a script that awaits a timer, a channel or I/O never reaches its next action
//! and the decide call fails with `internal`.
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
//! by default [`DEFAULT_JOURNAL_LIMIT`] bytes of serialized JSON
//! ([`ScriptController::with_journal_limit`] changes it). A decision that would make the journal
//! larger fails the decide call with `internal`, which fails the run with `controller_failed`.
//! Large model outputs and tool values count in full; keeping them behind artifact references is
//! a later refinement.
//!
//! # What a script can use
//!
//! The script controller negotiates `emit`, `input`, `checkpoint` and `workspaces` besides the
//! base capabilities. It does not negotiate `signal` (a signal's arrival is not part of the
//! journal), `verify` (a `finish` that the verification gate rejects fails the run with
//! `verification_failed`) or `children`.

use std::future::Future;
use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};

use async_trait::async_trait;
use reins_protocol::capability::{Capability, CapabilitySet};
use reins_protocol::common::BoundEvidence;
use reins_protocol::controller::{Action, ControllerEvent, ToolOutput};
use reins_protocol::ident::{Name, WorkspaceId};
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::{json, Map, Value};

use crate::controller::{Controller, DecideCall, Decision};
use crate::hash::args_hash;

/// The default bound of the journal: 1 MiB of serialized JSON.
pub const DEFAULT_JOURNAL_LIMIT: usize = 1 << 20;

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

/// One action the script asked for, as recorded in the journal.
#[derive(Clone, Debug, PartialEq)]
struct Request {
    kind: &'static str,
    name: Option<String>,
    args: String,
    action: Action,
}

#[derive(Default)]
struct Replay {
    journal: Vec<Value>,
    cursor: usize,
    /// The first action without an outcome.
    requested: Option<Request>,
    /// Custom events emitted after the last journaled outcome.
    emits: Vec<(String, Option<Value>)>,
    /// Why the replay cannot continue.
    broken: Option<ErrorObject>,
}

/// What a script receives. Cloning it is cheap; every clone drives the same replay.
#[derive(Clone)]
pub struct ScriptContext {
    input: Arc<Value>,
    run: Arc<str>,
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

fn not_deterministic(message: String) -> ErrorObject {
    ErrorObject::new(
        ErrorCode::Internal,
        format!("the script is not deterministic: {message}"),
    )
}

fn object(args: Value, what: &str) -> Result<Map<String, Value>, ErrorObject> {
    match args {
        Value::Object(map) => Ok(map),
        Value::Null => Ok(Map::new()),
        other => Err(ErrorObject::new(
            ErrorCode::Internal,
            format!("the arguments of {what} must be a JSON object, not {other}"),
        )),
    }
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

    /// The journaled outcome of the next action, or suspension at this action.
    async fn perform(&self, request: Request) -> Result<Value, ErrorObject> {
        let recorded = {
            let mut replay = self.lock();
            if replay.broken.is_some() || replay.requested.is_some() {
                None
            } else if let Some(entry) = replay.journal.get(replay.cursor).cloned() {
                let position = replay.cursor;
                replay.cursor += 1;
                let same = entry["type"] == request.kind
                    && entry.get("name").and_then(Value::as_str) == request.name.as_deref()
                    && entry["args"] == request.args.as_str();
                if same {
                    Some(entry)
                } else {
                    replay.broken = Some(not_deterministic(format!(
                        "step {} asked for {} {} with arguments {}, but the journal records {} {} with arguments {}",
                        position + 1,
                        request.kind,
                        request.name.as_deref().unwrap_or("-"),
                        request.args,
                        entry["type"].as_str().unwrap_or("?"),
                        entry.get("name").and_then(Value::as_str).unwrap_or("-"),
                        entry["args"].as_str().unwrap_or("?"),
                    )));
                    None
                }
            } else {
                replay.requested = Some(request);
                None
            }
        };
        match recorded {
            Some(entry) => match entry.get("error") {
                Some(error) => Err(serde_json::from_value(error.clone()).unwrap_or_else(|_| {
                    ErrorObject::new(ErrorCode::Internal, "the journal holds an unreadable error")
                })),
                None => Ok(entry),
            },
            // Suspended here: the controller drops the future after this poll.
            None => std::future::pending().await,
        }
    }

    fn request(
        kind: &'static str,
        name: Option<&str>,
        args: &Map<String, Value>,
        action: Action,
    ) -> Request {
        Request {
            kind,
            name: name.map(str::to_owned),
            args: args_hash(args).to_string(),
            action,
        }
    }

    /// Ask the model role `role`; the complete output.
    pub async fn model(&self, role: &str, args: Value) -> Result<Value, ErrorObject> {
        let args = object(args, "a model call")?;
        let name = parse_name(role)?;
        let action = Action::Model {
            name,
            args: args.clone(),
        };
        let entry = self
            .perform(Self::request("model", Some(role), &args, action))
            .await?;
        Ok(entry.get("value").cloned().unwrap_or(Value::Null))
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
        let workspace: WorkspaceId = workspace.parse().map_err(|_| {
            ErrorObject::new(
                ErrorCode::Internal,
                format!("{workspace:?} is not a workspace ID"),
            )
        })?;
        self.tool_on(Some(workspace), name, args).await
    }

    async fn tool_on(
        &self,
        workspace: Option<WorkspaceId>,
        name: &str,
        args: Value,
    ) -> Result<ToolOutput, ErrorObject> {
        let args = object(args, "a tool call")?;
        let tool = parse_name(name)?;
        // The workspace is part of what is asked for.
        let mut keyed = args.clone();
        if let Some(workspace) = &workspace {
            keyed.insert("\u{0}workspace".into(), json!(workspace));
        }
        let action = Action::Tool {
            name: tool,
            args,
            workspace,
        };
        let entry = self
            .perform(Self::request("tool", Some(name), &keyed, action))
            .await?;
        let evidence: Option<Vec<BoundEvidence>> = entry
            .get("evidence")
            .and_then(|evidence| serde_json::from_value(evidence.clone()).ok());
        Ok(ToolOutput {
            value: entry.get("value").cloned().unwrap_or(Value::Null),
            evidence,
        })
    }

    /// Ask the host for information and suspend until it answers (capability `input`).
    pub async fn input(&self, prompt: &str) -> Result<Value, ErrorObject> {
        let args = Map::from_iter([("prompt".to_owned(), json!(prompt))]);
        let action = Action::Input {
            prompt: prompt.to_owned(),
            schema: None,
            deadline_ms: None,
        };
        let entry = self
            .perform(Self::request("input", None, &args, action))
            .await?;
        Ok(entry.get("value").cloned().unwrap_or(Value::Null))
    }

    /// Record an explicit recovery point (capability `checkpoint`).
    pub async fn checkpoint(&self, label: Option<&str>) -> Result<(), ErrorObject> {
        let args = Map::from_iter([("label".to_owned(), json!(label))]);
        let action = Action::Checkpoint {
            label: label.map(str::to_owned),
        };
        self.perform(Self::request("checkpoint", None, &args, action))
            .await?;
        Ok(())
    }

    /// Publish a custom event with the next decision (capability `emit`). Events emitted while
    /// replaying recorded steps were published when those steps were decided and are not
    /// repeated.
    pub fn emit(&self, name: &str, data: Option<Value>) {
        let mut replay = self.lock();
        if replay.cursor == replay.journal.len()
            && replay.requested.is_none()
            && replay.broken.is_none()
        {
            replay.emits.push((name.to_owned(), data));
        }
    }

    /// End the run with `finish` and this output.
    pub fn success(&self, output: Value) -> ScriptResult {
        Ok(Outcome::Success {
            output,
            workspace: None,
        })
    }

    /// End the run with `finish` for the candidate in the workspace `workspace`.
    pub fn success_in(&self, workspace: &str, output: Value) -> ScriptResult {
        let workspace = workspace.parse().map_err(|_| {
            ErrorObject::new(
                ErrorCode::Internal,
                format!("{workspace:?} is not a workspace ID"),
            )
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

fn parse_name(text: &str) -> Result<Name, ErrorObject> {
    text.parse()
        .map_err(|_| ErrorObject::new(ErrorCode::Internal, format!("{text:?} is not a valid name")))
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

impl ScriptController {
    /// Bound the serialized journal to `bytes`.
    #[must_use]
    pub fn with_journal_limit(mut self, bytes: usize) -> Self {
        self.journal_limit = bytes;
        self
    }

    /// The decision for one call, synchronously.
    pub fn decide_now(&self, call: &DecideCall) -> Result<Decision, ErrorObject> {
        let mut journal: Vec<Value> = match call.state.get("journal") {
            None => Vec::new(),
            Some(Value::Array(entries)) => entries.clone(),
            Some(_) => {
                return Err(ErrorObject::new(
                    ErrorCode::Internal,
                    "the script state has no journal",
                ))
            }
        };
        // The outcome of the previous action completes the pending journal entry.
        match (&call.event, call.state.get("pending")) {
            (ControllerEvent::Start, None) => {}
            (ControllerEvent::Start, Some(_)) => {
                return Err(ErrorObject::new(
                    ErrorCode::Internal,
                    "a start event for a script that already ran",
                ))
            }
            (event, Some(pending)) => {
                let mut entry = match serde_json::to_value(event) {
                    Ok(Value::Object(entry)) => entry,
                    _ => {
                        return Err(ErrorObject::new(
                            ErrorCode::Internal,
                            "the event cannot be journaled",
                        ))
                    }
                };
                if entry.get("type") != pending.get("type")
                    || entry.get("name") != pending.get("name")
                {
                    return Err(not_deterministic(format!(
                        "the outcome of {} arrived while the script waited for {}",
                        event.event_type(),
                        pending.get("type").and_then(Value::as_str).unwrap_or("?")
                    )));
                }
                entry.insert(
                    "args".into(),
                    pending.get("args").cloned().unwrap_or(Value::Null),
                );
                journal.push(Value::Object(entry));
            }
            (ControllerEvent::Finish { error }, None) => {
                // A finish the verification gate rejected (capability `verify`, which a script
                // does not negotiate itself, but a host may offer on a wider connection): the run
                // fails with the gate's error, as it does when `verify` is not negotiated. The Go,
                // Python and TypeScript scripts do the same.
                let mut state = Map::new();
                state.insert("journal".into(), Value::Array(journal));
                return Ok(Decision::new(
                    state,
                    Action::Fail {
                        error: error.clone(),
                    },
                ));
            }
            (event, None) => {
                return Err(ErrorObject::new(
                    ErrorCode::Internal,
                    format!(
                        "a {} event without a pending script action",
                        event.event_type()
                    ),
                ))
            }
        }

        let replay = Arc::new(Mutex::new(Replay {
            journal,
            ..Replay::default()
        }));
        let ctx = ScriptContext {
            input: Arc::new(call.input.clone()),
            run: Arc::from(call.run.as_str()),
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
                    return Err(not_deterministic(format!(
                        "the script ended after {} steps, but the journal records {}",
                        replay.cursor,
                        replay.journal.len()
                    )));
                }
                let action = match result {
                    Ok(Outcome::Success { output, workspace }) => Action::Finish { output: Some(output), workspace },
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
                    let mut pending = json!({"type": request.kind, "args": request.args});
                    if let Some(name) = request.name {
                        pending["name"] = json!(name);
                    }
                    (request.action, Some(pending))
                }
                None => {
                    return Err(ErrorObject::new(
                        ErrorCode::Internal,
                        "the script awaited something other than its context; scripts may only await ctx calls",
                    ))
                }
            },
        };
        let mut state = Map::new();
        state.insert("journal".into(), Value::Array(replay.journal));
        if let Some(pending) = pending {
            state.insert("pending".into(), pending);
        }
        let size = serde_json::to_vec(&state)
            .map(|bytes| bytes.len())
            .unwrap_or(usize::MAX);
        if size > self.journal_limit {
            return Err(ErrorObject::new(
                ErrorCode::Internal,
                format!(
                    "the script journal needs {size} bytes, more than its limit of {} bytes",
                    self.journal_limit
                ),
            ));
        }
        let mut decision = Decision::new(state, action);
        for (name, data) in replay.emits {
            decision = decision.with_emit(parse_name(&name)?, data);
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::id;
    use reins_protocol::controller::ToolOutput as WireToolOutput;

    fn call(state: Map<String, Value>, event: ControllerEvent) -> DecideCall {
        DecideCall {
            id: id("r/0"),
            run: id("r"),
            revision: 0,
            controller: None,
            input: json!({"n": 2}),
            state,
            event,
            signals: None,
            budget: None,
        }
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

        let model = |add| ControllerEvent::Model {
            name: "coder".parse().unwrap(),
            result: Ok(json!({"add": add})),
        };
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
        let journal = json!({"journal": [{"type": "model", "name": "coder", "value": {"add": 1}, "args": {"i": 0}}]});
        let mut gate = ErrorObject::new(ErrorCode::VerificationFailed, "missing evidence");
        gate.data = Some(Map::from_iter([("missing".to_owned(), json!(["check"]))]));
        let rejected = ControllerEvent::Finish {
            error: gate.clone(),
        };
        let state = journal.as_object().unwrap().clone();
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
        assert_eq!(action["error"]["data"]["cause"]["code"], "model_failed");
    }

    #[test]
    fn a_script_that_changes_its_mind_is_detected() {
        let script = counter();
        let first = script
            .decide_now(&call(Map::new(), ControllerEvent::Start))
            .unwrap();
        let mut state = first.state.clone();
        // Pretend the journal recorded a different request.
        state.insert(
            "pending".into(),
            json!({"type": "model", "name": "coder", "args": "sha256:00"}),
        );
        let model = ControllerEvent::Model {
            name: "coder".parse().unwrap(),
            result: Ok(json!({"add": 1})),
        };
        let error = script.decide_now(&call(state, model)).unwrap_err();
        assert!(
            error.message.starts_with("the script is not deterministic"),
            "{}",
            error.message
        );
    }

    #[test]
    fn the_journal_is_bounded() {
        let script = counter().with_journal_limit(200);
        let first = script
            .decide_now(&call(Map::new(), ControllerEvent::Start))
            .unwrap();
        let big = ControllerEvent::Model {
            name: "coder".parse().unwrap(),
            result: Ok(json!({"add": 1, "text": "x".repeat(300)})),
        };
        let error = script.decide_now(&call(first.state, big)).unwrap_err();
        assert!(
            error.message.contains("more than its limit of 200 bytes"),
            "{}",
            error.message
        );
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
        assert!(error.message.contains("only await ctx calls"));
    }
}
