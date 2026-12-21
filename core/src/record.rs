//! The run record: everything the engine needs to continue a run, as one serialisable document.
//!
//! The record is what [`Store`](crate::store::Store) keeps per run and replaces atomically with
//! each commit. It holds the task and configuration as given to `start`, the negotiated
//! capabilities, the status, the controller state and revision, the current [`Phase`] (waiting
//! for a decision, executing an action, waiting in a `join`, or ended), usage, the counters that
//! number call, request and signal identifiers, the workspaces with their base revisions, the
//! earlier denials, the evidence ledger, queued signals, every approval and input request, and
//! the final result.
//!
//! Revision 1.4 adds child runs. A child's record names its parent ([`ParentLink`]: the parent
//! run, the key and effect of the `spawn`, the depth). A parent's record lists its children
//! ([`ChildRecord`], in creation order, each with its [`ChildPlan`] and [`ChildState`]:
//! planned, waiting, admitted, ended, joined) and what the ended ones used (`child_usage`, also
//! counted in `usage`). The limits of children that have not been observed to end are held in
//! reserve ([`Reservation`], [`RunRecord::reserved`]); [`RunRecord::budget_used`] is what
//! counts against the parent's own limits. A record without these members is a record of a run
//! without children.
//!
//! Nothing in it is a Rust closure or a handle: a record written by one process is read by
//! another, possibly a different implementation of the store.

use reins_protocol::capability::CapabilitySet;
use reins_protocol::common::{
    BaseHashes, BoundEvidence, Budget, BudgetRemaining, DiffRef, EffectClasses, RunStatus,
    TerminalStatus, Usage, WorkspaceSpec,
};
use reins_protocol::config::RunConfig;
use reins_protocol::controller::{Action, ControllerEvent, Signal};
use reins_protocol::host::{PendingRequest, ResolveResponse, Task};
use reins_protocol::ident::{
    CallId, CapabilityName, Digest, EffectId, Name, RequestId, RevisionId, RunId, SignalId,
    WorkspaceId,
};
use reins_protocol::ErrorObject;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::controller::DecideCall;
use crate::workspace::RevisionSource;

/// The default decide deadline (section 10.8).
pub const DEFAULT_DECIDE_MS: u64 = 30_000;
/// The default model call deadline.
pub const DEFAULT_MODEL_MS: u64 = 300_000;
/// The default tool call deadline.
pub const DEFAULT_TOOL_MS: u64 = 120_000;

/// The durable record of one run.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunRecord {
    /// The run.
    pub run: RunId,
    /// The task as given to `start`.
    pub task: Task,
    /// The configuration as given to `start`; never changed afterwards.
    pub config: RunConfig,
    /// The effective controller name (`task.controller` or `config.controller.name`).
    pub controller: Name,
    /// The capabilities negotiated for the run's controller.
    pub capabilities: Vec<CapabilityName>,
    /// The status.
    pub status: RunStatus,
    /// The number of accepted decisions.
    pub revision: u64,
    /// The controller state S(revision).
    pub state: Map<String, Value>,
    /// What the run is doing.
    pub phase: Phase,
    /// The `seq` of the last durable event.
    pub seq: u64,
    /// Resources consumed so far.
    pub usage: Usage,
    /// Counters for run-scoped identifiers.
    pub counters: Counters,
    /// The default workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<WorkspaceId>,
    /// Every workspace of the run.
    #[serde(default)]
    pub workspaces: Vec<WorkspaceRecord>,
    /// Tool actions that were denied, for rule 1 of section 10.4.
    #[serde(default)]
    pub denials: Vec<Denial>,
    /// The evidence ledger.
    #[serde(default)]
    pub ledger: Vec<BoundEvidence>,
    /// Signals accepted and not yet delivered, oldest first.
    #[serde(default)]
    pub signals: Vec<QueuedSignal>,
    /// Every approval and input request of the run.
    #[serde(default)]
    pub requests: Vec<RequestRecord>,
    /// The result, once the run has ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<FinalResult>,
    /// When the run reached its final status, in milliseconds since the Unix epoch, by the
    /// engine's clock. Retention counts from it (section 10.3, revision 1.4). Absent in records
    /// of runs that ended before revision 1.4.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_ms: Option<u64>,
    /// The parent, when the run is a child run (section 10.11, revision 1.4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<ParentLink>,
    /// The children the run planned or created, in the order of their `spawn` actions and,
    /// within one action, of its items (revision 1.4). The engine bounds their number
    /// (`ChildSettings::per_run`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<ChildRecord>,
    /// The steps, tokens and cost of the children that ended, as their final usage reported
    /// them (revision 1.4). [`usage`](Self::usage) includes them; elapsed time is each run's
    /// own and is not added.
    #[serde(default, skip_serializing_if = "usage_is_zero")]
    pub child_usage: Usage,
}

fn usage_is_zero(usage: &Usage) -> bool {
    *usage == Usage::default()
}

/// The link from a child run to its parent (revision 1.4): what `run.started.parent`
/// announces, and what proves that a run under a derived identifier is this parent's child.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParentLink {
    /// The parent run.
    pub run: RunId,
    /// The key of the child specification in the parent's `spawn` action.
    pub key: Name,
    /// The effect of that `spawn` action in the parent.
    pub effect: EffectId,
    /// How deep the child is: 1 for a child of a run without a parent.
    pub depth: u32,
}

impl ParentLink {
    /// The link of the child `key` of the `spawn` effect `effect` of `run`, at `depth`.
    pub fn new(run: RunId, key: Name, effect: EffectId, depth: u32) -> Self {
        Self {
            run,
            key,
            effect,
            depth,
        }
    }
}

/// Where a child run is in its parent's view (revision 1.4).
///
/// ```text
/// Planned --create, outcome--> Waiting --a slot frees--> Admitted --ends--> Ended --join--> Joined
///                    \--------------- a slot is free ------------/
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChildState {
    /// In the plan of the parent's current `spawn`; the run may or may not exist yet.
    Planned,
    /// Created and not admitted: no engine drives it.
    Waiting,
    /// Created and admitted: it holds one of the parent's slots.
    Admitted,
    /// The parent observed that it ended: its slot is free and its usage counted.
    Ended,
    /// A `join` returned it.
    Joined,
}

impl ChildState {
    /// Whether the child still holds a reservation of the parent's budget: it has not been
    /// observed to end.
    pub fn reserves(self) -> bool {
        matches!(
            self,
            ChildState::Planned | ChildState::Waiting | ChildState::Admitted
        )
    }
}

/// What the parent fixed for a child when it planned the `spawn` (revision 1.4). A recovery
/// creates the child from it, never from a new computation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChildPlan {
    /// The effective controller name: the specification's, else the parent's.
    pub controller: Name,
    /// The child's limits: the specification's capped by what the parent had left, or shares
    /// of it (section 10.8).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<Budget>,
    /// The child's grants: the specification's, else the parent's.
    #[serde(default)]
    pub grants: EffectClasses,
    /// The child's capabilities: the parent's, intersected with what its controller declares.
    #[serde(default)]
    pub capabilities: Vec<CapabilityName>,
    /// The revision of the parent's default workspace the child's workspace opens from;
    /// absent when the parent has no default workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<RevisionSource>,
}

/// A child run, as its parent records it (revision 1.4). It holds no input and no output:
/// those are in the child's own record.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChildRecord {
    /// The child's run ID, derived with [`child_run_id`](crate::ids::child_run_id).
    pub run: RunId,
    /// The key of its specification.
    pub key: Name,
    /// The `spawn` effect that created it.
    pub effect: EffectId,
    /// Where it is.
    pub state: ChildState,
    /// What the parent fixed for it.
    pub plan: ChildPlan,
    /// How it ended, once the parent observed its end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<TerminalStatus>,
    /// Its final usage, once the parent observed its end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    /// Why it failed when the parent could not create it, or found it missing: a join reports
    /// this error instead of reading the child's record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorObject>,
}

impl ChildRecord {
    /// A child of the `spawn` effect `effect` in state [`ChildState::Planned`].
    pub fn planned(run: RunId, key: Name, effect: EffectId, plan: ChildPlan) -> Self {
        Self {
            run,
            key,
            effect,
            state: ChildState::Planned,
            plan,
            status: None,
            usage: None,
            error: None,
        }
    }
}

/// The parts of the parent's limits that its children hold in reserve (section 10.8, revision
/// 1.4): the limits of the children that have not been observed to end.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Reservation {
    /// Steps.
    pub steps: u64,
    /// Tokens.
    pub tokens: u64,
    /// Cost in US dollars.
    pub cost_usd: f64,
}

/// What a run is doing at its current revision.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum Phase {
    /// Waiting for the decision of the current revision.
    Decide {
        /// The controller event E(revision).
        event: ControllerEvent,
        /// The `seq` of the last durable event when the phase began. The decide request carries
        /// the queued signals accepted up to it, so a request sent again after a recovery carries
        /// the same signals.
        since: u64,
    },
    /// Executing the action of the last accepted decision.
    Act {
        /// The effect ID, `<run>/<revision - 1>`.
        effect: EffectId,
        /// The action.
        action: Action,
        /// How far execution got.
        progress: Progress,
    },
    /// Waiting for children to end, for a `join` action (revision 1.4). The run is `running`;
    /// nothing executes for it until the named children have ended.
    Join {
        /// The effect ID of the `join` action.
        effect: EffectId,
        /// The children to wait for, in the order of the action's `runs`, else in spawn order.
        runs: Vec<RunId>,
        /// The `seq` of the last durable event when the phase began.
        since: u64,
    },
    /// The run has ended.
    Ended,
}

/// How far the execution of an action got. Every member is durable, so that a recovery
/// continues where the record ends (section 10.3).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Progress {
    /// For a model action: the index of the binding being tried (0 is the primary binding).
    #[serde(default)]
    pub attempt: u32,
    /// For a tool action: the permission check has passed (policy allowed, or the host allowed
    /// the approval request).
    #[serde(default)]
    pub authorized: bool,
    /// For a tool action: the approval request policy deferred to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<RequestId>,
    /// For a tool action that is a patch: the digest of every file it touches, taken when the
    /// permission check ran (`None`: the file must not exist). An approval is bound to them, and
    /// the tool receives them to apply the patch only on that content (section 10.10).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_hashes: Option<BaseHashes>,
    /// The durable started mark of the current attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started: Option<Started>,
}

/// The started mark of an attempt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Started {
    /// The call ID of the attempt.
    pub call: CallId,
    /// The workspace the call runs on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<WorkspaceId>,
    /// The revision its handle carried; evidence is bound to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<RevisionId>,
    /// When the attempt started.
    pub at_ms: u64,
}

/// Counters for run-scoped identifiers: `call_N`, `req_N`, `sig_N`, `ws_N`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Counters {
    /// Calls to adapters.
    pub calls: u64,
    /// Approval and input requests.
    pub requests: u64,
    /// Signals.
    pub signals: u64,
    /// Workspaces.
    pub workspaces: u64,
}

/// A workspace of the run.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceRecord {
    /// Its identifier.
    pub id: WorkspaceId,
    /// The specification it was opened from (the task's, for the default workspace).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec: Option<WorkspaceSpec>,
    /// The workspace it was forked from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<WorkspaceId>,
    /// The revision it started from. Diffs of a result lead from here.
    pub base_revision: RevisionId,
    /// The revision of another run it was opened from; it is opened from it again on recovery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<RevisionSource>,
    /// True once a tool discarded it (section 10.10, revision 1.4): recovery does not reopen
    /// it, and an action that names it fails with `not_found`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub discarded: bool,
}

impl WorkspaceRecord {
    /// The record of the workspace `id` that started from `base_revision`: no specification
    /// of its own, no parent, no source, not discarded.
    pub fn new(id: WorkspaceId, base_revision: RevisionId) -> Self {
        Self {
            id,
            spec: None,
            parent: None,
            base_revision,
            source: None,
            discarded: false,
        }
    }
}

/// A denied tool action (section 10.4, rule 1).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Denial {
    /// The tool.
    pub tool: Name,
    /// The digest of the arguments.
    pub args_hash: Digest,
    /// The workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<WorkspaceId>,
}

/// A signal accepted and not yet delivered.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QueuedSignal {
    /// Its identifier.
    pub id: SignalId,
    /// The content, verbatim.
    pub input: Value,
    /// The `seq` of its `signal.accepted` event.
    pub seq: u64,
}

/// The state of a request (section 10.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestState {
    /// The run waits for it.
    Pending,
    /// `resolve` recorded the one accepted response.
    Resolved,
    /// The deadline passed without a response.
    Expired,
    /// What it was bound to changed, or the run ended.
    Invalidated,
}

impl RequestState {
    /// The wire name, as in `data.state` of `request_not_pending`.
    pub fn as_str(self) -> &'static str {
        match self {
            RequestState::Pending => "pending",
            RequestState::Resolved => "resolved",
            RequestState::Expired => "expired",
            RequestState::Invalidated => "invalidated",
        }
    }
}

/// An approval or input request.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RequestRecord {
    /// What the host sees in `result.pending`: the members of the announcing event, its `kind`
    /// and `seq`.
    pub view: PendingRequest,
    /// The state.
    pub state: RequestState,
    /// When it expires, in milliseconds since the Unix epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<u64>,
    /// The accepted response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response: Option<ResolveResponse>,
}

impl RequestRecord {
    /// The request ID.
    pub fn id(&self) -> &RequestId {
        self.view.id()
    }
}

/// The result of a run that ended.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FinalResult {
    /// The output of the accepted `finish`, when it carried one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<Value>,
    /// Diffs of the candidate revision, or of the partial result.
    pub diffs: Vec<DiffRef>,
    /// Evidence bound to that revision.
    pub evidence: Vec<BoundEvidence>,
    /// The error of a failed run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorObject>,
}

impl RunRecord {
    /// The negotiated capabilities.
    pub fn capability_set(&self) -> CapabilitySet {
        CapabilitySet::from_names(self.capabilities.iter().map(CapabilityName::as_str))
    }

    /// The decide deadline of the configuration.
    pub fn decide_ms(&self) -> u64 {
        self.config
            .deadlines
            .as_ref()
            .and_then(|deadlines| deadlines.decide_ms)
            .unwrap_or(DEFAULT_DECIDE_MS)
    }

    /// The model call deadline of the configuration.
    pub fn model_ms(&self) -> u64 {
        self.config
            .deadlines
            .as_ref()
            .and_then(|deadlines| deadlines.model_ms)
            .unwrap_or(DEFAULT_MODEL_MS)
    }

    /// The tool call deadline of the configuration.
    pub fn tool_ms(&self) -> u64 {
        self.config
            .deadlines
            .as_ref()
            .and_then(|deadlines| deadlines.tool_ms)
            .unwrap_or(DEFAULT_TOOL_MS)
    }

    /// The effect ID of revision `revision`.
    pub fn effect_id(&self, revision: u64) -> EffectId {
        crate::ids::id(format!("{}/{revision}", self.run))
    }

    /// A request by ID.
    pub fn request(&self, id: &str) -> Option<&RequestRecord> {
        self.requests
            .iter()
            .find(|request| request.id().as_str() == id)
    }

    /// The pending requests, in the order they were created.
    pub fn pending(&self) -> Vec<PendingRequest> {
        self.requests
            .iter()
            .filter(|request| request.state == RequestState::Pending)
            .map(|request| request.view.clone())
            .collect()
    }

    /// The record of a workspace.
    pub fn workspace_record(&self, id: &WorkspaceId) -> Option<&WorkspaceRecord> {
        self.workspaces.iter().find(|workspace| &workspace.id == id)
    }

    /// Whether the workspace `id` was discarded.
    pub fn discarded(&self, id: &WorkspaceId) -> bool {
        self.workspace_record(id)
            .is_some_and(|workspace| workspace.discarded)
    }

    /// Whether the identical tool action was denied earlier.
    pub fn denied(&self, tool: &str, args_hash: &Digest, workspace: Option<&WorkspaceId>) -> bool {
        self.denials.iter().any(|denial| {
            denial.tool.as_str() == tool
                && &denial.args_hash == args_hash
                && denial.workspace.as_ref() == workspace
        })
    }

    /// What is left of the configured limits, `None` when no limit is configured. What the
    /// run's children hold in reserve counts as used (section 10.8, revision 1.4).
    pub fn remaining(&self, elapsed_ms: u64) -> Option<BudgetRemaining> {
        let budget = self.config.budget.as_ref()?;
        let used = self.budget_used();
        let remaining = BudgetRemaining {
            steps: budget.max_steps.map(|max| max.saturating_sub(used.steps)),
            tokens: budget.max_tokens.map(|max| max.saturating_sub(used.tokens)),
            elapsed_ms: budget
                .max_elapsed_ms
                .map(|max| max.saturating_sub(elapsed_ms)),
            cost_usd: budget
                .max_cost_usd
                .map(|max| (max - used.cost_usd).max(0.0)),
        };
        (!remaining.is_empty()).then_some(remaining)
    }

    /// What the run's children hold in reserve: the sum of the step, token and cost limits of
    /// the children that have not been observed to end (section 10.8, revision 1.4).
    pub fn reserved(&self) -> Reservation {
        let mut reserved = Reservation::default();
        for child in self.children.iter().filter(|child| child.state.reserves()) {
            if let Some(budget) = &child.plan.budget {
                reserved.steps += budget.max_steps.unwrap_or(0);
                reserved.tokens += budget.max_tokens.unwrap_or(0);
                reserved.cost_usd += budget.max_cost_usd.unwrap_or(0.0);
            }
        }
        reserved
    }

    /// What counts against the run's step, token and cost limits: its usage (its own and that
    /// of its ended children) plus what its other children hold in reserve.
    pub fn budget_used(&self) -> Reservation {
        let reserved = self.reserved();
        Reservation {
            steps: self.usage.steps + reserved.steps,
            tokens: self.usage.input_tokens + self.usage.output_tokens + reserved.tokens,
            cost_usd: self.usage.cost_usd + reserved.cost_usd,
        }
    }

    /// The number of admitted children: the parent's slots in use (section 10.8).
    pub fn slots_used(&self) -> usize {
        self.children
            .iter()
            .filter(|child| child.state == ChildState::Admitted)
            .count()
    }

    /// A child of this run.
    pub fn child(&self, run: &RunId) -> Option<&ChildRecord> {
        self.children.iter().find(|child| &child.run == run)
    }

    /// Whether the run is a child run that no engine ever drove (revision 1.4): running, in the
    /// decide phase of its start, with no accepted decision. Its first activation commits nothing
    /// (no `run.resumed`), and a signal to it is due at its first decision.
    pub fn never_driven(&self) -> bool {
        self.parent.is_some()
            && self.status == RunStatus::Running
            && self.revision == 0
            && matches!(
                &self.phase,
                Phase::Decide {
                    event: ControllerEvent::Start,
                    ..
                }
            )
    }

    /// How deep the run is: 0 for a run without a parent.
    pub fn depth(&self) -> u32 {
        self.parent.as_ref().map_or(0, |parent| parent.depth)
    }

    /// The signals the decide request of the current revision carries: those queued up to the
    /// boundary of the phase.
    pub fn signals_due(&self) -> Vec<&QueuedSignal> {
        match &self.phase {
            Phase::Decide { since, .. } => self
                .signals
                .iter()
                .filter(|signal| signal.seq <= *since)
                .collect(),
            _ => Vec::new(),
        }
    }

    /// The decide request of the current revision, when the run waits for a decision.
    /// `elapsed_ms` is the active time to report in `budget`.
    pub fn decide_call(&self, elapsed_ms: u64) -> Option<DecideCall> {
        let Phase::Decide { event, .. } = &self.phase else {
            return None;
        };
        let capabilities = self.capability_set();
        let signals: Vec<Signal> = self
            .signals_due()
            .into_iter()
            .map(|signal| Signal {
                id: signal.id.clone(),
                input: signal.input.clone(),
            })
            .collect();
        Some(DecideCall {
            id: crate::ids::id(format!("{}/{}", self.run, self.revision)),
            run: self.run.clone(),
            revision: self.revision,
            controller: None,
            input: self.task.input.clone(),
            state: self.state.clone(),
            event: event.clone(),
            signals: (capabilities.contains(reins_protocol::capability::Capability::Signal)
                && !signals.is_empty())
            .then_some(signals),
            budget: if capabilities.contains(reins_protocol::capability::Capability::Budget) {
                self.remaining(elapsed_ms)
            } else {
                None
            },
            run_info: None,
            artifacts: None,
        })
    }
}
