//! The driver of an active run: one step at a time, in the order of sections 10.2 to 10.4.
//!
//! A step is planned under the run's lock, performed without it, and recorded under it again. If
//! the record changed meanwhile (the run was cancelled, or a host operation moved it on), the
//! outcome belongs to a closed request and is discarded (section 10.7).

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use reins_protocol::adapter::{InvokeReply, InvokeRequest, PolicyDecision, PolicyQuery};
use reins_protocol::capability::CapabilitySet;
use reins_protocol::common::{
    AdapterCapability, ArtifactKind, BoundEvidence, EffectClass, Handles, PolicyDecisionKind,
    RunStatus,
};
use reins_protocol::config::{Policy as ConfigPolicy, StaticPolicy};
use reins_protocol::controller::Action;
use reins_protocol::events::{BudgetLimit, ModelDelta, ToolProgress};
use reins_protocol::host::PendingRequest;
use reins_protocol::ident::{EffectId, MessageId, Name, WorkspaceId};
use reins_protocol::schema::Definition;
use reins_protocol::{ErrorCode, ErrorObject};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::MutexGuard;

use super::diff_ref::{self, Unresolved};
use super::{binding_broken, calls, handle, ActiveRun, Cell, Inner, RegisteredTool};
use crate::call::{CancelToken, DeltaSink, StopReason};
use crate::context::ContextRequest;
use crate::controller::Decision;
use crate::error::{errors, WithDataObject};
use crate::model::ModelCall;
use crate::record::{ChildState, Phase, Progress, RunRecord, Started, WorkspaceRecord};
use crate::reducer::{self, Assembled, Binding, Input};
use crate::store::ArtifactRecord;
use crate::time::timestamp;
use crate::tool::{Discards, Forks, Reconciliation, ToolCall, ToolOutput};
use crate::wire::MessageKind;
use crate::workspace::DiscardedWorkspace;

/// The args of a model action as a canonical chat request, when they are one.
fn chat_request(
    args: &mut serde_json::Map<String, Value>,
) -> Option<reins_protocol::model::ChatRequest> {
    let value = Value::Object(std::mem::take(args));
    let parsed = reins_protocol::model::ChatRequest::deserialize(&value).ok();
    if let Value::Object(members) = value {
        *args = members;
    }
    parsed
}

/// What the driver does after a step.
pub(crate) enum Flow {
    /// Plan the next step.
    Continue,
    /// The run waits, has ended or is no longer active here.
    Stop,
}

/// How a raced call ended.
pub(crate) enum Raced<T> {
    Done(T),
    Deadline,
    Cancelled,
}

/// A deadline: absolute time, its length, and whether the run's elapsed budget bounds it.
#[derive(Clone, Copy)]
struct Deadline {
    at_ms: u64,
    ms: u64,
    budget: bool,
}

/// Closes a call's artifacts handle when the call's future is dropped (the run's task aborted,
/// the engine dropped mid-call), so that a handle a tool or a controller kept holds no store.
struct CloseOnDrop(crate::artifacts::Artifacts);

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// The effect classes that are also checked against the grants of the workspace (section 10.4).
const WORKSPACE_EFFECTS: [EffectClass; 3] =
    [EffectClass::FsRead, EffectClass::FsWrite, EffectClass::Exec];

/// The limit that stops the run before its next decide request. What the run's children hold
/// in reserve counts as used (section 10.8, revision 1.4).
fn limit_before_decide(record: &RunRecord, elapsed_ms: u64) -> Option<(BudgetLimit, f64, f64)> {
    let budget = record.config.budget.as_ref()?;
    let steps = record.budget_used().steps;
    if let Some(max) = budget.max_steps.filter(|max| steps >= *max) {
        return Some((BudgetLimit::MaxSteps, max as f64, steps as f64));
    }
    if let Some(max) = budget.max_elapsed_ms.filter(|max| elapsed_ms >= *max) {
        return Some((BudgetLimit::MaxElapsedMs, max as f64, elapsed_ms as f64));
    }
    None
}

/// Paths a tool reports come from untrusted arguments: they must stay inside the workspace.
fn confined(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.contains('\\')
        && !path.contains('\0')
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

/// How long (real time) a model or tool call that was told to stop may take to wind down before
/// its task is aborted. Whatever it returns meanwhile is discarded (section 10.7).
pub(crate) const STOP_GRACE_MS: u64 = 1_000;

/// Run the future of an extension (controller, context builder, model provider, host policy or
/// tool) on a task of its own, so that a panic in it becomes `on_panic(message)`: the outcome
/// section 10.7 gives a failed call of that extension, instead of a failure of the whole run.
/// Dropping the returned future (a cancel or a deadline) aborts the task, which drops the
/// extension's future as before.
pub(crate) async fn isolated<T: Send + 'static>(
    future: impl Future<Output = T> + Send + 'static,
    on_panic: impl FnOnce(String) -> T,
) -> T {
    supervised(future, None, on_panic).await
}

/// [`isolated`] for a call that observes `stop`: dropping the returned future (a cancel or a
/// deadline) first cancels `stop`, so that the call is told to stop (section 10.7), and aborts
/// its task only if it has not ended [`STOP_GRACE_MS`] later.
pub(crate) async fn stoppable<T: Send + 'static>(
    future: impl Future<Output = T> + Send + 'static,
    stop: CancelToken,
    on_panic: impl FnOnce(String) -> T,
) -> T {
    supervised(future, Some(stop), on_panic).await
}

async fn supervised<T: Send + 'static>(
    future: impl Future<Output = T> + Send + 'static,
    stop: Option<CancelToken>,
    on_panic: impl FnOnce(String) -> T,
) -> T {
    struct Supervised<T: Send + 'static> {
        task: Option<tokio::task::JoinHandle<T>>,
        stop: Option<CancelToken>,
    }
    impl<T: Send + 'static> Drop for Supervised<T> {
        fn drop(&mut self) {
            let Some(mut task) = self.task.take() else {
                return;
            };
            match (&self.stop, tokio::runtime::Handle::try_current()) {
                (Some(stop), Ok(runtime)) if !task.is_finished() => {
                    stop.cancel();
                    runtime.spawn(async move {
                        if tokio::time::timeout(
                            std::time::Duration::from_millis(STOP_GRACE_MS),
                            &mut task,
                        )
                        .await
                        .is_err()
                        {
                            task.abort();
                        }
                    });
                }
                (stop, _) => {
                    if let Some(stop) = stop {
                        stop.cancel();
                    }
                    task.abort();
                }
            }
        }
    }
    let mut supervised = Supervised {
        task: Some(tokio::spawn(future)),
        stop,
    };
    let outcome = supervised
        .task
        .as_mut()
        .expect("the task is there until the end")
        .await;
    supervised.task = None;
    match outcome {
        Ok(value) => value,
        Err(error) if error.is_panic() => on_panic(super::guard::panic_message(error.into_panic())),
        Err(_) => on_panic("its task was cancelled".to_owned()),
    }
}

impl Inner {
    fn tap_value<T: Serialize>(&self, kind: MessageKind, message: &T) {
        if self.tap.is_some() {
            if let Ok(value) = serde_json::to_value(message) {
                self.tap(kind, &value);
            }
        }
    }

    /// Race a call against its deadline and the cancellation of its run. `token` is the call's
    /// own token, a child of the run's: when the deadline passes it is cancelled with
    /// [`StopReason::DeadlineExceeded`] *before* the call's future is dropped, so that whoever
    /// reports the stop (a lease registry, a `cancel` on a pipe) reads the reason from the token
    /// instead of guessing it from timing. A cancelled run gives the token the reason
    /// [`StopReason::Cancelled`] through its parent.
    async fn race<T>(
        &self,
        future: impl Future<Output = T>,
        deadline_ms: u64,
        token: &CancelToken,
    ) -> Raced<T> {
        let mut future = std::pin::pin!(future);
        let outcome = tokio::select! {
            biased;
            _ = token.cancelled() => Raced::Cancelled,
            value = &mut future => Raced::Done(value),
            _ = self.clock.sleep_until(deadline_ms) => Raced::Deadline,
        };
        if let Raced::Deadline = outcome {
            token.cancel_because(StopReason::DeadlineExceeded);
        }
        // `future` is dropped here, after the reason is set.
        outcome
    }

    /// `isolation_unavailable` when the isolation the tool requires is not provided (section
    /// 10.12): `data.reason` `machine` when this engine cannot provide the level, and
    /// `not_contained` when it can but the process that serves the tool is not contained at it
    /// ([`Tool::contained`](crate::tool::Tool::contained), revision 1.4).
    fn isolation_unavailable(
        &self,
        registered: &RegisteredTool,
        name: &Name,
    ) -> Option<ErrorObject> {
        let contained = registered.tool.contained();
        let reason =
            crate::tool::isolation_check(&registered.spec, &self.isolation, contained.as_deref())
                .err()?;
        Some(errors::isolation_unavailable(
            name.as_str(),
            registered.spec.required_isolation(),
            reason,
        ))
    }

    fn deadline(&self, cell: &Cell, configured_ms: u64) -> Deadline {
        let now = self.clock.now_ms();
        if let Some(max) = cell
            .record
            .config
            .budget
            .as_ref()
            .and_then(|budget| budget.max_elapsed_ms)
        {
            let remaining = max.saturating_sub(cell.elapsed_ms(now));
            if remaining < configured_ms {
                return Deadline {
                    at_ms: now + remaining,
                    ms: remaining.max(1),
                    budget: true,
                };
            }
        }
        Deadline {
            at_ms: now + configured_ms,
            ms: configured_ms,
            budget: false,
        }
    }

    /// Record an input; on a reducer refusal (an engine error) fail the run rather than spin.
    pub(super) async fn commit(
        self: &Arc<Self>,
        active: &Arc<ActiveRun>,
        cell: &mut Cell,
        input: Input,
    ) -> Flow {
        match self.apply(active, cell, input).await {
            Ok(()) => Flow::Continue,
            Err(error) => {
                if !cell.alive || cell.record.status.is_final() {
                    self.stop_driving(active);
                    return Flow::Stop;
                }
                let facts = self.facts(active, &cell.record, None).await;
                match self
                    .apply(active, cell, Input::Failed { error, facts })
                    .await
                {
                    Ok(()) => Flow::Continue,
                    Err(_) => {
                        self.stop_driving(active);
                        Flow::Stop
                    }
                }
            }
        }
    }

    /// The elapsed budget ran out while a call was in flight.
    async fn elapsed_exceeded(self: &Arc<Self>, active: &Arc<ActiveRun>, cell: &mut Cell) -> Flow {
        let max = cell
            .record
            .config
            .budget
            .as_ref()
            .and_then(|budget| budget.max_elapsed_ms)
            .unwrap_or(0);
        let used = cell.elapsed_ms(self.clock.now_ms()).max(max);
        let facts = self.facts(active, &cell.record, None).await;
        self.commit(
            active,
            cell,
            Input::BudgetExceeded {
                limit: BudgetLimit::MaxElapsedMs,
                max: max as f64,
                used: used as f64,
                facts,
            },
        )
        .await
    }

    /// Whether the record still is where the step left it.
    pub(super) fn current(cell: &Cell, phase: &Phase) -> bool {
        cell.alive && cell.record.status == RunStatus::Running && &cell.record.phase == phase
    }

    pub(crate) async fn step(self: &Arc<Self>, active: &Arc<ActiveRun>) -> Flow {
        let mut cell = active.cell.lock().await;
        if !cell.alive || cell.record.status != RunStatus::Running {
            self.stop_driving(active);
            return Flow::Stop;
        }
        match cell.record.phase.clone() {
            Phase::Decide { .. } => self.decide(active, cell).await,
            Phase::Act {
                effect,
                action,
                progress,
            } => match action {
                Action::Model { .. } => self.model(active, cell, effect, action, progress).await,
                Action::Tool { .. } => self.tool(active, cell, effect, action, progress).await,
                Action::Spawn { children } => {
                    self.spawn_children(active, cell, effect, children).await
                }
                other => {
                    let error = errors::internal(format!(
                        "a {} action cannot be executed while the run is running",
                        other.action_type().as_str()
                    ));
                    let facts = self.facts(active, &cell.record, None).await;
                    self.commit(active, &mut cell, Input::Failed { error, facts })
                        .await
                }
            },
            Phase::Join { .. } => {
                // Nothing executes while the run waits for its children: the join completes
                // with one commit once they have ended. Only the elapsed budget can end the
                // wait (section 6.4).
                let elapsed = cell.elapsed_ms(self.clock.now_ms());
                let over = cell
                    .record
                    .config
                    .budget
                    .as_ref()
                    .and_then(|budget| budget.max_elapsed_ms)
                    .is_some_and(|max| elapsed >= max);
                if over {
                    return self.elapsed_exceeded(active, &mut cell).await;
                }
                self.stop_driving(active);
                Flow::Stop
            }
            Phase::Ended => {
                self.stop_driving(active);
                Flow::Stop
            }
        }
    }

    // ------------------------------------------------------------------ decisions

    /// Check a native decision exactly as a wire reply is checked (section 6.5): action type and
    /// capability members first, then the schema, then the nesting of its free-form values
    /// (section 12, rule 8). An error reply whose `data` nests too deeply is replaced by the
    /// `invalid_message` that says so.
    fn check_decision(
        &self,
        capabilities: CapabilitySet,
        id: &MessageId,
        result: Result<Decision, ErrorObject>,
    ) -> Result<Decision, ErrorObject> {
        let decision = match result {
            Ok(decision) => decision,
            Err(error) => return Err(super::bounds::decide_error_too_deep(&error).unwrap_or(error)),
        };
        if let Some(error) = super::bounds::decision_too_deep(&decision) {
            return Err(error);
        }
        let reply = decision.to_reply(id.clone());
        let value = serde_json::to_value(&reply)
            .map_err(|error| ErrorObject::invalid_message(error.to_string(), None))?;
        capabilities.check_decide_reply_value(&value)?;
        Definition::DECIDE_REPLY
            .validate(&value)
            .map_err(|issues| reins_protocol::schema::invalid_message(&issues))?;
        self.tap(MessageKind::DecideReply, &value);
        Ok(decision)
    }

    /// The failure the run ends with instead of `input` when the result `input` would give the
    /// run does not fit in one message (section 8.10, revision 1.4); `None` when it fits. The
    /// inputs measured are those whose result holds what a controller gave: an accepted `finish`
    /// (its output; measured after the verification gate, since a rejected `finish` ends
    /// nothing), a `fail` action and a controller's failure (their error). The result is what
    /// the reducer would record, so the check is decided from the record and the facts alone,
    /// as a recovery decides it again.
    fn too_large(&self, cell: &Cell, input: &Input) -> Option<(ErrorObject, reducer::Facts)> {
        let (final_type, error, facts) = match input {
            Input::Decided {
                decision,
                facts: Some(facts),
            } => match &decision.action {
                Action::Finish { .. } => ("run.completed", None, facts),
                Action::Fail { error } => ("run.failed", Some(error), facts),
                _ => return None,
            },
            Input::DecideFailed { cause, facts } => ("run.failed", Some(cause), facts),
            _ => return None,
        };
        let reduced = reducer::reduce(&cell.record, input.clone(), self.clock.now_ms()).ok()?;
        let event = reduced
            .events
            .iter()
            .find(|event| event["type"] == final_type)?;
        let result = reduced
            .record
            .result
            .as_ref()
            .map(|result| (result, &reduced.record.usage));
        let size = super::bounds::final_size(event, result);
        let error = match error {
            None => super::bounds::result_too_large(&self.results, size),
            Some(error) => super::bounds::failure_too_large(&self.results, size, error),
        }?;
        Some((error, facts.clone()))
    }

    /// `input`, or the controller's failure instead when it is the accepted `finish` of a child
    /// run whose output is larger than [`ChildSettings::output_bytes`](super::ChildSettings)
    /// (section 10.11, revision 1.4): `controller_failed` whose `data.cause` is the
    /// `validation_failed` of [`output_too_large`](super::children::output_too_large). A
    /// `finish` the verification gate rejects ends nothing and is left alone.
    fn child_output(&self, cell: &Cell, input: Input) -> Input {
        let Input::Decided {
            decision,
            facts: Some(facts),
        } = &input
        else {
            return input;
        };
        let Some(cause) =
            super::children::output_too_large(&cell.record, &decision.action, &self.children)
        else {
            return input;
        };
        let completes = reducer::reduce(&cell.record, input.clone(), self.clock.now_ms())
            .is_ok_and(|reduced| {
                reduced
                    .events
                    .iter()
                    .any(|event| event["type"] == "run.completed")
            });
        if !completes {
            return input;
        }
        Input::DecideFailed {
            cause,
            facts: facts.clone(),
        }
    }

    /// Commit `input`, which ends the run with what a controller gave, or the failure of
    /// [`too_large`](Self::too_large) instead when its result would not fit in one message.
    async fn commit_bounded(
        self: &Arc<Self>,
        active: &Arc<ActiveRun>,
        cell: &mut Cell,
        input: Input,
    ) -> Flow {
        let input = self.child_output(cell, input);
        let input = match self.too_large(cell, &input) {
            Some((error, facts)) => Input::Failed { error, facts },
            None => input,
        };
        self.commit(active, cell, input).await
    }

    async fn decide(
        self: &Arc<Self>,
        active: &Arc<ActiveRun>,
        mut cell: MutexGuard<'_, Cell>,
    ) -> Flow {
        let elapsed = cell.elapsed_ms(self.clock.now_ms());
        if let Some((limit, max, used)) = limit_before_decide(&cell.record, elapsed) {
            let facts = self.facts(active, &cell.record, None).await;
            return self
                .commit(
                    active,
                    &mut cell,
                    Input::BudgetExceeded {
                        limit,
                        max,
                        used,
                        facts,
                    },
                )
                .await;
        }
        // The remaining budget is computed from the recorded usage, not the live clock, so that a
        // request sent again after a recovery has the same content (section 10.3).
        let Some(mut call) = cell.record.decide_call(cell.record.usage.elapsed_ms) else {
            return Flow::Continue;
        };
        // A recovery found `run_info` over the bound: nothing could be refused then, so the run
        // fails at this decision (section 6.1, revision 1.4).
        if let Some(cause) = &active.run_info_refused {
            let cause = cause.clone();
            let facts = self.facts(active, &cell.record, None).await;
            return self
                .commit(active, &mut cell, Input::DecideFailed { cause, facts })
                .await;
        }
        let phase = cell.record.phase.clone();
        let deadline = self.deadline(&cell, cell.record.decide_ms());
        drop(cell);
        // Computed at activation and shared by every request of the run; not in the record.
        if active
            .capabilities
            .contains(reins_protocol::capability::Capability::RunInfo)
        {
            call.run_info = active.run_info.clone();
        }
        // Reads only, while the request is in flight (section 7.10).
        let artifacts = CloseOnDrop(
            crate::artifacts::Artifacts::new(
                self.store.clone(),
                call.run.clone(),
                call.id.as_str(),
                self.artifacts,
                active.artifact_usage.clone(),
            )
            .read_only(),
        );
        call.artifacts = Some(artifacts.0.clone());

        // The remaining wait travels with the request when the run negotiated `deadline`
        // (section 6.1, revision 1.4); it is the only member a request sent again may change.
        let deadline_ms = active
            .capabilities
            .contains(reins_protocol::capability::Capability::Deadline)
            .then_some(deadline.ms);
        let request = call.to_request_within(deadline_ms);
        if let Err(error) = active.capabilities.check_decide_request(&request) {
            let mut cell = active.cell.lock().await;
            if !Self::current(&cell, &phase) {
                return Flow::Continue;
            }
            let facts = self.facts(active, &cell.record, None).await;
            return self
                .commit(active, &mut cell, Input::Failed { error, facts })
                .await;
        }
        self.tap_value(MessageKind::DecideRequest, &request);
        let id = request.id.clone();
        let controller = active.controller.clone();
        let token = active.cancel.child();
        let deciding = {
            let stop = token.clone();
            stoppable(
                async move { controller.decide_within(call, deadline_ms, stop).await },
                token.clone(),
                |message| {
                    Err(errors::internal(format!(
                        "the controller panicked: {message}"
                    )))
                },
            )
        };
        let outcome = self.race(deciding, deadline.at_ms, &token).await;
        drop(artifacts);

        let mut cell = active.cell.lock().await;
        if !Self::current(&cell, &phase) {
            // Late: the run moved on (cancelled or evicted). The reply changes nothing.
            return Flow::Continue;
        }
        match outcome {
            Raced::Cancelled => Flow::Continue,
            Raced::Deadline if deadline.budget => self.elapsed_exceeded(active, &mut cell).await,
            Raced::Deadline => {
                let cause = errors::deadline_exceeded("decide", deadline.ms);
                let facts = self.facts(active, &cell.record, None).await;
                self.commit(active, &mut cell, Input::DecideFailed { cause, facts })
                    .await
            }
            Raced::Done(result) => match self.check_decision(active.capabilities, &id, result) {
                Ok(decision) => {
                    let facts = match &decision.action {
                        Action::Finish { workspace, .. } => {
                            Some(self.facts(active, &cell.record, workspace.as_ref()).await)
                        }
                        Action::Fail { .. } => Some(self.facts(active, &cell.record, None).await),
                        _ => None,
                    };
                    let input = Input::Decided { decision, facts };
                    self.commit_bounded(active, &mut cell, input).await
                }
                Err(cause) => {
                    let facts = self.facts(active, &cell.record, None).await;
                    let input = Input::DecideFailed { cause, facts };
                    self.commit_bounded(active, &mut cell, input).await
                }
            },
        }
    }

    // ------------------------------------------------------------------ model actions

    fn delta_sink(
        self: &Arc<Self>,
        run: &reins_protocol::ident::RunId,
        call: &reins_protocol::ident::CallId,
        name: &Name,
        tool: bool,
    ) -> DeltaSink {
        let inner = Arc::downgrade(self);
        let (run, call, name) = (run.clone(), call.clone(), name.clone());
        DeltaSink::new(move |delta| {
            // A delta is a free-form value (section 2.5): one that nests deeper than the floor of
            // section 12, rule 8 would make its event deeper than a message may be. Deltas are
            // progress for the host only, and the runtime may drop them (section 7.4, as it drops
            // a delta that is not a valid ChatDelta): this one is dropped.
            if reins_protocol::depth::too_deep(&delta, reins_protocol::depth::MAX_VALUE_DEPTH)
                .is_some()
            {
                return;
            }
            let Some(inner) = inner.upgrade() else { return };
            let hub = inner.hub(&run);
            let seq = (*hub.watch().borrow()).max(1);
            let mut event = if tool {
                serde_json::to_value(ToolProgress::new(
                    run.clone(),
                    seq,
                    call.clone(),
                    name.clone(),
                    delta,
                ))
            } else {
                serde_json::to_value(ModelDelta::new(
                    run.clone(),
                    seq,
                    call.clone(),
                    name.clone(),
                    delta,
                ))
            }
            .unwrap_or_default();
            event["ts"] = Value::from(timestamp(inner.clock.now_ms()).as_str());
            // The engine's own observers get deltas; the observers of one run never do
            // (section 7.9): they see the run's durable events only.
            inner.observe(&[], &event);
            hub.ephemeral(&event);
        })
    }

    async fn model_failed(
        self: &Arc<Self>,
        active: &Arc<ActiveRun>,
        phase: &Phase,
        error: ErrorObject,
        provider: Option<Name>,
        model: Option<String>,
    ) -> Flow {
        let mut cell = active.cell.lock().await;
        if !Self::current(&cell, phase) {
            return Flow::Continue;
        }
        self.commit(
            active,
            &mut cell,
            Input::ModelFailed {
                error,
                provider,
                model,
            },
        )
        .await
    }

    /// The checks of what a context builder returned (section 7.9, revision 1.4): at most
    /// `context.items` items, and assembled args that are still a chat request when the
    /// original was one. A failed check is `model_failed` whose `cause` is `validation_failed`,
    /// stage `output`.
    fn check_assembled(
        &self,
        builder: &Name,
        context: &crate::context::AssembledContext,
        was_chat: bool,
    ) -> Option<ErrorObject> {
        let failed = |cause: ErrorObject| {
            ErrorObject::new(
                ErrorCode::ModelFailed,
                format!(
                    "the context builder {builder} returned a value that fails a check: {}",
                    cause.message
                ),
            )
            .with_cause(&cause)
        };
        let items = context.items.len();
        if items > self.context_items {
            return Some(failed(
                ErrorObject::new(
                    ErrorCode::ValidationFailed,
                    format!(
                        "the context has {items} items, more than {} ({})",
                        self.context_items,
                        super::EngineBuilder::CONTEXT_ITEMS_BOUND
                    ),
                )
                .with_data("stage", "output")
                .with_data("path", "/items")
                .with_data("reason", "too_many")
                .with_data("limit", self.context_items as u64)
                .with_data("bound", super::EngineBuilder::CONTEXT_ITEMS_BOUND)
                .with_data("size", items as u64),
            ));
        }
        if was_chat {
            let value = Value::Object(context.args.clone());
            if let Err(error) = reins_protocol::model::ChatRequest::deserialize(&value) {
                return Some(failed(errors::validation_failed_at(
                    "output",
                    "/args",
                    format!("the assembled args are no longer a chat request: {error}"),
                )));
            }
        }
        None
    }

    async fn model(
        self: &Arc<Self>,
        active: &Arc<ActiveRun>,
        mut cell: MutexGuard<'_, Cell>,
        effect: EffectId,
        action: Action,
        progress: Progress,
    ) -> Flow {
        let Action::Model { name: role, args } = action else {
            return Flow::Continue;
        };
        let phase = cell.record.phase.clone();
        let Some(binding) = cell
            .record
            .config
            .models
            .as_ref()
            .and_then(|models| models.get(&role))
            .cloned()
        else {
            let error = errors::not_found("role", "model role", role.as_str());
            return self
                .commit(
                    active,
                    &mut cell,
                    Input::ModelFailed {
                        error,
                        provider: None,
                        model: None,
                    },
                )
                .await;
        };
        let attempt = progress.attempt as usize;
        let targets = reducer::model_targets(&binding);
        let Some((provider_name, model)) = targets.get(attempt).cloned() else {
            let error = errors::internal("the model action has no binding left to try");
            return self
                .commit(
                    active,
                    &mut cell,
                    Input::ModelFailed {
                        error,
                        provider: None,
                        model: None,
                    },
                )
                .await;
        };
        let options = if attempt == 0 {
            binding.options.clone()
        } else {
            binding
                .fallback
                .as_ref()
                .and_then(|fallback| fallback.get(attempt - 1))
                .and_then(|target| target.options.clone())
        };
        let context = cell.record.config.context.clone();
        let workspace = cell
            .record
            .workspace
            .as_ref()
            .and_then(|id| active.workspace(id));
        let workspaces = super::lock(&active.workspaces).clone();
        let deadline = self.deadline(&cell, cell.record.model_ms());
        let run = cell.record.run.clone();
        // The features every binding of the role declares (section 7.7, revision 1.4).
        let features = active.ext.role_features(&cell.record.config, role.as_str());
        drop(cell);

        // The context builder, when the configuration has `context` (see crate::context).
        let mut call_args = args;
        let was_chat = chat_request(&mut call_args).is_some();
        let mut assembled = None;
        if let Some(context) = context {
            let builder_name = context
                .builder
                .clone()
                .unwrap_or_else(|| crate::ids::name("default"));
            let Some(builder) = active.ext.builders.get(builder_name.as_str()).cloned() else {
                let error = errors::unknown_context_builder(builder_name.as_str());
                return self.model_failed(active, &phase, error, None, None).await;
            };
            let request = ContextRequest {
                run: run.clone(),
                effect: effect.clone(),
                role: role.clone(),
                args: call_args.clone(),
                workspace,
                workspaces,
                max_tokens: context.max_tokens,
                max_bytes: context.max_bytes,
                options: context.options.clone(),
                // What the engine waits for the builder below: the model call's deadline,
                // shortened by the run's elapsed budget (section 7.9).
                deadline_ms: Some(deadline.ms),
            };
            let name = builder_name.clone();
            let assembling = isolated(
                async move { builder.assemble(request).await },
                move |message| {
                    Err(ErrorObject::new(
                        ErrorCode::ModelFailed,
                        format!("the context builder {name} panicked: {message}"),
                    ))
                },
            );
            match self
                .race(assembling, deadline.at_ms, &active.cancel.child())
                .await
            {
                Raced::Done(Ok(context)) => {
                    // What a builder returns is checked as a reply is (section 7.9): its items
                    // are bounded, and a chat request stays one.
                    if let Some(error) = self.check_assembled(&builder_name, &context, was_chat) {
                        return self.model_failed(active, &phase, error, None, None).await;
                    }
                    assembled = Some(Assembled {
                        builder: builder_name,
                        bytes: context.bytes(),
                        items: context.items,
                        tokens: context.tokens,
                    });
                    call_args = context.args;
                }
                Raced::Done(Err(error)) => {
                    let error = super::bounds::error_too_deep(&error, ErrorCode::ModelFailed)
                        .unwrap_or(error);
                    return self.model_failed(active, &phase, error, None, None).await;
                }
                Raced::Deadline => {
                    let error = errors::deadline_exceeded("assembling the context", deadline.ms);
                    return self.model_failed(active, &phase, error, None, None).await;
                }
                Raced::Cancelled => return Flow::Continue,
            }
        }
        let Some(provider) = active.ext.providers.get(provider_name.as_str()).cloned() else {
            let error = ErrorObject::new(
                ErrorCode::ModelFailed,
                format!("the model provider {provider_name} is not available in this engine"),
            );
            return self
                .model_failed(active, &phase, error, Some(provider_name), model)
                .await;
        };

        // Revision 1.4 (section 7.7), before the started mark, so that no provider sees a
        // request its role did not declare it can handle: the features, the structured schema,
        // and the media, whose artifact sources become base64.
        let mut structured = None;
        if let Some(chat) = chat_request(&mut call_args) {
            if let Err(error) = chat.check_features(role.as_str(), features) {
                return self
                    .model_failed(active, &phase, error, Some(provider_name), model)
                    .await;
            }
            if let Some(request) = &chat.structured {
                // Providers answer `structured` through a forced tool, which would make the
                // request's own tools unusable: the two cannot be combined (section 7.7).
                if chat.tools.is_some() {
                    let error = errors::validation_failed_at(
                        "input",
                        "/structured",
                        "a chat request with structured cannot have tools",
                    );
                    return self
                        .model_failed(active, &phase, error, Some(provider_name), model)
                        .await;
                }
                match self.schemas.compile(request.schema.as_value()) {
                    Ok(compiled) => structured = Some(compiled),
                    Err(error) => {
                        return self
                            .model_failed(active, &phase, error, Some(provider_name), model)
                            .await
                    }
                }
            }
            if !chat.media().is_empty() {
                let artifacts = CloseOnDrop(
                    crate::artifacts::Artifacts::new(
                        self.store.clone(),
                        run.clone(),
                        effect.as_str(),
                        self.artifacts,
                        active.artifact_usage.clone(),
                    )
                    .read_only(),
                );
                let resolved =
                    super::media::resolve(&chat, &mut call_args, &artifacts.0, self.media).await;
                drop(artifacts);
                if let Err(error) = resolved {
                    return self
                        .model_failed(active, &phase, error, Some(provider_name), model)
                        .await;
                }
            }
        }

        // The started mark, then the call.
        let mut cell = active.cell.lock().await;
        if !Self::current(&cell, &phase) {
            return Flow::Continue;
        }
        let started = Input::ModelStarted {
            provider: provider_name.clone(),
            model: model.clone(),
            context: assembled,
        };
        if let Flow::Stop = self.commit(active, &mut cell, started).await {
            return Flow::Stop;
        }
        let Phase::Act {
            progress:
                Progress {
                    started: Some(Started { call: call_id, .. }),
                    ..
                },
            ..
        } = cell.record.phase.clone()
        else {
            return Flow::Continue;
        };
        let phase = cell.record.phase.clone();
        let deadline = self.deadline(&cell, cell.record.model_ms());
        drop(cell);

        let call = ModelCall {
            call: call_id.clone(),
            effect: effect.clone(),
            run: run.clone(),
            role: role.clone(),
            provider: provider_name.clone(),
            model: model.clone(),
            args: call_args,
            options,
            deadline_ms: deadline.ms,
            attempt: attempt as u64 + 1,
        };
        if self.tap.is_some() {
            let mut request = InvokeRequest::new(
                call_id.clone(),
                AdapterCapability::model(provider_name.clone()),
                run.clone(),
                call.args.clone(),
                deadline.ms,
            );
            request.effect = Some(effect.clone());
            request.options = call.options.clone();
            self.tap_value(MessageKind::InvokeRequest, &request);
        }
        let token = active.cancel.child();
        let sink = self
            .delta_sink(&run, &call_id, &role, false)
            .closed_by(token.clone());
        let began = self.clock.now_ms();
        let calling = {
            let (sink, stop, name) = (sink.clone(), token.clone(), provider_name.clone());
            stoppable(
                async move { provider.call(call, sink, stop).await },
                token.clone(),
                move |message| {
                    Err(ErrorObject::new(
                        ErrorCode::ModelFailed,
                        format!("the model provider {name} panicked: {message}"),
                    ))
                },
            )
        };
        let outcome = self.race(calling, deadline.at_ms, &token).await;
        sink.close();
        if !matches!(outcome, Raced::Done(_)) {
            token.cancel();
        }

        let mut cell = active.cell.lock().await;
        if !Self::current(&cell, &phase) {
            return Flow::Continue;
        }
        let duration = Some(self.clock.now_ms().saturating_sub(began));
        match outcome {
            Raced::Cancelled => Flow::Continue,
            Raced::Deadline if deadline.budget => self.elapsed_exceeded(active, &mut cell).await,
            Raced::Deadline => {
                let error = errors::deadline_exceeded("the model call", deadline.ms);
                self.commit(
                    active,
                    &mut cell,
                    Input::ModelFailed {
                        error,
                        provider: Some(provider_name),
                        model,
                    },
                )
                .await
            }
            Raced::Done(Err(error)) => {
                // Error `data` nests at most 100 levels (section 12, rule 8).
                let error =
                    super::bounds::error_too_deep(&error, ErrorCode::ModelFailed).unwrap_or(error);
                self.commit(
                    active,
                    &mut cell,
                    Input::ModelFailed {
                        error: error.from_model(),
                        provider: Some(provider_name),
                        model,
                    },
                )
                .await
            }
            Raced::Done(Ok(output)) => {
                let checked = super::bounds::output_too_deep(
                    &format!("the value of the model role {role}"),
                    &output.value,
                    &[],
                )
                .or_else(|| {
                    // The answer of a structured request (section 7.7, revision 1.4).
                    structured
                        .as_ref()
                        .and_then(|schema| super::structured::check(&output.value, schema).err())
                });
                if let Some(error) = checked {
                    return self
                        .commit(
                            active,
                            &mut cell,
                            Input::ModelFailed {
                                error,
                                provider: Some(provider_name),
                                model,
                            },
                        )
                        .await;
                }
                self.tap_value(
                    MessageKind::InvokeReply,
                    &InvokeReply::new(call_id, output.value.clone()),
                );
                let usage = output.effective_usage();
                let limited = cell.record.config.budget.as_ref().is_some_and(|budget| {
                    budget.max_tokens.is_some() || budget.max_cost_usd.is_some()
                });
                let facts = if limited {
                    self.facts(active, &cell.record, None).await
                } else {
                    Default::default()
                };
                self.commit(
                    active,
                    &mut cell,
                    Input::ModelCompleted {
                        value: output.value,
                        usage,
                        duration_ms: duration,
                        facts,
                    },
                )
                .await
            }
        }
    }

    // ------------------------------------------------------------------ tool actions

    async fn tool(
        self: &Arc<Self>,
        active: &Arc<ActiveRun>,
        mut cell: MutexGuard<'_, Cell>,
        effect: EffectId,
        action: Action,
        progress: Progress,
    ) -> Flow {
        let Action::Tool {
            name,
            args,
            workspace: named,
        } = action
        else {
            return Flow::Continue;
        };
        let phase = cell.record.phase.clone();
        let workspace_id = named.clone().or_else(|| cell.record.workspace.clone());
        let listed = cell
            .record
            .config
            .tools
            .iter()
            .flatten()
            .any(|tool| tool == &name);
        let registered = active
            .ext
            .tools
            .get(name.as_str())
            .filter(|_| listed)
            .cloned();

        // Recovery: a started mark without a result (section 10.3).
        if let Some(started) = progress.started.clone() {
            let Some(registered) = registered.as_ref() else {
                let input = Input::Reconciled {
                    outcome: reins_protocol::events::ReconcileOutcome::Unknown,
                    output: None,
                    revision_after: None,
                    cause: None,
                };
                return self.commit(active, &mut cell, input).await;
            };
            if !registered.spec.idempotent {
                let base_hashes = progress.base_hashes.clone();
                drop(cell);
                return self
                    .reconcile(
                        active,
                        &phase,
                        effect,
                        name,
                        args,
                        started,
                        base_hashes,
                        None,
                    )
                    .await;
            }
            // An idempotent tool is executed again, with a new call ID.
        }

        if !progress.authorized {
            if progress.request.is_some() {
                // Deferred and not answered: the run waits (its status says so).
                self.stop_driving(active);
                return Flow::Stop;
            }
            // 1. Lookup, argument validation, isolation.
            let Some(registered) = registered else {
                let error = errors::not_found("tool", "tool", name.as_str());
                return self
                    .commit(active, &mut cell, Input::ToolRejected { error })
                    .await;
            };
            let workspace = match &workspace_id {
                Some(id) => match active.workspace(id) {
                    // A discarded workspace is refused as one the run never had (section
                    // 10.10, revision 1.4).
                    Some(workspace)
                        if !cell.record.discarded(id)
                            && !DiscardedWorkspace::is_discarded(workspace.as_ref()) =>
                    {
                        Some(workspace)
                    }
                    found => {
                        let error = if found.is_some() || cell.record.discarded(id) {
                            ErrorObject::new(
                                ErrorCode::NotFound,
                                format!("the workspace {id} was discarded"),
                            )
                            .with_data("workspace", id.as_str())
                        } else {
                            errors::not_found("workspace", "workspace", id.as_str())
                        };
                        return self
                            .commit(active, &mut cell, Input::ToolRejected { error })
                            .await;
                    }
                },
                None => None,
            };
            let args_value = Value::Object(args.clone());
            if let Err(issues) = registered.input.validate(&args_value) {
                let issue = &issues[0];
                let error = errors::validation_failed_at(
                    "input",
                    &issue.path,
                    format!("the arguments of {name} are not valid: {}", issue.message),
                );
                return self
                    .commit(active, &mut cell, Input::ToolRejected { error })
                    .await;
            }
            if let Some(error) = self.isolation_unavailable(&registered, &name) {
                return self
                    .commit(active, &mut cell, Input::ToolRejected { error })
                    .await;
            }
            // 2. The permission check: earlier denial, grants, policy.
            let args_hash = crate::hash::args_hash(&args);
            if cell
                .record
                .denied(name.as_str(), &args_hash, workspace_id.as_ref())
            {
                let error = ErrorObject::new(
                    ErrorCode::Denied,
                    format!("{name} with these arguments was denied earlier in this run"),
                )
                .with_data_object(json!({"source": "previous"}));
                return self
                    .commit(active, &mut cell, Input::ToolRejected { error })
                    .await;
            }
            let effects = registered.spec.effects.clone();
            let run_grants = cell.record.config.grants.clone().unwrap_or_default();
            let workspace_grants = workspace
                .as_ref()
                .map(|workspace| workspace.grants())
                .unwrap_or_default();
            let uncovered: Vec<EffectClass> = effects
                .iter()
                .copied()
                .filter(|effect| {
                    !run_grants.contains(effect)
                        || (WORKSPACE_EFFECTS.contains(effect)
                            && !workspace_grants.contains(effect))
                })
                .collect();
            if !uncovered.is_empty() {
                let names: Vec<&str> = uncovered.iter().map(|effect| effect.as_str()).collect();
                let error = ErrorObject::new(
                    ErrorCode::Denied,
                    format!("the grants do not cover {}", names.join(", ")),
                )
                .with_data_object(json!({"source": "grants", "effects": names}));
                return self
                    .commit(active, &mut cell, Input::ToolRejected { error })
                    .await;
            }
            // What the tool itself refuses in the arguments. A patch that is no diff has no paths,
            // so the policy would judge something else than what is wrong with it.
            if let Err(error) = registered.tool.check(&args) {
                let error = if registered.tool.restricts_errors() {
                    error
                } else {
                    error.from_tool()
                };
                return self
                    .commit(active, &mut cell, Input::ToolRejected { error })
                    .await;
            }
            // A call that names the diff of a joined child (revision 1.4) has its text and its
            // paths once the reference is resolved, below.
            let patch_ref = registered.tool.patch_ref(&args);
            let mut patch = match &patch_ref {
                Some(_) => None,
                None => registered.tool.patch(&args),
            };
            let mut paths = match &patch_ref {
                Some(_) => None,
                None => registered.tool.paths(&args).or_else(|| {
                    patch
                        .as_deref()
                        .and_then(|text| diff_ref::patch_paths(registered.tool.as_ref(), text))
                }),
            };
            if let Some(error) = outside(paths.as_deref()) {
                return self
                    .commit(active, &mut cell, Input::ToolRejected { error })
                    .await;
            }
            let child_state = patch_ref
                .as_ref()
                .and_then(|reference| cell.record.child(&reference.run))
                .map(|child| child.state);
            let policy = cell.record.config.policy.clone();
            let deadline = self.deadline(&cell, cell.record.decide_ms());
            drop(cell);

            // The diff of a joined child is resolved, and checked against what changed here
            // since its base revision, before the policy is asked: the host is never asked to
            // approve a patch that cannot apply (revision 1.4).
            if let Some(reference) = &patch_ref {
                let resolved = match self
                    .resolve_patch_ref(&active.id, child_state, reference, registered.tool.as_ref())
                    .await
                {
                    Ok(resolved) => match &workspace {
                        Some(workspace) => {
                            diff_ref::overlap(workspace.as_ref(), &reference.run, &resolved)
                                .await
                                .map(|()| resolved)
                                .map_err(Unresolved::Refused)
                        }
                        None => Ok(resolved),
                    },
                    Err(unresolved) => Err(unresolved),
                };
                let resolved = match resolved {
                    Ok(resolved) => resolved,
                    Err(unresolved) => return self.unresolved(active, &phase, unresolved).await,
                };
                if let Some(error) = outside(Some(resolved.touched.as_slice())) {
                    return self.rejected(active, &phase, error).await;
                }
                paths = Some(resolved.touched);
                patch = Some(resolved.text);
            }

            // The binding of a possible approval, and the policy's decision.
            let revision = match &workspace {
                Some(workspace) => workspace.revision().await.ok(),
                None => None,
            };
            let patch_artifact = patch.as_ref().map(|text| {
                ArtifactRecord::new(
                    ArtifactKind::Diff,
                    Some("text/x-diff"),
                    text.clone().into_bytes(),
                )
            });
            let mut base_hashes = None;
            if let (Some(workspace), Some(_)) = (&workspace, &patch) {
                let mut hashes = std::collections::BTreeMap::new();
                for path in paths.iter().flatten() {
                    match workspace.hash(path).await {
                        Ok(hash) => {
                            hashes.insert(path.clone(), hash);
                        }
                        // A file whose digest cannot be read cannot be bound to an approval
                        // (reading it as absent would bind the call to the wrong content): the
                        // call is rejected with the workspace's error and nothing runs.
                        Err(error) => return self.rejected(active, &phase, error).await,
                    }
                }
                base_hashes = Some(hashes);
            }
            // A host policy, or a policy a worker serves (revision 1.4): both are asked the
            // same query, the worker's under the query ID `<effect>/policy`.
            let served = match &policy {
                Some(ConfigPolicy::Host(host)) => Some((
                    host.name.as_str().to_owned(),
                    format!("the host policy {}", host.name),
                )),
                Some(ConfigPolicy::Worker(worker)) => Some((
                    super::worker_policy_key(worker),
                    format!("the policy {} of the worker {}", worker.name, worker.worker),
                )),
                _ => None,
            };
            let (decision, reason, rule, deadline_ms) = match (served, policy) {
                (Some((key, label)), _) => {
                    // The host policy may read the patch through `artifact` while it decides
                    // (section 7.8): store it first. Content-addressed, so storing it again with
                    // the decision changes nothing.
                    if let Some(artifact) = &patch_artifact {
                        if let Err(error) =
                            self.store.put_artifact(&active.id, artifact.clone()).await
                        {
                            let mut cell = active.cell.lock().await;
                            if !Self::current(&cell, &phase) {
                                return Flow::Continue;
                            }
                            if matches!(error, crate::store::StoreError::Unavailable(_)) {
                                self.recover_later(active, &mut cell);
                            } else {
                                self.evict(active, &mut cell);
                            }
                            self.stop_driving(active);
                            return Flow::Stop;
                        }
                    }
                    let query = PolicyQuery {
                        effect: effect.clone(),
                        tool: name.clone(),
                        args: args.clone(),
                        args_hash: args_hash.clone(),
                        effects: effects.clone(),
                        workspace: workspace_id.clone(),
                        workspace_revision: revision.clone(),
                        paths: paths.clone(),
                        patch_ref: patch_artifact
                            .as_ref()
                            .map(|artifact| artifact.descriptor.reference.clone()),
                    };
                    let policy = active.ext.policies.get(key.as_str()).cloned();
                    // The query's own token: told why when the engine stops waiting (section
                    // 7.8, revision 1.4).
                    let token = active.cancel.child();
                    match policy {
                        // Not resolved here (at recovery), or its worker is gone: deny.
                        None => (
                            PolicyDecisionKind::Deny,
                            Some(format!("{label} is not available")),
                            None,
                            None,
                        ),
                        Some(policy) => match self
                            .race(
                                stoppable(
                                    {
                                        let stop = token.clone();
                                        let wait = deadline.ms;
                                        async move { policy.decide_within(query, wait, stop).await }
                                    },
                                    token.clone(),
                                    {
                                        let label = label.clone();
                                        move |message| PolicyDecision {
                                            decision: PolicyDecisionKind::Deny,
                                            reason: Some(format!("{label} panicked: {message}")),
                                            deadline_ms: None,
                                        }
                                    },
                                ),
                                deadline.at_ms,
                                &token,
                            )
                            .await
                        {
                            Raced::Done(answer) => {
                                (answer.decision, answer.reason, None, answer.deadline_ms)
                            }
                            Raced::Deadline => (
                                PolicyDecisionKind::Deny,
                                Some(format!("{label} did not answer in time")),
                                None,
                                None,
                            ),
                            Raced::Cancelled => return Flow::Continue,
                        },
                    }
                }
                (None, other) => {
                    let rules = match other {
                        Some(ConfigPolicy::Static(rules)) => rules,
                        _ => StaticPolicy {
                            default: PolicyDecisionKind::Deny,
                            rules: None,
                        },
                    };
                    let verdict =
                        crate::policy::evaluate(&rules, name.as_str(), &effects, paths.as_deref());
                    (
                        verdict.decision.decision,
                        verdict.decision.reason,
                        verdict.rule,
                        verdict.decision.deadline_ms,
                    )
                }
            };
            let binding = Binding {
                workspace: workspace_id.clone(),
                workspace_revision: revision,
                paths,
                base_hashes,
                patch: patch_artifact,
            };
            let mut cell = active.cell.lock().await;
            if !Self::current(&cell, &phase) {
                return Flow::Continue;
            }
            let input = Input::PolicyDecided {
                decision,
                reason,
                rule,
                deadline_ms,
                args_hash,
                effects,
                binding,
            };
            return self.commit(active, &mut cell, input).await;
        }

        // Authorized. An action the host allowed runs only while its binding holds.
        let Some(registered) = registered else {
            let error = errors::not_found("tool", "tool", name.as_str());
            return self
                .commit(active, &mut cell, Input::ToolRejected { error })
                .await;
        };
        // The engine that executes must provide the isolation (section 10.12), whichever engine
        // authorized the action: an approval may be resolved on another machine than the one
        // that asked for it, and a recovered run may move to one.
        if let Some(error) = self.isolation_unavailable(&registered, &name) {
            return self
                .commit(active, &mut cell, Input::ToolRejected { error })
                .await;
        }
        // The binding is verified before the first start only: an idempotent tool executed
        // again after a started mark is the same allowed action, and its own first execution
        // may have changed what the request was bound to.
        if let (Some(request), None) = (&progress.request, &progress.started) {
            if let Some(PendingRequest::Approval(view)) = cell
                .record
                .request(request.as_str())
                .map(|found| found.view.clone())
            {
                if binding_broken(active, &view).await.is_some() {
                    return self
                        .commit(
                            active,
                            &mut cell,
                            Input::BindingBroken {
                                request: request.clone(),
                            },
                        )
                        .await;
                }
            }
        }
        // The diff the call applies: the one its authorization was bound to. A diff of a joined
        // child is resolved again; it is immutable, so this gives the same text.
        let child_state = Self::patch_child_state(&registered, &args, &cell.record);
        let patch = match self
            .call_patch(&active.id, &registered, &args, child_state)
            .await
        {
            Ok(patch) => patch,
            Err(unresolved) => {
                drop(cell);
                return self.unresolved(active, &phase, unresolved).await;
            }
        };
        let workspace = workspace_id.as_ref().and_then(|id| active.workspace(id));
        let run_grants = cell.record.config.grants.clone().unwrap_or_default();
        let handle = match &workspace {
            Some(workspace) => {
                match handle(workspace.as_ref(), &run_grants, &registered.spec.effects).await {
                    Ok(handle) => Some(handle),
                    Err(error) => {
                        return self
                            .commit(active, &mut cell, Input::ToolRejected { error })
                            .await
                    }
                }
            }
            None => None,
        };
        let started = Input::ToolStarted {
            workspace: workspace_id.clone(),
            revision: handle.as_ref().map(|handle| handle.revision.clone()),
        };
        if let Flow::Stop = self.commit(active, &mut cell, started).await {
            return Flow::Stop;
        }
        let Phase::Act {
            progress:
                Progress {
                    started: Some(Started { call: call_id, .. }),
                    ..
                },
            ..
        } = cell.record.phase.clone()
        else {
            return Flow::Continue;
        };
        let phase = cell.record.phase.clone();
        let deadline = self.deadline(&cell, cell.record.tool_ms());
        let run = cell.record.run.clone();
        let next_workspace = Arc::new(AtomicU64::new(cell.record.counters.workspaces));
        let default_workspace = cell.record.workspace.clone();
        drop(cell);

        let sources: HashMap<WorkspaceId, Arc<dyn crate::workspace::Workspace>> =
            super::lock(&active.workspaces).clone();
        let discards = Discards::new(
            run.clone(),
            default_workspace,
            sources.keys().cloned(),
            self.workspaces.clone(),
        );
        let allocate = {
            let next = next_workspace.clone();
            Arc::new(move || {
                crate::ids::scoped(
                    crate::ids::ScopedKind::Workspace,
                    next.fetch_add(1, Ordering::SeqCst) + 1,
                )
            })
        };
        // A fork replaces what it finds under its identifier, which a later owner of the run
        // allocates as well: it is made only while this engine has the run. A tool may keep the
        // call, which must not keep the engine and its store.
        let confirm = {
            let (inner, active) = (Arc::downgrade(self), Arc::downgrade(active));
            Arc::new(move || {
                let current = inner.upgrade().zip(active.upgrade());
                Box::pin(async move {
                    match current {
                        Some((inner, active)) => inner.confirm(&active).await,
                        None => Err(super::shut_down()),
                    }
                }) as crate::time::BoxFuture<_>
            })
        };
        let forks = Forks::new(sources, allocate).confirmed_by(confirm);
        let mut call = ToolCall::for_test(name.clone(), args.clone());
        call.call = call_id.clone();
        call.effect = effect.clone();
        call.run = run.clone();
        call.deadline_ms = deadline.ms;
        call.handle = handle.clone();
        call.workspace = workspace.clone();
        call.patch = patch;
        call.base_hashes = progress.base_hashes.clone();
        call.forks = Some(forks.clone());
        call.discards = Some(discards.clone());
        // Puts and reads while the call is in flight (section 5.5, revision 1.4).
        let artifacts = CloseOnDrop(crate::artifacts::Artifacts::new(
            self.store.clone(),
            run.clone(),
            call_id.as_str(),
            self.artifacts,
            active.artifact_usage.clone(),
        ));
        call.artifacts = Some(artifacts.0.clone());
        if self.tap.is_some() {
            let mut request = InvokeRequest::new(
                call_id.clone(),
                AdapterCapability::tool(name.clone()),
                run.clone(),
                args.clone(),
                deadline.ms,
            );
            request.effect = Some(effect.clone());
            request.handles = handle.clone().map(|handle| Handles {
                workspace: Some(handle),
            });
            self.tap_value(MessageKind::InvokeRequest, &request);
        }
        let token = active.cancel.child();
        let sink = self
            .delta_sink(&run, &call_id, &name, true)
            .closed_by(token.clone());
        let began = self.clock.now_ms();
        let tool = registered.tool.clone();
        let restricted = tool.restricts_errors();
        let in_flight = self.calls.begin(&run);
        let invoking = {
            let (sink, stop, name) = (sink.clone(), token.clone(), name.clone());
            stoppable(
                async move {
                    let _in_flight = in_flight;
                    tool.invoke(call, sink, stop).await
                },
                token.clone(),
                move |message| {
                    Err(ErrorObject::new(
                        ErrorCode::ToolFailed,
                        format!("the tool {name} panicked: {message}"),
                    ))
                },
            )
        };
        let outcome = self.race(invoking, deadline.at_ms, &token).await;
        sink.close();
        drop(artifacts);
        // The next call allocates the same identifiers.
        forks.close();
        if !matches!(outcome, Raced::Done(_)) {
            token.cancel();
        }
        let discarded = discards.discarded();
        // What is left of a workspace the call discarded, whatever the call's outcome: what a
        // recovery would open (it is dropped once the record marks it).
        for id in &discarded {
            let Some(gone) = active.workspace(id) else {
                continue;
            };
            if DiscardedWorkspace::is_discarded(gone.as_ref()) {
                continue;
            }
            let revision = match gone.revision().await {
                Ok(revision) => revision,
                Err(_) => gone.base_revision(),
            };
            let left =
                DiscardedWorkspace::new(id.clone(), gone.kind(), gone.base_revision(), revision)
                    .with_grants(gone.grants());
            super::lock(&active.workspaces).insert(id.clone(), Arc::new(left));
        }
        // A workspace the call discarded has no revision after it.
        let revision_after = match &workspace {
            Some(workspace) if !discarded.contains(workspace.id()) => {
                workspace.revision().await.ok()
            }
            _ => None,
        };

        let mut cell = active.cell.lock().await;
        if !Self::current(&cell, &phase) {
            return Flow::Continue;
        }
        let duration_ms = Some(self.clock.now_ms().saturating_sub(began));
        match outcome {
            Raced::Cancelled => Flow::Continue,
            Raced::Deadline if deadline.budget => self.elapsed_exceeded(active, &mut cell).await,
            Raced::Deadline => {
                let error = errors::deadline_exceeded(&format!("{name}"), deadline.ms);
                self.commit(active, &mut cell, Input::ToolFailed { error, duration_ms })
                    .await
            }
            Raced::Done(Err(error)) => {
                // A tool that is not idempotent and lost the process serving the call is
                // reconciled at once, as after a restart (section 10.3, revision 1.4). The
                // started mark exists: it was committed before the call.
                if error.code == ErrorCode::UnknownOutcome && !registered.spec.idempotent {
                    if let Phase::Act {
                        progress:
                            Progress {
                                started: Some(started),
                                base_hashes,
                                ..
                            },
                        ..
                    } = cell.record.phase.clone()
                    {
                        drop(cell);
                        let in_call = InCall {
                            cause: super::bounds::shallow(error),
                            deadline,
                        };
                        return self
                            .reconcile(
                                active,
                                &phase,
                                effect,
                                name,
                                args,
                                started,
                                base_hashes,
                                Some(in_call),
                            )
                            .await;
                    }
                }
                // Error `data` nests at most 100 levels (section 12, rule 8).
                let error =
                    super::bounds::error_too_deep(&error, ErrorCode::ToolFailed).unwrap_or(error);
                self.commit(
                    active,
                    &mut cell,
                    Input::ToolFailed {
                        error: if restricted { error } else { error.from_tool() },
                        duration_ms,
                    },
                )
                .await
            }
            Raced::Done(Ok(output)) => {
                if let Some(error) = self.refused_output(&cell.record, &registered, &name, &output)
                {
                    return self
                        .commit(active, &mut cell, Input::ToolFailed { error, duration_ms })
                        .await;
                }
                let mut reply = InvokeReply::new(call_id.clone(), output.value.clone());
                if !output.evidence.is_empty() {
                    reply.evidence = Some(output.evidence.clone());
                }
                self.tap_value(MessageKind::InvokeReply, &reply);
                let mut forked = Vec::new();
                for created in forks.created() {
                    let id = created.workspace.id().clone();
                    let mut record =
                        WorkspaceRecord::new(id.clone(), created.workspace.base_revision());
                    record.parent = Some(created.parent.clone());
                    forked.push(record);
                    super::lock(&active.workspaces).insert(id, created.workspace.clone());
                }
                for id in &discarded {
                    super::lock(&active.workspaces).remove(id);
                }
                let input = Input::ToolCompleted {
                    value: output.value,
                    evidence: output.evidence,
                    revision_after,
                    duration_ms,
                    forked,
                    discarded,
                };
                self.commit(active, &mut cell, input).await
            }
        }
    }

    /// Reject the tool call of `phase` with `error`, after the run's lock was released while
    /// the call was checked: nothing happens when the run moved on meanwhile.
    async fn rejected(
        self: &Arc<Self>,
        active: &Arc<ActiveRun>,
        phase: &Phase,
        error: ErrorObject,
    ) -> Flow {
        let mut cell = active.cell.lock().await;
        if !Self::current(&cell, phase) {
            return Flow::Continue;
        }
        self.commit(active, &mut cell, Input::ToolRejected { error })
            .await
    }

    /// A diff reference that did not resolve: the call is rejected with the refusal; a store
    /// that does not answer gives the run up here, to be recovered when it answers (the
    /// resolution is made again then); any other store failure rejects the call.
    async fn unresolved(
        self: &Arc<Self>,
        active: &Arc<ActiveRun>,
        phase: &Phase,
        unresolved: Unresolved,
    ) -> Flow {
        let error = match unresolved {
            Unresolved::Refused(error) => error,
            Unresolved::Store(crate::store::StoreError::Unavailable(_), _) => {
                let mut cell = active.cell.lock().await;
                if !Self::current(&cell, phase) {
                    return Flow::Continue;
                }
                self.recover_later(active, &mut cell);
                self.stop_driving(active);
                return Flow::Stop;
            }
            Unresolved::Store(error, run) => {
                errors::internal(format!("the store failed for the run {run}: {error}"))
            }
        };
        self.rejected(active, phase, error).await
    }

    /// The state the record gives the child whose diff a call of `registered` with `args`
    /// names, if it names one.
    fn patch_child_state(
        registered: &RegisteredTool,
        args: &serde_json::Map<String, Value>,
        record: &RunRecord,
    ) -> Option<ChildState> {
        let reference = registered.tool.patch_ref(args)?;
        record.child(&reference.run).map(|child| child.state)
    }

    /// The diff a call of `registered` with `args` applies ([`ToolCall::patch`]): the tool's
    /// [`patch`](crate::tool::Tool::patch), or the resolved diff of a joined child (`state` is
    /// the child's in the run's record).
    async fn call_patch(
        &self,
        run: &reins_protocol::ident::RunId,
        registered: &RegisteredTool,
        args: &serde_json::Map<String, Value>,
        state: Option<ChildState>,
    ) -> Result<Option<String>, Unresolved> {
        match registered.tool.patch_ref(args) {
            None => Ok(registered.tool.patch(args)),
            Some(reference) => self
                .resolve_patch_ref(run, state, &reference, registered.tool.as_ref())
                .await
                .map(|resolved| Some(resolved.text)),
        }
    }

    /// Check what a tool returned where it enters, in this order: the nesting of its value and
    /// of its evidence `data` (section 12, rule 8), its output schema (section 10.4), and the
    /// evidence bounds (section 5.3): each item, and the evidence of the revision the call's
    /// handle carried, as it would be bound. The error the call fails with, if any.
    fn refused_output(
        &self,
        record: &RunRecord,
        registered: &super::RegisteredTool,
        name: &Name,
        output: &ToolOutput,
    ) -> Option<ErrorObject> {
        if let Some(error) = super::bounds::output_too_deep(
            &format!("the value of {name}"),
            &output.value,
            &output.evidence,
        ) {
            return Some(error);
        }
        if let Some(problem) = registered
            .output
            .as_ref()
            .and_then(|schema| schema.validate(&output.value).err())
        {
            let issue = &problem[0];
            return Some(errors::validation_failed_at(
                "output",
                &issue.path,
                format!(
                    "the value of {name} does not satisfy its output schema: {}",
                    issue.message
                ),
            ));
        }
        if output.evidence.is_empty() {
            return None;
        }
        let Phase::Act {
            effect,
            progress:
                Progress {
                    started: Some(started),
                    ..
                },
            ..
        } = &record.phase
        else {
            return None;
        };
        let bound: Vec<BoundEvidence> = output
            .evidence
            .iter()
            .map(|item| BoundEvidence {
                name: item.name.clone(),
                passed: item.passed,
                summary: item.summary.clone(),
                data: item.data.clone(),
                call: started.call.clone(),
                effect: effect.clone(),
                tool: name.clone(),
                workspace: started.workspace.clone(),
                revision: started.revision.clone(),
            })
            .collect();
        let ledger_bytes = record
            .ledger
            .iter()
            .filter(|item| item.revision == started.revision)
            .map(super::bounds::json_size)
            .fold(0u64, u64::saturating_add);
        super::bounds::evidence_over(
            &self.results,
            name.as_str(),
            &output.evidence,
            &bound,
            ledger_bytes,
        )
    }

    /// Determine what happened to an interrupted call of a tool that is not idempotent: after a
    /// restart (`in_call` is `None`), or at once when the call itself failed with
    /// `unknown_outcome` (section 10.3, revision 1.4).
    #[allow(clippy::too_many_arguments)]
    async fn reconcile(
        self: &Arc<Self>,
        active: &Arc<ActiveRun>,
        phase: &Phase,
        effect: EffectId,
        name: Name,
        args: serde_json::Map<String, Value>,
        started: Started,
        base_hashes: Option<reins_protocol::common::BaseHashes>,
        in_call: Option<InCall>,
    ) -> Flow {
        let Some(registered) = active.ext.tools.get(name.as_str()).cloned() else {
            return Flow::Continue;
        };
        let workspace = started
            .workspace
            .as_ref()
            .and_then(|id| active.workspace(id));
        let (run_grants, deadline, run, child_state) = {
            let cell = active.cell.lock().await;
            (
                cell.record.config.grants.clone().unwrap_or_default(),
                // In the call, what is left of the call's deadline; after a restart, a new one.
                match &in_call {
                    Some(in_call) => Deadline {
                        ms: in_call.deadline.at_ms.saturating_sub(self.clock.now_ms()),
                        ..in_call.deadline
                    },
                    None => self.deadline(&cell, cell.record.tool_ms()),
                },
                cell.record.run.clone(),
                Self::patch_child_state(&registered, &args, &cell.record),
            )
        };
        // The diff the call applies, as at its execution; a reference that no longer resolves
        // leaves the tool without it (it can then only tell from what it reads itself).
        let patch = self
            .call_patch(&run, &registered, &args, child_state)
            .await
            .ok()
            .flatten();
        let mut handle = match &workspace {
            Some(workspace) => handle(workspace.as_ref(), &run_grants, &registered.spec.effects)
                .await
                .ok(),
            None => None,
        };
        if let (Some(handle), Some(revision)) = (&mut handle, &started.revision) {
            handle.revision = revision.clone();
        }
        let mut call = ToolCall::for_test(name.clone(), args);
        call.call = started.call.clone();
        call.effect = effect;
        call.run = run;
        call.deadline_ms = deadline.ms;
        call.handle = handle;
        call.workspace = workspace.clone();
        call.patch = patch;
        call.base_hashes = base_hashes;
        let tool = registered.tool.clone();
        // The reconciliation's own token: it says why the engine stopped waiting (section 7.5).
        let token = active.cancel.child();
        let reconciling = {
            let (in_flight, stop) = (self.calls.clone(), token.clone());
            let restarted = in_call.is_none();
            stoppable(
                async move {
                    // The interrupted call may still be winding down in this engine: what the
                    // tool says of it holds only once it has ended.
                    if restarted && !in_flight.ended_by(&call.run, calls::deadline()).await {
                        return Reconciliation::Unknown;
                    }
                    tool.reconcile_within(call, stop).await
                },
                token.clone(),
                |_| Reconciliation::Unknown,
            )
        };
        let outcome = match self.race(reconciling, deadline.at_ms, &token).await {
            Raced::Done(outcome) => outcome,
            Raced::Deadline => Reconciliation::Unknown,
            Raced::Cancelled => return Flow::Continue,
        };
        let revision_after = match &workspace {
            Some(workspace) => workspace.revision().await.ok(),
            None => None,
        };
        let mut cell = active.cell.lock().await;
        if !Self::current(&cell, phase) {
            return Flow::Continue;
        }
        use reins_protocol::events::ReconcileOutcome;
        let cause = in_call.map(|in_call| in_call.cause);
        let input = match outcome {
            // The reconstructed result enters the run like a returned one, with the same checks.
            Reconciliation::Applied(output) => {
                let output = match self.refused_output(&cell.record, &registered, &name, &output) {
                    Some(error) => Err(error),
                    None => Ok((output.value, output.evidence)),
                };
                Input::Reconciled {
                    outcome: ReconcileOutcome::Applied,
                    output: Some(output),
                    revision_after,
                    cause: None,
                }
            }
            Reconciliation::NotApplied => Input::Reconciled {
                outcome: ReconcileOutcome::NotApplied,
                output: None,
                revision_after,
                cause,
            },
            Reconciliation::Unknown => Input::Reconciled {
                outcome: ReconcileOutcome::Unknown,
                output: None,
                revision_after,
                cause,
            },
        };
        self.commit(active, &mut cell, input).await
    }
}

/// What a reconciliation during the call adds to one after a restart (section 10.3, revision
/// 1.4).
struct InCall {
    /// The error the call failed with (`unknown_outcome`), without `data` that nests too deeply.
    cause: ErrorObject,
    /// The call's deadline: the reconciliation gets what is left of it.
    deadline: Deadline,
}

/// `validation_failed` for the first of `paths` that leaves its workspace, if any.
fn outside(paths: Option<&[String]>) -> Option<ErrorObject> {
    let bad = paths?.iter().find(|path| !confined(path))?;
    Some(errors::validation_failed_at(
        "input",
        "",
        format!("the call names a path outside its workspace: {bad:?}"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_must_stay_inside_the_workspace() {
        for good in ["a.py", "src/lib.rs", "a/b/c"] {
            assert!(confined(good), "{good}");
        }
        for bad in [
            "",
            "/etc/passwd",
            "../x",
            "a/../../b",
            "a//b",
            "./a",
            "a\\b",
        ] {
            assert!(!confined(bad), "{bad}");
        }
    }

    /// Sets its flag when the future holding it is dropped, which is what an abort does.
    struct Dropped(Arc<std::sync::atomic::AtomicBool>);

    impl Drop for Dropped {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    /// A model or tool call whose caller gives up (a cancel, a deadline) is told to stop and may
    /// still wind down: its task is not aborted before it has seen the stop (section 10.7).
    #[tokio::test]
    async fn a_call_given_up_is_told_to_stop_before_its_task_is_aborted() {
        let stop = CancelToken::new();
        let told = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let call = {
            let (observed, told) = (stop.clone(), told.clone());
            stoppable(
                async move {
                    observed.cancelled().await;
                    told.store(true, Ordering::SeqCst);
                },
                stop.clone(),
                |_| (),
            )
        };
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), call)
                .await
                .is_err(),
            "the call waits"
        );
        for _ in 0..200 {
            if told.load(Ordering::SeqCst) {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(stop.is_cancelled());
        assert!(
            told.load(Ordering::SeqCst),
            "the call saw the stop and ended on its own"
        );
    }

    /// A call that ignores the stop is aborted once the grace period is over.
    #[tokio::test(start_paused = true)]
    async fn a_call_that_ignores_the_stop_is_aborted_after_the_grace_period() {
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let call = {
            let guard = Dropped(dropped.clone());
            stoppable(
                async move {
                    let _guard = guard;
                    tokio::time::sleep(std::time::Duration::from_secs(3_600)).await;
                },
                CancelToken::new(),
                |_| (),
            )
        };
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), call)
                .await
                .is_err()
        );
        tokio::time::sleep(std::time::Duration::from_millis(STOP_GRACE_MS / 2)).await;
        assert!(
            !dropped.load(Ordering::SeqCst),
            "still within the grace period"
        );
        tokio::time::sleep(std::time::Duration::from_millis(STOP_GRACE_MS)).await;
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert!(
            dropped.load(Ordering::SeqCst),
            "aborted after the grace period"
        );
    }

    /// Other extensions (a controller, a policy) are dropped at once when their caller gives up.
    #[tokio::test(start_paused = true)]
    async fn an_isolated_extension_is_aborted_at_once() {
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let call = {
            let guard = Dropped(dropped.clone());
            isolated(
                async move {
                    let _guard = guard;
                    tokio::time::sleep(std::time::Duration::from_secs(3_600)).await;
                },
                |_| (),
            )
        };
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), call)
                .await
                .is_err()
        );
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert!(dropped.load(Ordering::SeqCst));
    }
}
