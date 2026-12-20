//! The session reducer: `(RunRecord, Input) → (RunRecord, events, effect records, artifacts)`.
//!
//! The reducer is pure. It performs no I/O, reads no clock (the time is an argument) and calls no
//! adapter. The engine gathers facts (the decision of the controller, the result of a tool, the
//! revision and diff of a workspace), hands them to [`reduce`] as an [`Input`], and commits what
//! comes back as one atomic transaction. All rules of section 10 that decide *what is recorded* live
//! here: revisions and effect IDs, the events and their order (section 8.14), signals at step
//! boundaries, the requests' lifecycle, denials, evidence binding, the verification gate, budget
//! checks after model calls, model fallback, reconciliation outcomes, cancellation and the final
//! result. Because it is pure it can be unit tested and replayed without an engine.

use reins_protocol::capability::Capability;
use reins_protocol::common::{
    ApprovalDecision, BaseHashes, BoundEvidence, DiffRef, EffectClass, Evidence,
    PolicyDecisionKind, RunStatus,
};
use reins_protocol::controller::{Action, ControllerEvent, ToolOutput as WireToolOutput};
use reins_protocol::events::{
    ActionSummary, ActiveStatus, ApprovalExpired, ApprovalInvalidated, ApprovalRequested,
    ApprovalResolved, BudgetExceeded, BudgetLimit, CheckpointSaved, ContextAssembled, ContextItem,
    Custom, EffectReconciled, Event, EvidenceRecorded, InputExpired, InputRequested, InputResolved,
    ModelCompleted, ModelFailed, ModelStarted, PolicyDecided, ReconcileOutcome, RunCancelled,
    RunCompleted, RunFailed, RunResumed, RunStatusChanged, SignalAccepted, SignalDelivered,
    StepDecided, ToolCompleted, ToolFailed, ToolStarted,
};
use reins_protocol::host::{PendingApproval, PendingInput, PendingRequest, ResolveResponse};
use reins_protocol::ident::{
    CallId, Digest, EffectId, Name, RequestId, RevisionId, SignalId, WorkspaceId,
};
use reins_protocol::{CompiledSchema, ErrorCode, ErrorObject};
use serde_json::{json, Map, Value};

use crate::controller::Decision;
use crate::error::{errors, WithDataObject};
use crate::ids::ScopedKind;
use crate::record::{
    Denial, FinalResult, Phase, Progress, QueuedSignal, RequestRecord, RequestState, RunRecord,
    Started,
};
use crate::store::{ArtifactRecord, EffectRecord};
use crate::time::timestamp;

/// Payloads larger than this many bytes travel as artifact references (`args_ref`, `value_ref`).
pub const INLINE_LIMIT: usize = 65_536;

/// Facts about a workspace revision the reducer needs to end a run or to check a `finish`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Facts {
    /// The workspace, when the run has one (for a `finish`: the candidate workspace).
    pub workspace: Option<WorkspaceId>,
    /// Its current revision: the candidate revision of a `finish`.
    pub revision: Option<RevisionId>,
    /// The diffs from the workspace's base revision to `revision`.
    pub diffs: Vec<DiffRef>,
    /// The artifacts the diffs refer to.
    pub artifacts: Vec<ArtifactRecord>,
    /// Set when the candidate workspace named by a `finish` does not exist.
    pub unknown_workspace: bool,
}

/// The binding of an approval request, gathered by the engine when policy defers.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Binding {
    /// The workspace the action runs on.
    pub workspace: Option<WorkspaceId>,
    /// Its revision when the request was made.
    pub workspace_revision: Option<RevisionId>,
    /// The paths the call touches, when the tool can tell.
    pub paths: Option<Vec<String>>,
    /// For a patch: the digest of every file it touches (`None`: must not exist).
    pub base_hashes: Option<BaseHashes>,
    /// For a patch: the diff, stored as an artifact.
    pub patch: Option<ArtifactRecord>,
}

/// The context assembled for a model call.
#[derive(Clone, Debug, PartialEq)]
pub struct Assembled {
    /// The builder's name.
    pub builder: Name,
    /// The candidate items.
    pub items: Vec<ContextItem>,
    /// Bytes of the selected items.
    pub bytes: u64,
    /// Tokens, when known.
    pub tokens: Option<u64>,
}

/// One fact for the reducer.
#[derive(Clone, Debug, PartialEq)]
pub enum Input {
    /// A process recovered the run (`run.resumed`).
    Resumed,
    /// A host accepted a signal.
    Signal {
        /// Its content.
        input: Value,
    },
    /// The engine accepted the decision of the current revision (after checking it exactly as a
    /// wire reply). For `finish`, `facts` describe the candidate; for `fail`, the partial result.
    Decided {
        /// The decision.
        decision: Decision,
        /// Facts for `finish` and `fail`.
        facts: Option<Facts>,
    },
    /// The controller produced no acceptable decision: the run fails with `controller_failed`.
    DecideFailed {
        /// The rejected cause.
        cause: ErrorObject,
        /// The partial result.
        facts: Facts,
    },
    /// A limit was reached before a decide request or by elapsed time.
    BudgetExceeded {
        /// The limit.
        limit: BudgetLimit,
        /// Its maximum.
        max: f64,
        /// What was used.
        used: f64,
        /// The partial result.
        facts: Facts,
    },
    /// The engine failed in a way the run cannot continue from (`internal`).
    Failed {
        /// The error.
        error: ErrorObject,
        /// The partial result.
        facts: Facts,
    },
    /// The host cancelled the run.
    Cancel {
        /// Why, for people.
        reason: Option<String>,
        /// The partial result.
        facts: Facts,
    },
    /// A model attempt is about to be invoked: records the started mark (`model.started`, and
    /// `context.assembled` when a builder ran).
    ModelStarted {
        /// The provider of the binding being tried.
        provider: Name,
        /// The provider's model identifier.
        model: Option<String>,
        /// The assembled context.
        context: Option<Assembled>,
    },
    /// The model attempt returned.
    ModelCompleted {
        /// The complete output.
        value: Value,
        /// Token counts and cost.
        usage: Option<reins_protocol::common::ModelUsage>,
        /// How long the call took.
        duration_ms: Option<u64>,
        /// The partial result, in case a limit is reached.
        facts: Facts,
    },
    /// The model action failed: no such role, a builder error, or the attempt failed. Falls back
    /// to the next binding when the error is `model_failed` or `deadline_exceeded` and one is left.
    ModelFailed {
        /// The error.
        error: ErrorObject,
        /// The provider of the attempt, when one was invoked.
        provider: Option<Name>,
        /// Its model identifier.
        model: Option<String>,
    },
    /// The tool action failed before a permission decision: unknown tool, invalid arguments,
    /// isolation, an earlier denial or the grants.
    ToolRejected {
        /// The error.
        error: ErrorObject,
    },
    /// Policy decided about the tool action.
    PolicyDecided {
        /// The decision.
        decision: PolicyDecisionKind,
        /// Why.
        reason: Option<String>,
        /// The index of the deciding static rule.
        rule: Option<u64>,
        /// With `defer`: when the request expires, in milliseconds from now.
        deadline_ms: Option<u64>,
        /// The digest of the arguments.
        args_hash: Digest,
        /// The declared effects.
        effects: Vec<EffectClass>,
        /// With `defer`: the binding of the approval request.
        binding: Binding,
    },
    /// A response to a pending request, checked by [`check_resolve`].
    Resolved {
        /// The request.
        request: RequestId,
        /// The response.
        response: ResolveResponse,
    },
    /// A pending request expired.
    Expired {
        /// The request.
        request: RequestId,
    },
    /// What a pending approval request is bound to changed.
    Invalidated {
        /// The request.
        request: RequestId,
        /// Why.
        reason: String,
        /// The revision the workspace has now.
        workspace_revision: Option<RevisionId>,
    },
    /// The host allowed the action, but before execution its binding no longer holds.
    BindingBroken {
        /// The request.
        request: RequestId,
    },
    /// A tool attempt is about to be invoked: records the started mark (`tool.started`).
    ToolStarted {
        /// The workspace of the call.
        workspace: Option<WorkspaceId>,
        /// The revision of its handle.
        revision: Option<RevisionId>,
    },
    /// The tool returned a value (already checked against `output_schema`).
    ToolCompleted {
        /// The value.
        value: Value,
        /// The tool's observations; the reducer binds them.
        evidence: Vec<Evidence>,
        /// The revision of the workspace after the call.
        revision_after: Option<RevisionId>,
        /// How long the call took.
        duration_ms: Option<u64>,
        /// Workspaces the call created (forks), numbered after the run's existing workspaces.
        forked: Vec<crate::record::WorkspaceRecord>,
        /// Workspaces the call discarded (section 10.10, revision 1.4); their records are
        /// marked.
        discarded: Vec<WorkspaceId>,
    },
    /// The tool attempt failed.
    ToolFailed {
        /// The error.
        error: ErrorObject,
        /// How long the call took.
        duration_ms: Option<u64>,
    },
    /// The engine determined what happened to an interrupted call of a tool that is not
    /// idempotent: after a restart, or at once when the call failed with `unknown_outcome`
    /// (section 10.3; revision 1.4).
    Reconciled {
        /// The outcome.
        outcome: ReconcileOutcome,
        /// For `applied`: the reconstructed result, or the error it was refused with where it
        /// entered (its nesting, output schema or evidence bounds); the call then fails with it.
        output: Option<Result<(Value, Vec<Evidence>), ErrorObject>>,
        /// The revision of the workspace now.
        revision_after: Option<RevisionId>,
        /// For a reconciliation during the call: the error the call failed with. `not_applied`
        /// then ends the call with a retryable `tool_failed` instead of executing it again, and
        /// `unknown` reports it as `data.cause` of `unknown_outcome`.
        cause: Option<ErrorObject>,
    },
}

/// What a transition produced.
#[derive(Clone, Debug, PartialEq)]
pub struct Reduced {
    /// The next record.
    pub record: RunRecord,
    /// Durable events, with `seq` and `ts`, as JSON.
    pub events: Vec<Value>,
    /// Effect records to write.
    pub effects: Vec<EffectRecord>,
    /// Artifacts to store.
    pub artifacts: Vec<ArtifactRecord>,
}

struct Tx {
    record: RunRecord,
    now_ms: u64,
    events: Vec<Value>,
    effects: Vec<EffectRecord>,
    artifacts: Vec<ArtifactRecord>,
}

fn invalid(message: &str) -> ErrorObject {
    errors::internal(format!("the reducer cannot apply this input: {message}"))
}

/// Apply one input. Fails (with `internal`) only when the input does not fit the record, which is
/// an engine error; the record is then unchanged.
pub fn reduce(record: &RunRecord, input: Input, now_ms: u64) -> Result<Reduced, ErrorObject> {
    let mut tx = Tx {
        record: record.clone(),
        now_ms,
        events: Vec::new(),
        effects: Vec::new(),
        artifacts: Vec::new(),
    };
    // Nothing follows the final event of a run (section 8.13), not even `run.resumed`.
    if tx.record.status.is_final() {
        return Err(invalid("the run has ended"));
    }
    match input {
        Input::Resumed => tx.resumed(),
        Input::Signal { input } => tx.signal(input),
        Input::Decided { decision, facts } => tx.decided(decision, facts)?,
        Input::DecideFailed { cause, facts } => {
            let error = ErrorObject::controller_failed(&cause);
            tx.fail(error, facts);
        }
        Input::BudgetExceeded {
            limit,
            max,
            used,
            facts,
        } => tx.budget_exceeded(limit, max, used, facts),
        Input::Failed { error, facts } => tx.fail(error, facts),
        Input::Cancel { reason, facts } => tx.cancel(reason, facts),
        Input::ModelStarted {
            provider,
            model,
            context,
        } => tx.model_started(provider, model, context)?,
        Input::ModelCompleted {
            value,
            usage,
            duration_ms,
            facts,
        } => tx.model_completed(value, usage, duration_ms, facts)?,
        Input::ModelFailed {
            error,
            provider,
            model,
        } => tx.model_failed(error, provider, model)?,
        Input::ToolRejected { error } => tx.tool_rejected(error)?,
        Input::PolicyDecided {
            decision,
            reason,
            rule,
            deadline_ms,
            args_hash,
            effects,
            binding,
        } => tx.policy_decided(
            decision,
            reason,
            rule,
            deadline_ms,
            args_hash,
            effects,
            binding,
        )?,
        Input::Resolved { request, response } => tx.resolved(&request, response)?,
        Input::Expired { request } => tx.expired(&request)?,
        Input::Invalidated {
            request,
            reason,
            workspace_revision,
        } => tx.invalidated(&request, reason, workspace_revision)?,
        Input::BindingBroken { request } => {
            let (effect, tool) = tx.tool_action()?;
            let error = ErrorObject::new(
                ErrorCode::RequestInvalidated,
                format!("what request {request} was bound to changed before the action could run"),
            )
            .with_data_object(json!({"request": request}));
            tx.tool_failed(&effect, &tool, None, error, None);
        }
        Input::ToolStarted {
            workspace,
            revision,
        } => tx.tool_started(workspace, revision)?,
        Input::ToolCompleted {
            value,
            evidence,
            revision_after,
            duration_ms,
            forked,
            discarded,
        } => {
            for workspace in forked {
                tx.record.counters.workspaces += 1;
                tx.record.workspaces.push(workspace);
            }
            for id in &discarded {
                if tx.record.workspace.as_ref() == Some(id) {
                    return Err(invalid("the default workspace cannot be discarded"));
                }
                let workspace = tx
                    .record
                    .workspaces
                    .iter_mut()
                    .find(|workspace| &workspace.id == id)
                    .ok_or_else(|| invalid(&format!("the run has no workspace {id}")))?;
                workspace.discarded = true;
            }
            tx.tool_completed(value, evidence, revision_after, duration_ms)?
        }
        Input::ToolFailed { error, duration_ms } => {
            let (effect, tool) = tx.tool_action()?;
            let call = tx.started()?.map(|started| started.call);
            tx.tool_failed(&effect, &tool, call, error, duration_ms);
        }
        Input::Reconciled {
            outcome,
            output,
            revision_after,
            cause,
        } => tx.reconciled(outcome, output, revision_after, cause)?,
    }
    Ok(Reduced {
        record: tx.record,
        events: tx.events,
        effects: tx.effects,
        artifacts: tx.artifacts,
    })
}

/// How a run begins: the record of a new run and its first event, `run.started` (`seq` 1).
pub struct NewRun {
    /// The run.
    pub run: reins_protocol::ident::RunId,
    /// The task.
    pub task: reins_protocol::host::Task,
    /// The configuration.
    pub config: reins_protocol::config::RunConfig,
    /// The effective controller name.
    pub controller: Name,
    /// The negotiated capabilities.
    pub capabilities: reins_protocol::capability::CapabilitySet,
    /// The default workspace, when the task has one, with its revision when opened.
    pub workspace: Option<crate::record::WorkspaceRecord>,
}

/// Create the record of a new run.
pub fn start(new: NewRun, now_ms: u64) -> Reduced {
    let record = RunRecord {
        run: new.run.clone(),
        task: new.task,
        config: new.config,
        controller: new.controller.clone(),
        capabilities: new.capabilities.to_names(),
        status: RunStatus::Running,
        revision: 0,
        state: Map::new(),
        phase: Phase::Decide {
            event: ControllerEvent::Start,
            since: 1,
        },
        seq: 0,
        usage: reins_protocol::common::Usage::default(),
        counters: crate::record::Counters::default(),
        workspace: new.workspace.as_ref().map(|workspace| workspace.id.clone()),
        workspaces: new.workspace.iter().cloned().collect(),
        denials: Vec::new(),
        ledger: Vec::new(),
        signals: Vec::new(),
        requests: Vec::new(),
        result: None,
        ended_ms: None,
    };
    let mut tx = Tx {
        record,
        now_ms,
        events: Vec::new(),
        effects: Vec::new(),
        artifacts: Vec::new(),
    };
    let mut event = reins_protocol::events::RunStarted::new(new.run, 0, new.controller);
    if let Some(workspace) = &new.workspace {
        event.workspace = Some(workspace.id.clone());
        event.workspace_revision = Some(workspace.base_revision.clone());
    }
    tx.emit(event);
    tx.record.counters.workspaces = u64::from(new.workspace.is_some());
    Reduced {
        record: tx.record,
        events: tx.events,
        effects: tx.effects,
        artifacts: tx.artifacts,
    }
}

/// What [`check_resolve`] found.
#[derive(Clone, Debug, PartialEq)]
pub enum ResolveCheck {
    /// The request is pending and the response has the right form: apply [`Input::Resolved`].
    Pending,
    /// The same response was recorded before: `already_resolved`.
    AlreadyResolved,
}

/// The outcomes of section 8.7, except binding verification (which needs the workspace).
pub fn check_resolve(
    record: &RunRecord,
    request: &str,
    response: &ResolveResponse,
) -> Result<ResolveCheck, ErrorObject> {
    let Some(found) = record.request(request) else {
        return Err(errors::not_found("request", "request", request));
    };
    match found.state {
        RequestState::Pending if record.status.is_final() => {
            Err(errors::request_not_pending(request, "invalidated"))
        }
        RequestState::Pending => {
            match (&found.view, response) {
                (PendingRequest::Approval(_), ResolveResponse::Approval(_)) => {}
                (PendingRequest::Input(input), ResolveResponse::Input(answer)) => {
                    if let Some(schema) = &input.schema {
                        let compiled =
                            CompiledSchema::compile(schema.as_value()).map_err(|reason| {
                                errors::internal(format!(
                                    "the schema of request {request} does not compile: {reason}"
                                ))
                            })?;
                        if let Err(issues) = compiled.validate(&answer.value) {
                            let first = &issues[0];
                            return Err(errors::validation_failed_at(
                                "response",
                                &format!("/value{}", first.path),
                                first.message.clone(),
                            ));
                        }
                    }
                }
                (PendingRequest::Approval(_), ResolveResponse::Input(_)) => {
                    return Err(errors::validation_failed_at("response", "", format!("request {request} is an approval request; the response needs a decision")));
                }
                (PendingRequest::Input(_), ResolveResponse::Approval(_)) => {
                    return Err(errors::validation_failed_at(
                        "response",
                        "",
                        format!(
                            "request {request} is an input request; the response needs a value"
                        ),
                    ));
                }
            }
            Ok(ResolveCheck::Pending)
        }
        RequestState::Resolved => {
            let equal = match (&found.response, response) {
                (Some(ResolveResponse::Approval(recorded)), ResolveResponse::Approval(given)) => {
                    recorded.decision == given.decision
                }
                (Some(ResolveResponse::Input(recorded)), ResolveResponse::Input(given)) => {
                    recorded.value == given.value
                }
                _ => false,
            };
            if equal {
                Ok(ResolveCheck::AlreadyResolved)
            } else {
                Err(errors::request_not_pending(request, "resolved"))
            }
        }
        state => Err(errors::request_not_pending(request, state.as_str())),
    }
}

/// The ledger items bound to `revision` (items without a revision when `revision` is `None`).
pub fn evidence_at(record: &RunRecord, revision: Option<&RevisionId>) -> Vec<BoundEvidence> {
    record
        .ledger
        .iter()
        .filter(|item| item.revision.as_ref() == revision)
        .cloned()
        .collect()
}

/// The required evidence names that do not hold at `revision` (section 10.9).
pub fn missing_evidence(record: &RunRecord, revision: Option<&RevisionId>) -> Vec<Name> {
    let required = record
        .config
        .verify
        .as_ref()
        .map(|verify| verify.require.clone())
        .unwrap_or_default();
    required
        .into_iter()
        .filter(|name| {
            let latest = record
                .ledger
                .iter()
                .rev()
                .find(|item| &item.name == name && item.revision.as_ref() == revision);
            !latest.is_some_and(|item| item.passed)
        })
        .collect()
}

fn status_name(status: RunStatus) -> Option<ActiveStatus> {
    match status {
        RunStatus::Running => Some(ActiveStatus::Running),
        RunStatus::AwaitingApproval => Some(ActiveStatus::AwaitingApproval),
        RunStatus::AwaitingInput => Some(ActiveStatus::AwaitingInput),
        _ => None,
    }
}

fn payload_size(value: &impl serde::Serialize) -> usize {
    serde_json::to_vec(value)
        .map(|bytes| bytes.len())
        .unwrap_or(usize::MAX)
}

impl Tx {
    fn emit(&mut self, event: impl Into<Event>) {
        let event: Event = event.into();
        let mut value = serde_json::to_value(&event).unwrap_or(Value::Null);
        self.record.seq += 1;
        if let Value::Object(members) = &mut value {
            members.insert("seq".into(), Value::from(self.record.seq));
            members.insert("ts".into(), Value::from(timestamp(self.now_ms).as_str()));
        }
        self.events.push(value);
    }

    fn run(&self) -> reins_protocol::ident::RunId {
        self.record.run.clone()
    }

    fn next_call(&mut self) -> CallId {
        self.record.counters.calls += 1;
        crate::ids::scoped(ScopedKind::Call, self.record.counters.calls)
    }

    fn next_request(&mut self) -> RequestId {
        self.record.counters.requests += 1;
        crate::ids::scoped(ScopedKind::Request, self.record.counters.requests)
    }

    /// Store `value` as an artifact when it is too large to travel inline. Returns the reference.
    fn offload(&mut self, value: &Value) -> Option<reins_protocol::ident::ArtifactId> {
        if payload_size(value) <= INLINE_LIMIT {
            return None;
        }
        let artifact = ArtifactRecord::json(value);
        let reference = artifact.descriptor.reference.clone();
        self.artifacts.push(artifact);
        Some(reference)
    }

    fn set_status(&mut self, status: RunStatus) {
        let previous = self.record.status;
        self.record.status = status;
        if let Some(active) = status_name(status) {
            let mut event = RunStatusChanged::new(self.run(), 0, active);
            event.previous = status_name(previous);
            self.emit(event);
        }
    }

    /// Enter the decide phase with the event for the next request.
    fn decide_next(&mut self, event: ControllerEvent) {
        self.record.phase = Phase::Decide {
            event,
            since: self.record.seq,
        };
    }

    fn act(&self) -> Result<(&EffectId, &Action, &Progress), ErrorObject> {
        match &self.record.phase {
            Phase::Act {
                effect,
                action,
                progress,
            } => Ok((effect, action, progress)),
            _ => Err(invalid("no action is being executed")),
        }
    }

    fn progress_mut(&mut self) -> Result<&mut Progress, ErrorObject> {
        match &mut self.record.phase {
            Phase::Act { progress, .. } => Ok(progress),
            _ => Err(invalid("no action is being executed")),
        }
    }

    fn tool_action(&self) -> Result<(EffectId, Name), ErrorObject> {
        match self.act()? {
            (effect, Action::Tool { name, .. }, _) => Ok((effect.clone(), name.clone())),
            _ => Err(invalid("the current action is not a tool action")),
        }
    }

    fn model_action(&self) -> Result<(EffectId, Name), ErrorObject> {
        match self.act()? {
            (effect, Action::Model { name, .. }, _) => Ok((effect.clone(), name.clone())),
            _ => Err(invalid("the current action is not a model action")),
        }
    }

    fn started(&self) -> Result<Option<Started>, ErrorObject> {
        Ok(self.act()?.2.started.clone())
    }

    fn effect_record(&mut self, effect: &EffectId, started: Option<CallId>, result: Option<Value>) {
        let revision = effect
            .as_str()
            .rsplit('/')
            .next()
            .and_then(|r| r.parse().ok())
            .unwrap_or(0);
        let (action, name) = match &self.record.phase {
            Phase::Act { action, .. } => (
                action.action_type().as_str().to_owned(),
                action.name().map(|name| name.as_str().to_owned()),
            ),
            _ => (String::new(), None),
        };
        self.effects.push(EffectRecord {
            effect: effect.clone(),
            revision,
            action,
            name,
            started,
            result,
        });
    }

    fn result_of(&mut self, outcome: Result<&Value, &ErrorObject>) -> Value {
        match outcome {
            Ok(value) => match self.offload(value) {
                Some(reference) => json!({"value_ref": reference}),
                None => json!({"value": value}),
            },
            Err(error) => json!({"error": error}),
        }
    }

    // ----------------------------------------------------------------- lifecycle

    fn resumed(&mut self) {
        let pending = self
            .record
            .pending()
            .iter()
            .map(|request| request.id().clone())
            .collect();
        let event = RunResumed::new(
            self.run(),
            0,
            self.record.revision,
            self.record.status,
            pending,
        );
        self.emit(event);
    }

    fn signal(&mut self, input: Value) {
        self.record.counters.signals += 1;
        let id = crate::ids::scoped(ScopedKind::Signal, self.record.counters.signals);
        self.emit(SignalAccepted::new(self.run(), 0, id.clone()));
        let seq = self.record.seq;
        self.record.signals.push(QueuedSignal { id, input, seq });
    }

    fn end(
        &mut self,
        status: RunStatus,
        output: Option<Value>,
        error: Option<ErrorObject>,
        facts: &Facts,
        evidence: Vec<BoundEvidence>,
    ) {
        // A pending request of the run becomes invalidated when the run ends.
        let pending: Vec<usize> = (0..self.record.requests.len())
            .filter(|index| self.record.requests[*index].state == RequestState::Pending)
            .collect();
        for index in pending {
            self.record.requests[index].state = RequestState::Invalidated;
            if let PendingRequest::Approval(view) = self.record.requests[index].view.clone() {
                let mut event = ApprovalInvalidated::new(self.run(), 0, view.id.clone());
                event.tool = Some(view.tool.clone());
                event.effect = view.effect.clone();
                event.reason = Some(match status {
                    RunStatus::Cancelled => "the run was cancelled".to_owned(),
                    _ => "the run ended".to_owned(),
                });
                self.emit(event);
            }
        }
        self.artifacts.extend(facts.artifacts.iter().cloned());
        self.record.status = status;
        self.record.phase = Phase::Ended;
        // Once: a final run never ends again (every input to it is refused).
        self.record.ended_ms.get_or_insert(self.now_ms);
        self.record.result = Some(FinalResult {
            output,
            diffs: facts.diffs.clone(),
            evidence,
            error,
        });
    }

    fn fail(&mut self, error: ErrorObject, facts: Facts) {
        let evidence = evidence_at(&self.record, facts.revision.as_ref());
        self.end(
            RunStatus::Failed,
            None,
            Some(error.clone()),
            &facts,
            evidence,
        );
        let usage = self.record.usage;
        self.emit(RunFailed::new(self.run(), 0, error, usage));
    }

    fn budget_exceeded(&mut self, limit: BudgetLimit, max: f64, used: f64, facts: Facts) {
        let event = BudgetExceeded::new(self.run(), 0, limit, max, used);
        // The partial result is decided before the events, but budget.exceeded must directly
        // precede run.failed: pending requests are invalidated first.
        let evidence = evidence_at(&self.record, facts.revision.as_ref());
        let error = errors::budget_exceeded(limit.as_str(), max, used);
        self.end(
            RunStatus::Failed,
            None,
            Some(error.clone()),
            &facts,
            evidence,
        );
        self.emit(event);
        let usage = self.record.usage;
        self.emit(RunFailed::new(self.run(), 0, error, usage));
    }

    fn cancel(&mut self, reason: Option<String>, facts: Facts) {
        let evidence = evidence_at(&self.record, facts.revision.as_ref());
        self.end(RunStatus::Cancelled, None, None, &facts, evidence);
        let mut event = RunCancelled::new(self.run(), 0, self.record.usage);
        event.reason = reason;
        self.emit(event);
    }

    // ----------------------------------------------------------------- decisions

    fn decided(&mut self, decision: Decision, facts: Option<Facts>) -> Result<(), ErrorObject> {
        if !matches!(self.record.phase, Phase::Decide { .. })
            || self.record.status != RunStatus::Running
        {
            return Err(invalid("the run is not waiting for a decision"));
        }
        let revision = self.record.revision;
        let effect = self.record.effect_id(revision);
        let delivered: Vec<SignalId> = self
            .record
            .signals_due()
            .into_iter()
            .map(|signal| signal.id.clone())
            .collect();
        let capabilities = self.record.capability_set();
        let delivered = if capabilities.contains(Capability::Signal) {
            delivered
        } else {
            Vec::new()
        };

        // Accepting is a compare-and-swap on the revision: r becomes r + 1.
        self.record.revision = revision + 1;
        self.record.usage.steps += 1;
        self.record.state = decision.state.clone();
        let summary = ActionSummary {
            action_type: decision.action.action_type(),
            name: decision.action.name().cloned(),
        };
        self.emit(StepDecided::new(
            self.run(),
            0,
            revision,
            effect.clone(),
            summary,
        ));
        for item in decision.emit.iter().flatten() {
            let mut event = Custom::new(self.run(), 0, item.name.clone());
            event.data = item.data.clone();
            event.revision = Some(revision);
            self.emit(event);
        }
        self.record
            .signals
            .retain(|signal| !delivered.contains(&signal.id));
        for signal in delivered {
            self.emit(SignalDelivered::new(self.run(), 0, signal, revision));
        }

        match decision.action {
            action @ (Action::Model { .. } | Action::Tool { .. }) => {
                self.record.phase = Phase::Act {
                    effect: effect.clone(),
                    action,
                    progress: Progress::default(),
                };
                self.effect_record(&effect, None, None);
            }
            Action::Finish {
                output,
                workspace: _,
            } => {
                let facts =
                    facts.ok_or_else(|| invalid("a finish needs the facts of its candidate"))?;
                let missing = if facts.unknown_workspace {
                    self.record
                        .config
                        .verify
                        .as_ref()
                        .map(|verify| verify.require.clone())
                        .unwrap_or_default()
                } else {
                    missing_evidence(&self.record, facts.revision.as_ref())
                };
                if missing.is_empty() && !facts.unknown_workspace {
                    let evidence = evidence_at(&self.record, facts.revision.as_ref());
                    self.end(
                        RunStatus::Completed,
                        output.clone(),
                        None,
                        &facts,
                        evidence.clone(),
                    );
                    let mut event = RunCompleted::new(
                        self.run(),
                        0,
                        facts.diffs.clone(),
                        evidence,
                        self.record.usage,
                    );
                    event.output = output;
                    self.emit(event);
                } else {
                    let mut data = json!({"missing": missing});
                    if let Some(revision) = &facts.revision {
                        data["revision"] = json!(revision);
                    }
                    if facts.unknown_workspace {
                        data["reason"] = json!("the candidate workspace does not exist");
                    }
                    let error = ErrorObject::new(
                        ErrorCode::VerificationFailed,
                        "finish was rejected: required evidence is missing for the candidate revision",
                    )
                    .with_data_object(data);
                    if capabilities.contains(Capability::Verify) {
                        self.decide_next(ControllerEvent::Finish { error });
                    } else {
                        self.fail(error, facts);
                    }
                }
            }
            Action::Fail { error } => {
                let facts =
                    facts.ok_or_else(|| invalid("a fail needs the facts of the partial result"))?;
                self.fail(error, facts);
            }
            Action::Input {
                prompt,
                schema,
                deadline_ms,
            } => {
                let action = Action::Input {
                    prompt: prompt.clone(),
                    schema: schema.clone(),
                    deadline_ms,
                };
                let id = self.next_request();
                let expires_at_ms = deadline_ms.map(|deadline| self.now_ms + deadline);
                let mut event = InputRequested::new(self.run(), 0, id.clone(), prompt.clone());
                event.schema = schema.clone();
                event.expires_at = expires_at_ms.map(timestamp);
                event.effect = Some(effect.clone());
                self.emit(event.clone());
                let view = PendingInput {
                    id,
                    seq: self.record.seq,
                    prompt,
                    schema,
                    expires_at: event.expires_at,
                    effect: Some(effect.clone()),
                };
                self.record.requests.push(RequestRecord {
                    view: PendingRequest::Input(view),
                    state: RequestState::Pending,
                    expires_at_ms,
                    response: None,
                });
                self.record.phase = Phase::Act {
                    effect,
                    action,
                    progress: Progress::default(),
                };
                self.set_status(RunStatus::AwaitingInput);
            }
            Action::Checkpoint { label } => {
                let mut event = CheckpointSaved::new(self.run(), 0, revision);
                event.label = label;
                event.effect = Some(effect);
                self.emit(event);
                self.decide_next(ControllerEvent::Checkpoint {
                    result: Ok(Default::default()),
                });
            }
            Action::Spawn { .. } | Action::Join { .. } => {
                return Err(invalid("child runs are not negotiated by this engine"));
            }
        }
        Ok(())
    }

    // ----------------------------------------------------------------- model actions

    fn model_started(
        &mut self,
        provider: Name,
        model: Option<String>,
        context: Option<Assembled>,
    ) -> Result<(), ErrorObject> {
        let (effect, role) = self.model_action()?;
        let attempt = self.act()?.2.attempt;
        if let Some(assembled) = context {
            let mut event = ContextAssembled::new(
                self.run(),
                0,
                effect.clone(),
                role.clone(),
                assembled.items,
                assembled.bytes,
            );
            event.builder = Some(assembled.builder);
            event.tokens = assembled.tokens;
            self.emit(event);
        }
        let call = self.next_call();
        let mut event =
            ModelStarted::new(self.run(), 0, call.clone(), effect.clone(), role, provider);
        event.model = model;
        event.attempt = Some(u64::from(attempt) + 1);
        self.emit(event);
        let now = self.now_ms;
        self.progress_mut()?.started = Some(Started {
            call: call.clone(),
            workspace: None,
            revision: None,
            at_ms: now,
        });
        self.effect_record(&effect, Some(call), None);
        Ok(())
    }

    fn model_completed(
        &mut self,
        value: Value,
        usage: Option<reins_protocol::common::ModelUsage>,
        duration_ms: Option<u64>,
        facts: Facts,
    ) -> Result<(), ErrorObject> {
        let (effect, role) = self.model_action()?;
        let started = self
            .started()?
            .ok_or_else(|| invalid("the model call has no started mark"))?;
        let binding = self
            .record
            .config
            .models
            .as_ref()
            .and_then(|models| models.get(&role))
            .cloned();
        let attempt = self.act()?.2.attempt as usize;
        let target = binding
            .as_ref()
            .and_then(|binding| model_targets(binding).get(attempt).cloned());
        let mut event = ModelCompleted::new(
            self.run(),
            0,
            started.call.clone(),
            effect.clone(),
            role.clone(),
        );
        if let Some((provider, model)) = target {
            event.provider = Some(provider);
            event.model = model;
        }
        if let Some(usage) = &usage {
            self.record.usage.input_tokens += usage.input_tokens;
            self.record.usage.output_tokens += usage.output_tokens;
            self.record.usage.cost_usd += usage.cost_usd.unwrap_or(0.0);
            event.usage = Some(*usage);
        }
        event.duration_ms = duration_ms;
        match self.offload(&value) {
            Some(reference) => event.value_ref = Some(reference),
            None => event.value = Some(value.clone()),
        }
        self.emit(event);
        let result = self.result_of(Ok(&value));
        self.effect_record(&effect, Some(started.call), Some(result));

        // Tokens and cost are checked after each model call.
        if let Some(budget) = self.record.config.budget {
            let tokens = self.record.usage.input_tokens + self.record.usage.output_tokens;
            if let Some(max) = budget.max_tokens.filter(|max| tokens >= *max) {
                self.budget_exceeded(BudgetLimit::MaxTokens, max as f64, tokens as f64, facts);
                return Ok(());
            }
            let cost = self.record.usage.cost_usd;
            if let Some(max) = budget.max_cost_usd.filter(|max| cost >= *max) {
                self.budget_exceeded(BudgetLimit::MaxCostUsd, max, cost, facts);
                return Ok(());
            }
        }
        self.decide_next(ControllerEvent::Model {
            name: role,
            result: Ok(value),
        });
        Ok(())
    }

    fn model_failed(
        &mut self,
        error: ErrorObject,
        provider: Option<Name>,
        model: Option<String>,
    ) -> Result<(), ErrorObject> {
        let (effect, role) = self.model_action()?;
        let started = self.started()?;
        let call = match &started {
            Some(started) => started.call.clone(),
            None => self.next_call(),
        };
        let attempt = self.act()?.2.attempt as usize;
        let targets = self
            .record
            .config
            .models
            .as_ref()
            .and_then(|models| models.get(&role))
            .map(model_targets)
            .unwrap_or_default();
        let fallback = (started.is_some()
            && matches!(
                error.code,
                ErrorCode::ModelFailed | ErrorCode::DeadlineExceeded
            ))
        .then(|| targets.get(attempt + 1).cloned())
        .flatten();
        let mut event = ModelFailed::new(
            self.run(),
            0,
            call.clone(),
            effect.clone(),
            role.clone(),
            error.clone(),
        );
        event.provider = provider;
        event.model = model;
        event.fallback = fallback.as_ref().map(|(provider, _)| provider.clone());
        self.emit(event);
        if fallback.is_some() {
            let progress = self.progress_mut()?;
            progress.attempt += 1;
            progress.started = None;
            return Ok(());
        }
        self.effect_record(
            &effect,
            started.map(|started| started.call),
            Some(json!({"error": error})),
        );
        self.decide_next(ControllerEvent::Model {
            name: role,
            result: Err(error),
        });
        Ok(())
    }

    // ----------------------------------------------------------------- tool actions

    fn tool_failed(
        &mut self,
        effect: &EffectId,
        tool: &Name,
        call: Option<CallId>,
        error: ErrorObject,
        duration_ms: Option<u64>,
    ) {
        let mut event = ToolFailed::new(self.run(), 0, effect.clone(), tool.clone(), error.clone());
        event.call = call.clone();
        event.duration_ms = duration_ms;
        self.emit(event);
        self.effect_record(effect, call, Some(json!({"error": error})));
        self.decide_next(ControllerEvent::Tool {
            name: tool.clone(),
            result: Err(error),
        });
    }

    fn deny(&mut self, tool: &Name, args_hash: Digest) -> Result<(), ErrorObject> {
        let workspace = match self.act()?.1 {
            Action::Tool { workspace, .. } => {
                workspace.clone().or_else(|| self.record.workspace.clone())
            }
            _ => None,
        };
        let denial = Denial {
            tool: tool.clone(),
            args_hash,
            workspace,
        };
        if !self.record.denials.contains(&denial) {
            self.record.denials.push(denial);
        }
        Ok(())
    }

    fn tool_rejected(&mut self, error: ErrorObject) -> Result<(), ErrorObject> {
        let (effect, tool) = self.tool_action()?;
        self.tool_failed(&effect, &tool, None, error, None);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn policy_decided(
        &mut self,
        decision: PolicyDecisionKind,
        reason: Option<String>,
        rule: Option<u64>,
        deadline_ms: Option<u64>,
        args_hash: Digest,
        effects: Vec<EffectClass>,
        binding: Binding,
    ) -> Result<(), ErrorObject> {
        let (effect, tool) = self.tool_action()?;
        let mut event = PolicyDecided::new(self.run(), 0, effect.clone(), tool.clone(), decision);
        event.reason = reason.clone();
        event.rule = rule;
        // A patch is stored whatever the decision: a host policy may have been shown its ref.
        let patch_ref = binding
            .patch
            .as_ref()
            .map(|patch| patch.descriptor.reference.clone());
        if let Some(patch) = binding.patch.clone() {
            self.artifacts.push(patch);
        }
        if decision != PolicyDecisionKind::Deny {
            self.progress_mut()?.base_hashes = binding.base_hashes.clone();
        }
        match decision {
            PolicyDecisionKind::Allow => {
                self.emit(event);
                self.progress_mut()?.authorized = true;
            }
            PolicyDecisionKind::Deny => {
                self.emit(event);
                self.deny(&tool, args_hash)?;
                let mut data = json!({"source": "policy"});
                if let Some(rule) = rule {
                    data["rule"] = json!(rule);
                }
                if let Some(reason) = &reason {
                    data["reason"] = json!(reason);
                }
                let error = ErrorObject::new(ErrorCode::Denied, format!("policy denied {tool}"))
                    .with_data_object(data);
                self.tool_failed(&effect, &tool, None, error, None);
            }
            PolicyDecisionKind::Defer => {
                let id = self.next_request();
                event.request = Some(id.clone());
                self.emit(event);
                let args = match self.act()?.1 {
                    Action::Tool { args, .. } => args.clone(),
                    _ => Map::new(),
                };
                let args_ref = self.offload(&Value::Object(args.clone()));
                let expires_at_ms = deadline_ms.map(|deadline| self.now_ms + deadline);
                let mut requested = ApprovalRequested::new(self.run(), 0, id.clone(), tool.clone());
                requested.effect = Some(effect.clone());
                requested.workspace = binding.workspace;
                requested.workspace_revision = binding.workspace_revision;
                requested.patch_ref = patch_ref;
                if args_ref.is_some() {
                    requested.args_ref = args_ref;
                } else {
                    requested.args = Some(args);
                }
                requested.args_hash = Some(args_hash);
                requested.effects = Some(effects);
                requested.paths = binding.paths;
                requested.base_hashes = binding.base_hashes;
                requested.expires_at = expires_at_ms.map(timestamp);
                requested.reason = reason;
                self.emit(requested.clone());
                let view = PendingApproval {
                    id: id.clone(),
                    seq: self.record.seq,
                    tool: requested.tool,
                    effect: requested.effect,
                    workspace: requested.workspace,
                    workspace_revision: requested.workspace_revision,
                    patch_ref: requested.patch_ref,
                    args: requested.args,
                    args_ref: requested.args_ref,
                    args_hash: requested.args_hash,
                    effects: requested.effects,
                    paths: requested.paths,
                    base_hashes: requested.base_hashes,
                    expires_at: requested.expires_at,
                    reason: requested.reason,
                };
                self.record.requests.push(RequestRecord {
                    view: PendingRequest::Approval(view),
                    state: RequestState::Pending,
                    expires_at_ms,
                    response: None,
                });
                self.progress_mut()?.request = Some(id);
                self.set_status(RunStatus::AwaitingApproval);
            }
        }
        Ok(())
    }

    fn pending_index(&self, request: &RequestId) -> Result<usize, ErrorObject> {
        self.record
            .requests
            .iter()
            .position(|found| found.id() == request && found.state == RequestState::Pending)
            .ok_or_else(|| invalid("the request is not pending"))
    }

    fn resolved(
        &mut self,
        request: &RequestId,
        response: ResolveResponse,
    ) -> Result<(), ErrorObject> {
        let index = self.pending_index(request)?;
        self.record.requests[index].state = RequestState::Resolved;
        self.record.requests[index].response = Some(response.clone());
        match (self.record.requests[index].view.clone(), response) {
            (PendingRequest::Approval(view), ResolveResponse::Approval(answer)) => {
                let mut event =
                    ApprovalResolved::new(self.run(), 0, request.clone(), answer.decision);
                event.identity = answer.identity.clone();
                event.reason = answer.reason.clone();
                event.tool = Some(view.tool.clone());
                event.effect = view.effect.clone();
                self.emit(event);
                self.set_status(RunStatus::Running);
                let (effect, tool) = self.tool_action()?;
                if answer.decision == ApprovalDecision::Allow {
                    self.progress_mut()?.authorized = true;
                } else {
                    if let Some(args_hash) = view.args_hash.clone() {
                        self.deny(&tool, args_hash)?;
                    }
                    let mut data = json!({"source": "host", "request": request});
                    if let Some(reason) = &answer.reason {
                        data["reason"] = json!(reason);
                    }
                    let error = ErrorObject::new(
                        ErrorCode::Denied,
                        format!("the host denied request {request}"),
                    )
                    .with_data_object(data);
                    self.tool_failed(&effect, &tool, None, error, None);
                }
            }
            (PendingRequest::Input(_), ResolveResponse::Input(answer)) => {
                let mut event = InputResolved::new(self.run(), 0, request.clone());
                event.identity = answer.identity.clone();
                self.emit(event);
                self.set_status(RunStatus::Running);
                let effect = self.act()?.0.clone();
                self.effect_record_input(&effect, json!({"value": "[input]"}));
                self.decide_next(ControllerEvent::Input {
                    result: Ok(answer.value),
                });
            }
            _ => return Err(invalid("the response does not match the request")),
        }
        Ok(())
    }

    fn effect_record_input(&mut self, effect: &EffectId, result: Value) {
        // Input values are as trusted as the task input and are not echoed in events; the effect
        // record keeps only the fact that the request was answered.
        let revision = effect
            .as_str()
            .rsplit('/')
            .next()
            .and_then(|r| r.parse().ok())
            .unwrap_or(0);
        self.effects.push(EffectRecord {
            effect: effect.clone(),
            revision,
            action: "input".into(),
            name: None,
            started: None,
            result: Some(result),
        });
    }

    fn expired(&mut self, request: &RequestId) -> Result<(), ErrorObject> {
        let index = self.pending_index(request)?;
        self.record.requests[index].state = RequestState::Expired;
        let error = ErrorObject::new(
            ErrorCode::RequestExpired,
            format!("request {request} was not answered before its deadline"),
        )
        .with_data_object(json!({"request": request}));
        match self.record.requests[index].view.clone() {
            PendingRequest::Approval(view) => {
                let mut event = ApprovalExpired::new(self.run(), 0, request.clone());
                event.tool = Some(view.tool.clone());
                event.effect = view.effect.clone();
                self.emit(event);
                self.set_status(RunStatus::Running);
                let (effect, tool) = self.tool_action()?;
                self.tool_failed(&effect, &tool, None, error, None);
            }
            PendingRequest::Input(_) => {
                self.emit(InputExpired::new(self.run(), 0, request.clone()));
                self.set_status(RunStatus::Running);
                let effect = self.act()?.0.clone();
                self.effect_record_input(&effect, json!({"error": error}));
                self.decide_next(ControllerEvent::Input { result: Err(error) });
            }
        }
        Ok(())
    }

    fn invalidated(
        &mut self,
        request: &RequestId,
        reason: String,
        workspace_revision: Option<RevisionId>,
    ) -> Result<(), ErrorObject> {
        let index = self.pending_index(request)?;
        let PendingRequest::Approval(view) = self.record.requests[index].view.clone() else {
            return Err(invalid("only approval requests are bound"));
        };
        self.record.requests[index].state = RequestState::Invalidated;
        let mut event = ApprovalInvalidated::new(self.run(), 0, request.clone());
        event.tool = Some(view.tool.clone());
        event.effect = view.effect.clone();
        event.paths = view.paths.clone();
        event.workspace_revision = workspace_revision;
        event.reason = Some(reason);
        self.emit(event);
        self.set_status(RunStatus::Running);
        let (effect, tool) = self.tool_action()?;
        let error = ErrorObject::new(
            ErrorCode::RequestInvalidated,
            format!("what request {request} was bound to changed before it was resolved"),
        )
        .with_data_object(json!({"request": request}));
        self.tool_failed(&effect, &tool, None, error, None);
        Ok(())
    }

    fn tool_started(
        &mut self,
        workspace: Option<WorkspaceId>,
        revision: Option<RevisionId>,
    ) -> Result<(), ErrorObject> {
        let (effect, tool) = self.tool_action()?;
        let args = match self.act()?.1 {
            Action::Tool { args, .. } => args.clone(),
            _ => Map::new(),
        };
        let call = self.next_call();
        let mut event = ToolStarted::new(self.run(), 0, call.clone(), effect.clone(), tool);
        match self.offload(&Value::Object(args.clone())) {
            Some(reference) => event.args_ref = Some(reference),
            None => event.args = Some(args),
        }
        event.workspace = workspace.clone();
        event.workspace_revision = revision.clone();
        self.emit(event);
        let now = self.now_ms;
        self.progress_mut()?.started = Some(Started {
            call: call.clone(),
            workspace,
            revision,
            at_ms: now,
        });
        self.effect_record(&effect, Some(call), None);
        Ok(())
    }

    fn tool_completed(
        &mut self,
        value: Value,
        evidence: Vec<Evidence>,
        revision_after: Option<RevisionId>,
        duration_ms: Option<u64>,
    ) -> Result<(), ErrorObject> {
        let (effect, tool) = self.tool_action()?;
        let started = self
            .started()?
            .ok_or_else(|| invalid("the tool call has no started mark"))?;
        let mut event = ToolCompleted::new(
            self.run(),
            0,
            started.call.clone(),
            effect.clone(),
            tool.clone(),
        );
        match self.offload(&value) {
            Some(reference) => event.value_ref = Some(reference),
            None => event.value = Some(value.clone()),
        }
        event.workspace_revision = revision_after;
        event.duration_ms = duration_ms;
        self.emit(event);
        // The engine, never the tool, binds evidence: to the call, the effect, the tool, the
        // workspace and the revision the call's handle carried.
        let mut bound = Vec::new();
        for item in evidence {
            let entry = BoundEvidence {
                name: item.name,
                passed: item.passed,
                summary: item.summary,
                data: item.data,
                call: started.call.clone(),
                effect: effect.clone(),
                tool: tool.clone(),
                workspace: started.workspace.clone(),
                revision: started.revision.clone(),
            };
            self.record.ledger.push(entry.clone());
            self.emit(EvidenceRecorded::new(self.run(), 0, entry.clone()));
            bound.push(entry);
        }
        let result = self.result_of(Ok(&value));
        self.effect_record(&effect, Some(started.call), Some(result));
        let output = WireToolOutput {
            value,
            evidence: (!bound.is_empty()).then_some(bound),
        };
        self.decide_next(ControllerEvent::Tool {
            name: tool,
            result: Ok(output),
        });
        Ok(())
    }

    fn reconciled(
        &mut self,
        outcome: ReconcileOutcome,
        output: Option<Result<(Value, Vec<Evidence>), ErrorObject>>,
        revision_after: Option<RevisionId>,
        cause: Option<ErrorObject>,
    ) -> Result<(), ErrorObject> {
        let (effect, tool) = self.tool_action()?;
        let started = self
            .started()?
            .ok_or_else(|| invalid("only a started call can be reconciled"))?;
        self.emit(EffectReconciled::new(
            self.run(),
            0,
            effect.clone(),
            tool.clone(),
            outcome,
        ));
        match outcome {
            ReconcileOutcome::Applied => {
                match output.ok_or_else(|| invalid("an applied effect needs its result"))? {
                    Ok((value, evidence)) => {
                        self.tool_completed(value, evidence, revision_after, None)?
                    }
                    Err(error) => self.tool_failed(&effect, &tool, Some(started.call), error, None),
                }
            }
            // After a restart the call is executed again; during the call it ends retryably and
            // the controller decides, which also rules out a loop of executions (revision 1.4).
            ReconcileOutcome::NotApplied => match cause {
                None => self.progress_mut()?.started = None,
                Some(cause) => {
                    let mut error = ErrorObject::new(
                        ErrorCode::ToolFailed,
                        format!(
                            "{tool} did not take effect before the call was interrupted: {}",
                            cause.message
                        ),
                    )
                    .with_cause(&cause);
                    error.retryable = Some(true);
                    self.tool_failed(&effect, &tool, Some(started.call), error, None);
                }
            },
            ReconcileOutcome::Unknown => {
                let error = match cause {
                    None => ErrorObject::new(
                        ErrorCode::UnknownOutcome,
                        format!("{tool} may or may not have taken effect before the interruption; inspect the workspace"),
                    )
                    .with_data_object(json!({"effect": effect})),
                    // The tool's own message, and its error as the cause.
                    Some(cause) => ErrorObject::new(ErrorCode::UnknownOutcome, cause.message.clone())
                        .with_data_object(json!({"effect": effect, "cause": cause.to_value()})),
                };
                self.tool_failed(&effect, &tool, Some(started.call), error, None);
            }
        }
        Ok(())
    }
}

/// The bindings of a model role, in the order they are tried: the primary binding, then each
/// fallback. Each is `(provider, model)`.
pub fn model_targets(
    binding: &reins_protocol::config::ModelBinding,
) -> Vec<(Name, Option<String>)> {
    let mut targets = vec![(binding.provider.clone(), binding.model.clone())];
    for fallback in binding.fallback.iter().flatten() {
        targets.push((fallback.provider.clone(), fallback.model.clone()));
    }
    targets
}

#[cfg(test)]
mod tests {
    use reins_protocol::capability::CapabilitySet;
    use reins_protocol::common::ModelUsage;
    use reins_protocol::host::{ApprovalResponse, InputResponse, Task};
    use reins_protocol::ident::RunId;
    use reins_protocol::schema::Definition;

    use super::*;
    use crate::record::WorkspaceRecord;

    const NOW: u64 = 1_797_240_600_000;

    fn new_run(config: Value, capabilities: CapabilitySet, workspace: bool) -> RunRecord {
        let reduced = start(
            NewRun {
                run: RunId::new("r").unwrap(),
                task: Task::new(json!({"task": "t"})),
                config: serde_json::from_value(config).unwrap(),
                controller: Name::new("c").unwrap(),
                capabilities,
                workspace: workspace.then(|| {
                    WorkspaceRecord::new(
                        WorkspaceId::new("ws_1").unwrap(),
                        RevisionId::new("rev_1").unwrap(),
                    )
                }),
            },
            NOW,
        );
        assert_eq!(reduced.events.len(), 1);
        reduced.record
    }

    fn config() -> Value {
        json!({"version": 1, "controller": {"kind": "builtin", "name": "c"},
            "models": {"coder": {"provider": "p", "fallback": [{"provider": "q", "model": "m2"}]}},
            "tools": ["t"], "grants": ["fs.read"], "verify": {"require": ["tests"]}, "budget": {"max_tokens": 100}})
    }

    fn apply(record: &mut RunRecord, input: Input, log: &mut Vec<Value>) -> Reduced {
        let reduced = reduce(record, input, NOW).unwrap();
        for event in &reduced.events {
            Definition::EVENT
                .validate(event)
                .unwrap_or_else(|issues| panic!("{event}: {issues:?}"));
        }
        log.extend(reduced.events.iter().cloned());
        *record = reduced.record.clone();
        reduced
    }

    fn decision(action: Value) -> Decision {
        Decision::new(Map::new(), serde_json::from_value(action).unwrap())
    }

    fn types(log: &[Value]) -> Vec<&str> {
        log.iter()
            .map(|event| event["type"].as_str().unwrap())
            .collect()
    }

    fn facts(revision: &str) -> Facts {
        Facts {
            workspace: Some(WorkspaceId::new("ws_1").unwrap()),
            revision: Some(RevisionId::new(revision).unwrap()),
            ..Facts::default()
        }
    }

    #[test]
    fn a_model_step_then_a_verified_finish() {
        let mut record = new_run(config(), CapabilitySet::base(), true);
        let mut log = Vec::new();
        let call = record.decide_call(0).unwrap();
        assert_eq!(
            (
                call.id.as_str(),
                call.signals.is_none(),
                call.budget.is_none()
            ),
            ("r/0", true, true)
        );
        apply(
            &mut record,
            Input::Decided {
                decision: decision(json!({"type": "model", "name": "coder", "args": {}})),
                facts: None,
            },
            &mut log,
        );
        assert_eq!(record.revision, 1);
        apply(
            &mut record,
            Input::ModelStarted {
                provider: Name::new("p").unwrap(),
                model: None,
                context: None,
            },
            &mut log,
        );
        apply(
            &mut record,
            Input::ModelFailed {
                error: ErrorObject::new(ErrorCode::ModelFailed, "down"),
                provider: None,
                model: None,
            },
            &mut log,
        );
        assert_eq!(log.last().unwrap()["fallback"], "q");
        apply(
            &mut record,
            Input::ModelStarted {
                provider: Name::new("q").unwrap(),
                model: Some("m2".into()),
                context: None,
            },
            &mut log,
        );
        let usage = ModelUsage {
            input_tokens: 10,
            output_tokens: 5,
            ..ModelUsage::default()
        };
        apply(
            &mut record,
            Input::ModelCompleted {
                value: json!({"text": "x"}),
                usage: Some(usage),
                duration_ms: Some(3),
                facts: facts("rev_1"),
            },
            &mut log,
        );
        let completed = log.last().unwrap();
        assert_eq!(
            (
                completed["call"].as_str(),
                completed["provider"].as_str(),
                completed["model"].as_str()
            ),
            (Some("call_2"), Some("q"), Some("m2"))
        );
        assert_eq!(record.decide_call(0).unwrap().id.as_str(), "r/1");

        // No evidence at the candidate revision: without `verify` the run fails.
        let mut failing = record.clone();
        let reduced = reduce(
            &failing,
            Input::Decided {
                decision: decision(json!({"type": "finish"})),
                facts: Some(facts("rev_1")),
            },
            NOW,
        )
        .unwrap();
        failing = reduced.record;
        assert_eq!(failing.status, RunStatus::Failed);
        assert_eq!(
            failing.result.unwrap().error.unwrap().code,
            ErrorCode::VerificationFailed
        );

        // With passing evidence bound to exactly the candidate revision it completes.
        record.ledger.push(BoundEvidence {
            name: Name::new("tests").unwrap(),
            passed: true,
            summary: None,
            data: None,
            call: CallId::new("call_9").unwrap(),
            effect: EffectId::new("r/9").unwrap(),
            tool: Name::new("t").unwrap(),
            workspace: Some(WorkspaceId::new("ws_1").unwrap()),
            revision: Some(RevisionId::new("rev_1").unwrap()),
        });
        let mut other = record.clone();
        apply(
            &mut other,
            Input::Decided {
                decision: decision(json!({"type": "finish"})),
                facts: Some(facts("rev_2")),
            },
            &mut Vec::new(),
        );
        assert_eq!(
            other.status,
            RunStatus::Failed,
            "evidence for another revision does not count"
        );
        apply(
            &mut record,
            Input::Decided {
                decision: decision(json!({"type": "finish", "output": 7})),
                facts: Some(facts("rev_1")),
            },
            &mut log,
        );
        assert_eq!(record.status, RunStatus::Completed);
        assert_eq!(
            types(&log),
            [
                "step.decided",
                "model.started",
                "model.failed",
                "model.started",
                "model.completed",
                "step.decided",
                "run.completed"
            ]
        );
        let seqs: Vec<u64> = log
            .iter()
            .map(|event| event["seq"].as_u64().unwrap())
            .collect();
        assert_eq!(
            seqs,
            (2..=8).collect::<Vec<u64>>(),
            "seq continues after run.started without gaps"
        );
        assert_eq!(log.last().unwrap()["output"], 7);
        assert_eq!(log.last().unwrap()["usage"]["steps"], 2);
    }

    #[test]
    fn the_token_budget_is_checked_after_each_model_call() {
        let mut record = new_run(config(), CapabilitySet::base(), false);
        let mut log = Vec::new();
        apply(
            &mut record,
            Input::Decided {
                decision: decision(json!({"type": "model", "name": "coder", "args": {}})),
                facts: None,
            },
            &mut log,
        );
        apply(
            &mut record,
            Input::ModelStarted {
                provider: Name::new("p").unwrap(),
                model: None,
                context: None,
            },
            &mut log,
        );
        let usage = ModelUsage {
            input_tokens: 90,
            output_tokens: 10,
            ..ModelUsage::default()
        };
        apply(
            &mut record,
            Input::ModelCompleted {
                value: json!({}),
                usage: Some(usage),
                duration_ms: None,
                facts: Facts::default(),
            },
            &mut log,
        );
        assert_eq!(types(&log)[3..], ["budget.exceeded", "run.failed"]);
        assert_eq!(
            record.result.unwrap().error.unwrap().data_member("limit"),
            Some(&json!("max_tokens"))
        );
    }

    #[test]
    fn a_deferred_tool_action_waits_and_binds_evidence() {
        let mut record = new_run(config(), CapabilitySet::base(), true);
        let mut log = Vec::new();
        apply(
            &mut record,
            Input::Decided {
                decision: decision(json!({"type": "tool", "name": "t", "args": {"a": 1}})),
                facts: None,
            },
            &mut log,
        );
        let args_hash = crate::hash::args_hash(json!({"a": 1}).as_object().unwrap());
        let binding = Binding {
            workspace: Some(WorkspaceId::new("ws_1").unwrap()),
            workspace_revision: Some(RevisionId::new("rev_1").unwrap()),
            paths: Some(vec!["a.py".into()]),
            ..Binding::default()
        };
        apply(
            &mut record,
            Input::PolicyDecided {
                decision: PolicyDecisionKind::Defer,
                reason: Some("rule 0".into()),
                rule: Some(0),
                deadline_ms: Some(1000),
                args_hash: args_hash.clone(),
                effects: vec![EffectClass::FsRead],
                binding,
            },
            &mut log,
        );
        assert_eq!(record.status, RunStatus::AwaitingApproval);
        let pending = record.pending();
        assert_eq!(pending[0].id().as_str(), "req_1");
        let view = serde_json::to_value(&pending[0]).unwrap();
        assert_eq!(
            (
                view["kind"].as_str(),
                view["seq"].as_u64(),
                view["expires_at"].as_str()
            ),
            (Some("approval"), Some(4), Some("2026-12-14T09:30:01.000Z"))
        );

        let allow = ResolveResponse::Approval(ApprovalResponse::allow());
        assert_eq!(
            check_resolve(&record, "req_1", &allow),
            Ok(ResolveCheck::Pending)
        );
        assert_eq!(
            check_resolve(&record, "req_9", &allow).unwrap_err().code,
            ErrorCode::NotFound
        );
        let wrong = ResolveResponse::Input(InputResponse {
            value: json!(1),
            identity: None,
        });
        assert_eq!(
            check_resolve(&record, "req_1", &wrong)
                .unwrap_err()
                .data_member("stage"),
            Some(&json!("response"))
        );
        apply(
            &mut record,
            Input::Resolved {
                request: RequestId::new("req_1").unwrap(),
                response: allow.clone(),
            },
            &mut log,
        );
        assert_eq!(
            check_resolve(&record, "req_1", &allow),
            Ok(ResolveCheck::AlreadyResolved)
        );
        let deny = ResolveResponse::Approval(ApprovalResponse::deny());
        assert_eq!(
            check_resolve(&record, "req_1", &deny)
                .unwrap_err()
                .data_member("state"),
            Some(&json!("resolved"))
        );

        apply(
            &mut record,
            Input::ToolStarted {
                workspace: Some(WorkspaceId::new("ws_1").unwrap()),
                revision: Some(RevisionId::new("rev_1").unwrap()),
            },
            &mut log,
        );
        let evidence = vec![Evidence::new(Name::new("tests").unwrap(), true)];
        apply(
            &mut record,
            Input::ToolCompleted {
                value: json!({"ok": true}),
                evidence,
                revision_after: Some(RevisionId::new("rev_2").unwrap()),
                duration_ms: None,
                forked: Vec::new(),
                discarded: Vec::new(),
            },
            &mut log,
        );
        assert_eq!(
            types(&log),
            [
                "step.decided",
                "policy.decided",
                "approval.requested",
                "run.status",
                "approval.resolved",
                "run.status",
                "tool.started",
                "tool.completed",
                "evidence.recorded"
            ]
        );
        let bound = &record.ledger[0];
        assert_eq!(
            (
                bound.call.as_str(),
                bound.revision.as_ref().unwrap().as_str()
            ),
            ("call_1", "rev_1"),
            "bound to the revision the call was given"
        );
        let Phase::Decide {
            event: ControllerEvent::Tool {
                result: Ok(output), ..
            },
            ..
        } = &record.phase
        else {
            panic!("expected a tool event")
        };
        assert_eq!(output.evidence.as_ref().unwrap()[0].effect.as_str(), "r/0");
    }

    #[test]
    fn denials_expiry_and_cancellation() {
        let mut record = new_run(config(), CapabilitySet::base(), true);
        let mut log = Vec::new();
        let args = json!({"a": 1});
        let args_hash = crate::hash::args_hash(args.as_object().unwrap());
        apply(
            &mut record,
            Input::Decided {
                decision: decision(json!({"type": "tool", "name": "t", "args": args})),
                facts: None,
            },
            &mut log,
        );
        let policy = |decision| Input::PolicyDecided {
            decision,
            reason: None,
            rule: None,
            deadline_ms: None,
            args_hash: args_hash.clone(),
            effects: vec![],
            binding: Binding::default(),
        };
        apply(&mut record, policy(PolicyDecisionKind::Deny), &mut log);
        assert!(record.denied("t", &args_hash, Some(&WorkspaceId::new("ws_1").unwrap())));
        apply(
            &mut record,
            Input::Decided {
                decision: decision(json!({"type": "tool", "name": "t", "args": args})),
                facts: None,
            },
            &mut log,
        );
        apply(&mut record, policy(PolicyDecisionKind::Defer), &mut log);
        apply(
            &mut record,
            Input::Expired {
                request: RequestId::new("req_1").unwrap(),
            },
            &mut log,
        );
        assert_eq!(
            check_resolve(
                &record,
                "req_1",
                &ResolveResponse::Approval(ApprovalResponse::allow())
            )
            .unwrap_err()
            .data_member("state"),
            Some(&json!("expired"))
        );
        let Phase::Decide {
            event: ControllerEvent::Tool {
                result: Err(error), ..
            },
            ..
        } = &record.phase
        else {
            panic!()
        };
        assert_eq!(error.code, ErrorCode::RequestExpired);
        apply(
            &mut record,
            Input::Decided {
                decision: decision(json!({"type": "tool", "name": "t", "args": {"b": 2}})),
                facts: None,
            },
            &mut log,
        );
        apply(&mut record, policy(PolicyDecisionKind::Defer), &mut log);
        apply(
            &mut record,
            Input::Cancel {
                reason: Some("stop".into()),
                facts: facts("rev_1"),
            },
            &mut log,
        );
        assert_eq!(
            &types(&log)[log.len() - 2..],
            ["approval.invalidated", "run.cancelled"]
        );
        assert_eq!(
            record.request("req_2").unwrap().state,
            RequestState::Invalidated
        );
        assert!(
            reduce(&record, Input::Signal { input: json!(1) }, NOW).is_err(),
            "nothing changes an ended run"
        );
    }

    #[test]
    fn signals_travel_with_the_next_request_and_are_delivered_with_its_decision() {
        let capabilities = CapabilitySet::base()
            .with(Capability::Signal)
            .with(Capability::Budget);
        let mut record = new_run(config(), capabilities, false);
        let mut log = Vec::new();
        // Accepted after request 0 was sent (since = 1): it waits for request 1.
        apply(
            &mut record,
            Input::Signal {
                input: json!("first"),
            },
            &mut log,
        );
        let call = record.decide_call(5).unwrap();
        assert!(call.signals.is_none());
        assert_eq!(call.budget.unwrap().tokens, Some(100));
        apply(
            &mut record,
            Input::Decided {
                decision: decision(json!({"type": "model", "name": "coder", "args": {}})),
                facts: None,
            },
            &mut log,
        );
        apply(
            &mut record,
            Input::ModelStarted {
                provider: Name::new("p").unwrap(),
                model: None,
                context: None,
            },
            &mut log,
        );
        apply(
            &mut record,
            Input::ModelCompleted {
                value: json!({}),
                usage: None,
                duration_ms: None,
                facts: Facts::default(),
            },
            &mut log,
        );
        apply(
            &mut record,
            Input::Signal {
                input: json!("second"),
            },
            &mut log,
        );
        let call = record.decide_call(5).unwrap();
        let signals = call.signals.unwrap();
        assert_eq!(
            signals.len(),
            1,
            "the second signal came after the request was due"
        );
        assert_eq!(signals[0].input, json!("first"));
        apply(
            &mut record,
            Input::Decided {
                decision: decision(
                    json!({"type": "fail", "error": {"code": "blocked", "message": "x"}}),
                ),
                facts: Some(Facts::default()),
            },
            &mut log,
        );
        let delivered: Vec<&Value> = log
            .iter()
            .filter(|event| event["type"] == "signal.delivered")
            .collect();
        assert_eq!(
            (
                delivered.len(),
                delivered[0]["signal"].as_str(),
                delivered[0]["revision"].as_u64()
            ),
            (1, Some("sig_1"), Some(1))
        );
    }
}
