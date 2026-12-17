//! Host-facing events (`schema/events.schema.json`, specification sections 8.13 and 8.14).
//!
//! Every run has one ordered log of durable events; a host reads it with `events` or follows it
//! with `subscribe`. Each event type is a struct here, [`Event`] is any of them, and
//! [`AnyEvent`] is what a host has to accept where an event is expected: a defined event, or an
//! event of a type version 1 does not define, which a host ignores while still advancing its
//! cursor.

use std::fmt;
use std::hash::{Hash, Hasher};
use std::marker::PhantomData;

use serde::de::{self, Deserializer, Error as _};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::common::{
    string_enum, ActionType, ApprovalDecision, BaseHashes, BoundEvidence, DiffRef, EffectClasses,
    JsonSchema, ModelUsage, Paths, PolicyDecisionKind, RunStatus, TerminalStatus, Usage,
};
use crate::envelope::Extensions;
use crate::error::ErrorObject;
use crate::ident::{
    ArtifactId, CallId, Digest, EffectId, Name, RequestId, RevisionId, RunId, SignalId, Timestamp,
    WorkspaceId,
};
use crate::serde_util::{float, int, opt_int, present};

/// Implemented by every event struct: the value of its member `type`.
pub trait EventKind {
    /// The event type as it appears on the wire, for example `run.started`.
    const TYPE: &'static str;
}

/// The member `type` of an event struct `E`: a constant.
///
/// It has one value, serializes as [`E::TYPE`](EventKind::TYPE) and deserializes from nothing
/// else. Write `TypeTag::new()` (or `Default::default()`) when building an event by hand; the
/// `new` function of each event does it for you.
pub struct TypeTag<E>(PhantomData<fn() -> E>);

impl<E> TypeTag<E> {
    /// The tag.
    pub const fn new() -> Self {
        TypeTag(PhantomData)
    }
}

impl<E: EventKind> TypeTag<E> {
    /// The event type as it appears on the wire.
    pub const fn as_str(self) -> &'static str {
        E::TYPE
    }
}

impl<E> Clone for TypeTag<E> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<E> Copy for TypeTag<E> {}

impl<E> Default for TypeTag<E> {
    fn default() -> Self {
        Self::new()
    }
}

impl<E> PartialEq for TypeTag<E> {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl<E> Eq for TypeTag<E> {}

impl<E> Hash for TypeTag<E> {
    fn hash<H: Hasher>(&self, _state: &mut H) {}
}

impl<E: EventKind> fmt::Debug for TypeTag<E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(E::TYPE, formatter)
    }
}

impl<E: EventKind> Serialize for TypeTag<E> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(E::TYPE)
    }
}

impl<'de, E: EventKind> Deserialize<'de> for TypeTag<E> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct TagVisitor<E>(PhantomData<fn() -> E>);

        impl<E: EventKind> de::Visitor<'_> for TagVisitor<E> {
            type Value = TypeTag<E>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(formatter, "the event type {:?}", E::TYPE)
            }

            fn visit_str<X: de::Error>(self, value: &str) -> Result<TypeTag<E>, X> {
                if value == E::TYPE {
                    Ok(TypeTag::new())
                } else {
                    Err(X::invalid_value(de::Unexpected::Str(value), &self))
                }
            }
        }

        deserializer.deserialize_str(TagVisitor(PhantomData))
    }
}

/// The member `ephemeral` of an ephemeral event: the constant `true`.
///
/// Durable events do not have the member.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Ephemeral;

impl Serialize for Ephemeral {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bool(true)
    }
}

impl<'de> Deserialize<'de> for Ephemeral {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if bool::deserialize(deserializer)? {
            Ok(Ephemeral)
        } else {
            Err(de::Error::custom(
                "`ephemeral` is true whenever it is present",
            ))
        }
    }
}

/// Type and name of a decided action.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionSummary {
    /// The action type (wire member `type`).
    #[serde(rename = "type")]
    pub action_type: ActionType,
    /// Model role or tool name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<Name>,
}

/// One candidate input of a model call.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextItem {
    /// Provenance class, for example file, rule, memory, tool, signal or task.
    pub source: Name,
    /// Where the item came from: a path or an identifier (wire member `ref`).
    #[serde(rename = "ref", default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    /// Size of the item in bytes.
    #[serde(deserialize_with = "int")]
    pub bytes: u64,
    /// Size of the item in tokens, when known.
    #[serde(
        default,
        deserialize_with = "opt_int",
        skip_serializing_if = "Option::is_none"
    )]
    pub tokens: Option<u64>,
    /// True when the item was included.
    pub selected: bool,
    /// Why the item was selected or dropped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

string_enum! {
    /// A state of a run that is not final.
    ActiveStatus, kind = "active run status" {
        /// The run is executing.
        Running = "running",
        /// The run waits for the host to resolve an approval request.
        AwaitingApproval = "awaiting_approval",
        /// The run waits for the host to resolve an input request.
        AwaitingInput = "awaiting_input",
    }
}

impl From<ActiveStatus> for RunStatus {
    fn from(status: ActiveStatus) -> RunStatus {
        match status {
            ActiveStatus::Running => RunStatus::Running,
            ActiveStatus::AwaitingApproval => RunStatus::AwaitingApproval,
            ActiveStatus::AwaitingInput => RunStatus::AwaitingInput,
        }
    }
}

string_enum! {
    /// What reconciliation found out about an effect that had started without a recorded result.
    ReconcileOutcome, kind = "reconciliation outcome" {
        /// The effect took place.
        Applied = "applied",
        /// The effect did not take place.
        NotApplied = "not_applied",
        /// It could not be determined. The effect fails with `unknown_outcome`.
        Unknown = "unknown",
    }
}

string_enum! {
    /// A limit of a run.
    BudgetLimit, kind = "budget limit" {
        /// Accepted decisions.
        MaxSteps = "max_steps",
        /// Input plus output tokens over all model calls.
        MaxTokens = "max_tokens",
        /// Active time in milliseconds.
        MaxElapsedMs = "max_elapsed_ms",
        /// Reported cost of all model calls in US dollars.
        MaxCostUsd = "max_cost_usd",
    }
}

macro_rules! events {
    ($(
        $(#[$meta:meta])*
        $name:ident = $wire:literal {
            $( fixed { $( $(#[$fixed_meta:meta])* $fixed:ident: $fixed_ty:ty, )* } )?
            required { $( $(#[$required_meta:meta])* $required:ident: $required_ty:ty, )* }
            optional { $( $(#[$optional_meta:meta])* $optional:ident: $optional_ty:ty, )* }
        }
    )+) => {
        $(
            $(#[$meta])*
            #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
            pub struct $name {
                #[doc = concat!("The event type: `\"", $wire, "\"` (wire member `type`).")]
                #[serde(rename = "type")]
                pub event_type: TypeTag<$name>,
                /// Run the event belongs to.
                pub run: RunId,
                /// Position in the durable log, starting at 1 with no gaps; for an ephemeral
                /// event, the position of the last durable event.
                #[serde(deserialize_with = "int")]
                pub seq: u64,
                /// When the event was recorded.
                #[serde(default, skip_serializing_if = "Option::is_none")]
                pub ts: Option<Timestamp>,
                $( $( $(#[$fixed_meta])* pub $fixed: $fixed_ty, )* )?
                $( $(#[$required_meta])* pub $required: $required_ty, )*
                $(
                    $(#[$optional_meta])*
                    #[serde(default, skip_serializing_if = "Option::is_none")]
                    pub $optional: Option<$optional_ty>,
                )*
                /// Extension members.
                #[serde(flatten)]
                pub extensions: Extensions,
            }

            impl $name {
                /// The event with its required members; every optional member is absent.
                pub fn new(run: RunId, seq: u64 $(, $required: $required_ty)*) -> Self {
                    Self {
                        event_type: TypeTag::new(),
                        run,
                        seq,
                        ts: None,
                        $( $( $fixed: <$fixed_ty>::default(), )* )?
                        $( $required, )*
                        $( $optional: None, )*
                        extensions: Extensions::new(),
                    }
                }
            }

            impl EventKind for $name {
                const TYPE: &'static str = $wire;
            }

            impl From<$name> for Event {
                fn from(event: $name) -> Event {
                    Event::$name(event)
                }
            }
        )+

        /// Any host-facing event type defined by version 1.
        ///
        /// It serializes as the event itself and deserializes by the member `type`. A type
        /// version 1 does not define is an error here; use [`AnyEvent`] where such events must
        /// be accepted, which is everywhere a host reads events.
        // The variants differ in size, the largest being the approval request. Events are built
        // once and moved rarely, so the variants are not boxed: matching stays plain.
        #[allow(clippy::large_enum_variant)]
        #[derive(Clone, Debug, PartialEq)]
        pub enum Event {
            $( $(#[$meta])* $name($name), )+
        }

        impl Event {
            /// Every event type of version 1, in the order of the specification.
            pub const TYPES: &'static [&'static str] = &[$( $wire, )+];

            /// The member `type`.
            pub fn event_type(&self) -> &'static str {
                match self {
                    $( Event::$name(_) => $wire, )+
                }
            }

            /// Run the event belongs to.
            pub fn run(&self) -> &RunId {
                match self {
                    $( Event::$name(event) => &event.run, )+
                }
            }

            /// Position in the durable log; for an ephemeral event, the position of the last
            /// durable event.
            pub fn seq(&self) -> u64 {
                match self {
                    $( Event::$name(event) => event.seq, )+
                }
            }

            /// When the event was recorded.
            pub fn ts(&self) -> Option<&Timestamp> {
                match self {
                    $( Event::$name(event) => event.ts.as_ref(), )+
                }
            }

            /// Extension members of the event.
            pub fn extensions(&self) -> &Extensions {
                match self {
                    $( Event::$name(event) => &event.extensions, )+
                }
            }

            fn from_value(value: Value) -> Result<Event, serde_json::Error> {
                let event_type = match value.get("type") {
                    Some(Value::String(event_type)) => event_type.clone(),
                    Some(_) => return Err(serde_json::Error::custom("the member `type` of an event is a string")),
                    None => return Err(serde_json::Error::missing_field("type")),
                };
                match event_type.as_str() {
                    $( $wire => <$name>::deserialize(value).map(Event::$name), )+
                    other => Err(serde_json::Error::custom(format_args!(
                        "unknown event type {other:?}"
                    ))),
                }
            }
        }

        impl Serialize for Event {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                match self {
                    $( Event::$name(event) => event.serialize(serializer), )+
                }
            }
        }
    };
}

events! {
    /// `run.started`: the run was created. Always `seq` 1.
    RunStarted = "run.started" {
        required {
            /// Controller of the run.
            controller: Name,
        }
        optional {
            /// Default workspace of the run.
            workspace: WorkspaceId,
            /// Base revision of the default workspace.
            workspace_revision: RevisionId,
            /// Parent run, for a child run.
            parent: RunId,
        }
    }

    /// `run.status`: the run moved between `running`, `awaiting_approval` and `awaiting_input`.
    RunStatusChanged = "run.status" {
        required {
            /// The state the run is in now.
            status: ActiveStatus,
        }
        optional {
            /// The state the run was in before.
            previous: ActiveStatus,
        }
    }

    /// `run.resumed`: the run was rebuilt from the store and continues.
    RunResumed = "run.resumed" {
        required {
            /// State revision the run continues from.
            #[serde(deserialize_with = "int")]
            revision: u64,
            /// The state of the run.
            status: RunStatus,
            /// Requests that are still pending.
            pending: Vec<RequestId>,
        }
        optional {}
    }

    /// `run.completed`: a `finish` action was accepted. Last durable event of the run.
    RunCompleted = "run.completed" {
        required {
            /// Diffs of the candidate revision.
            diffs: Vec<DiffRef>,
            /// Evidence bound to the candidate revision.
            evidence: Vec<BoundEvidence>,
            /// What the run consumed.
            usage: Usage,
        }
        optional {
            /// Output of the `finish` action.
            #[serde(deserialize_with = "present")]
            output: Value,
        }
    }

    /// `run.failed`: the run ended with an error. Last durable event of the run.
    RunFailed = "run.failed" {
        required {
            /// Why the run failed.
            error: ErrorObject,
            /// What the run consumed.
            usage: Usage,
        }
        optional {}
    }

    /// `run.cancelled`: the run was cancelled. Last durable event of the run.
    RunCancelled = "run.cancelled" {
        required {
            /// What the run consumed.
            usage: Usage,
        }
        optional {
            /// Why the run was cancelled, as the host stated it.
            reason: String,
        }
    }

    /// `step.decided`: a decision was accepted and recorded together with the intent to run its
    /// action.
    StepDecided = "step.decided" {
        required {
            /// State revision the decision was made from.
            #[serde(deserialize_with = "int")]
            revision: u64,
            /// Effect ID of the action.
            effect: EffectId,
            /// Type and name of the action.
            action: ActionSummary,
        }
        optional {}
    }

    /// `model.started`: a model adapter was invoked.
    ModelStarted = "model.started" {
        required {
            /// The `invoke` request.
            call: CallId,
            /// The effect the call executes.
            effect: EffectId,
            /// Model role.
            name: Name,
            /// Model provider.
            provider: Name,
        }
        optional {
            /// The provider's model identifier.
            model: String,
            /// 1 for the primary binding, 2 for the first fallback, and so on.
            #[serde(deserialize_with = "opt_int")]
            attempt: u64,
        }
    }

    /// `model.delta`: partial model output. Ephemeral.
    ModelDelta = "model.delta" {
        fixed {
            /// Marks an ephemeral event: `true`.
            ephemeral: Ephemeral,
        }
        required {
            /// The `invoke` request.
            call: CallId,
            /// Model role.
            name: Name,
            /// Increment as the adapter sent it, or the merge of several.
            delta: Value,
        }
        optional {
            /// Number of adapter deltas merged into this event.
            #[serde(deserialize_with = "opt_int")]
            coalesced: u64,
        }
    }

    /// `model.completed`: a model call returned its complete output.
    ModelCompleted = "model.completed" {
        required {
            /// The `invoke` request.
            call: CallId,
            /// The effect the call executed.
            effect: EffectId,
            /// Model role.
            name: Name,
        }
        optional {
            /// Model provider.
            provider: Name,
            /// The provider's model identifier.
            model: String,
            /// What the call consumed.
            usage: ModelUsage,
            /// Why the model stopped.
            stop: String,
            /// Output, when it fits the inline limit. Never together with `value_ref`.
            #[serde(deserialize_with = "present")]
            value: Value,
            /// Artifact holding the output as JSON, when it does not.
            value_ref: ArtifactId,
            /// How long the call took, in milliseconds.
            #[serde(deserialize_with = "opt_int")]
            duration_ms: u64,
        }
    }

    /// `model.failed`: a model call failed.
    ModelFailed = "model.failed" {
        required {
            /// The `invoke` request.
            call: CallId,
            /// The effect the call executed.
            effect: EffectId,
            /// Model role.
            name: Name,
            /// Why the call failed.
            error: ErrorObject,
        }
        optional {
            /// Model provider.
            provider: Name,
            /// The provider's model identifier.
            model: String,
            /// Provider that is tried next, when there is one.
            fallback: Name,
        }
    }

    /// `tool.started`: execution of a tool began. For a tool that is not idempotent this is the
    /// durable started mark.
    ToolStarted = "tool.started" {
        required {
            /// The `invoke` request.
            call: CallId,
            /// The effect the call executes.
            effect: EffectId,
            /// The tool.
            tool: Name,
        }
        optional {
            /// Arguments, when they fit the inline limit. Never together with `args_ref`.
            args: Map<String, Value>,
            /// Artifact holding the arguments as JSON, when they do not.
            args_ref: ArtifactId,
            /// Workspace the call runs on.
            workspace: WorkspaceId,
            /// Revision of the workspace when the call was dispatched.
            workspace_revision: RevisionId,
        }
    }

    /// `tool.progress`: partial tool output. Ephemeral.
    ToolProgress = "tool.progress" {
        fixed {
            /// Marks an ephemeral event: `true`.
            ephemeral: Ephemeral,
        }
        required {
            /// The `invoke` request.
            call: CallId,
            /// The tool.
            tool: Name,
            /// Increment as the adapter sent it, or the latest of several.
            delta: Value,
        }
        optional {
            /// Number of adapter deltas this event stands for.
            #[serde(deserialize_with = "opt_int")]
            coalesced: u64,
        }
    }

    /// `tool.completed`: a tool returned a value.
    ToolCompleted = "tool.completed" {
        required {
            /// The `invoke` request.
            call: CallId,
            /// The effect the call executed.
            effect: EffectId,
            /// The tool.
            tool: Name,
        }
        optional {
            /// Value, when it fits the inline limit. Never together with `value_ref`.
            #[serde(deserialize_with = "present")]
            value: Value,
            /// Artifact holding the value as JSON, when it does not.
            value_ref: ArtifactId,
            /// Revision of the workspace after the call.
            workspace_revision: RevisionId,
            /// How long the call took, in milliseconds.
            #[serde(deserialize_with = "opt_int")]
            duration_ms: u64,
        }
    }

    /// `tool.failed`: a tool action ended with an error, whether or not execution began.
    ToolFailed = "tool.failed" {
        required {
            /// The effect of the action.
            effect: EffectId,
            /// The tool.
            tool: Name,
            /// Why the action failed.
            error: ErrorObject,
        }
        optional {
            /// The `invoke` request. Absent when the tool was never invoked.
            call: CallId,
            /// How long the call took, in milliseconds.
            #[serde(deserialize_with = "opt_int")]
            duration_ms: u64,
        }
    }

    /// `policy.decided`: policy was evaluated for a tool action.
    PolicyDecided = "policy.decided" {
        required {
            /// The effect of the action.
            effect: EffectId,
            /// The tool.
            tool: Name,
            /// What policy decided.
            decision: PolicyDecisionKind,
        }
        optional {
            /// Why, for people.
            reason: String,
            /// Index of the matching rule in `policy.rules`.
            #[serde(deserialize_with = "opt_int")]
            rule: u64,
            /// Approval request created by a `defer`. Present exactly when `decision` is `defer`.
            request: RequestId,
        }
    }

    /// `approval.requested`: policy deferred a tool action. Nothing runs until the host allows
    /// it.
    ApprovalRequested = "approval.requested" {
        required {
            /// Identifier of the pending request, to pass to `resolve`.
            id: RequestId,
            /// The tool the action names.
            tool: Name,
        }
        optional {
            /// The effect of the action.
            effect: EffectId,
            /// Workspace the action runs on.
            workspace: WorkspaceId,
            /// Revision the approval is bound to.
            workspace_revision: RevisionId,
            /// Diff the tool would apply.
            patch_ref: ArtifactId,
            /// Exact arguments, when they fit the inline limit. Never together with `args_ref`.
            args: Map<String, Value>,
            /// Artifact holding the arguments as JSON, when they do not.
            args_ref: ArtifactId,
            /// Digest of the RFC 8785 canonical form of the arguments.
            args_hash: Digest,
            /// Declared effects of the tool.
            effects: EffectClasses,
            /// Resource scope of the call.
            paths: Paths,
            /// Digest of each file the approval is bound to.
            base_hashes: BaseHashes,
            /// When the request expires. Absent means it never does.
            expires_at: Timestamp,
            /// Why policy deferred.
            reason: String,
        }
    }

    /// `approval.resolved`: the host answered an approval request.
    ApprovalResolved = "approval.resolved" {
        required {
            /// Identifier of the request.
            id: RequestId,
            /// The host's answer.
            decision: ApprovalDecision,
        }
        optional {
            /// Who authorized the decision.
            identity: String,
            /// Why, for people.
            reason: String,
            /// The tool the action names.
            tool: Name,
            /// The effect of the action.
            effect: EffectId,
        }
    }

    /// `approval.expired`: an approval request reached its deadline unanswered. The action does
    /// not run.
    ApprovalExpired = "approval.expired" {
        required {
            /// Identifier of the request.
            id: RequestId,
        }
        optional {
            /// The tool the action names.
            tool: Name,
            /// The effect of the action.
            effect: EffectId,
        }
    }

    /// `approval.invalidated`: something an approval was bound to changed. The action does not
    /// run.
    ApprovalInvalidated = "approval.invalidated" {
        required {
            /// Identifier of the request.
            id: RequestId,
        }
        optional {
            /// The tool the action names.
            tool: Name,
            /// The effect of the action.
            effect: EffectId,
            /// Files whose content no longer matches.
            paths: Paths,
            /// Revision the workspace has now.
            workspace_revision: RevisionId,
            /// What changed, for people.
            reason: String,
        }
    }

    /// `input.requested`: the controller asked the host for information.
    InputRequested = "input.requested" {
        required {
            /// Identifier of the pending request, to pass to `resolve`.
            id: RequestId,
            /// Question for the host.
            prompt: String,
        }
        optional {
            /// Schema the response value must satisfy.
            schema: JsonSchema,
            /// When the request expires. Absent means it never does.
            expires_at: Timestamp,
            /// The effect of the `input` action.
            effect: EffectId,
        }
    }

    /// `input.resolved`: the host answered an input request.
    InputResolved = "input.resolved" {
        required {
            /// Identifier of the request.
            id: RequestId,
        }
        optional {
            /// Who supplied the value.
            identity: String,
        }
    }

    /// `input.expired`: an input request reached its deadline unanswered.
    InputExpired = "input.expired" {
        required {
            /// Identifier of the request.
            id: RequestId,
        }
        optional {}
    }

    /// `signal.accepted`: a signal was queued.
    SignalAccepted = "signal.accepted" {
        required {
            /// Identifier of the signal.
            signal: SignalId,
        }
        optional {}
    }

    /// `signal.delivered`: a signal was handed to the controller.
    SignalDelivered = "signal.delivered" {
        required {
            /// Identifier of the signal.
            signal: SignalId,
            /// State revision of the decide request that carried it.
            #[serde(deserialize_with = "int")]
            revision: u64,
        }
        optional {}
    }

    /// `checkpoint.saved`: a `checkpoint` action was recorded.
    CheckpointSaved = "checkpoint.saved" {
        required {
            /// State revision after the checkpoint.
            #[serde(deserialize_with = "int")]
            revision: u64,
        }
        optional {
            /// Name of the recovery point, for people.
            label: String,
            /// The effect of the `checkpoint` action.
            effect: EffectId,
        }
    }

    /// `evidence.recorded`: the engine added an item to the evidence ledger.
    EvidenceRecorded = "evidence.recorded" {
        required {
            /// The item, bound to its call and workspace revision.
            evidence: BoundEvidence,
        }
        optional {}
    }

    /// `context.assembled`: a context builder assembled the input of a model call.
    ContextAssembled = "context.assembled" {
        required {
            /// The effect of the `model` action.
            effect: EffectId,
            /// Model role.
            name: Name,
            /// The candidate inputs, selected or dropped.
            items: Vec<ContextItem>,
            /// Total size of the selected items.
            #[serde(deserialize_with = "int")]
            bytes: u64,
        }
        optional {
            /// The context builder.
            builder: Name,
            /// Total tokens of the selected items, when known.
            #[serde(deserialize_with = "opt_int")]
            tokens: u64,
        }
    }

    /// `effect.reconciled`: the engine determined what happened to an interrupted effect, one that
    /// had started without a recorded result: after a restart, or when the process serving the
    /// call was lost during it (revision 1.4).
    EffectReconciled = "effect.reconciled" {
        required {
            /// The effect.
            effect: EffectId,
            /// The tool.
            tool: Name,
            /// What happened to the effect.
            outcome: ReconcileOutcome,
        }
        optional {}
    }

    /// `budget.exceeded`: a limit was reached. The run fails with `budget_exceeded`.
    BudgetExceeded = "budget.exceeded" {
        required {
            /// The limit that was reached.
            limit: BudgetLimit,
            /// Configured limit.
            #[serde(serialize_with = "float")]
            max: f64,
            /// Consumption when the limit was hit.
            #[serde(serialize_with = "float")]
            used: f64,
        }
        optional {}
    }

    /// `child.started`: a child run was created.
    ChildStarted = "child.started" {
        required {
            /// Run ID of the child.
            child: RunId,
            /// The key the controller chose in the `spawn` action.
            key: Name,
        }
        optional {
            /// The effect of the `spawn` action.
            effect: EffectId,
        }
    }

    /// `child.finished`: a child run ended.
    ChildFinished = "child.finished" {
        required {
            /// Run ID of the child.
            child: RunId,
            /// The key the controller chose in the `spawn` action.
            key: Name,
            /// How the child ended.
            status: TerminalStatus,
        }
        optional {}
    }

    /// `custom`: an event the controller published with `emit`.
    Custom = "custom" {
        required {
            /// Name of the custom event.
            name: Name,
        }
        optional {
            /// Free-form payload.
            #[serde(deserialize_with = "present")]
            data: Value,
            /// State revision of the decision that emitted it.
            #[serde(deserialize_with = "opt_int")]
            revision: u64,
        }
    }
}

impl Event {
    /// Whether the event is ephemeral: `model.delta` or `tool.progress`. Ephemeral events are
    /// delivered only to live subscriptions and are never stored or replayed.
    pub fn is_ephemeral(&self) -> bool {
        matches!(self, Event::ModelDelta(_) | Event::ToolProgress(_))
    }

    /// Whether the event is the last durable event of its run: `run.completed`, `run.failed` or
    /// `run.cancelled`.
    pub fn is_final(&self) -> bool {
        matches!(
            self,
            Event::RunCompleted(_) | Event::RunFailed(_) | Event::RunCancelled(_)
        )
    }
}

impl<'de> Deserialize<'de> for Event {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        Event::from_value(value).map_err(de::Error::custom)
    }
}

fn unknown_event_type<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let event_type = String::deserialize(deserializer)?;
    if event_type.is_empty() {
        Err(de::Error::custom(
            "the member `type` of an event is not empty",
        ))
    } else if Event::TYPES.contains(&event_type.as_str()) {
        Err(de::Error::custom(format_args!(
            "{event_type:?} is an event type version 1 defines, not an unknown one"
        )))
    } else {
        Ok(event_type)
    }
}

/// An event whose `type` version 1 does not define.
///
/// New event types can appear in a minor release. A host ignores such an event and still
/// advances its cursor past it. Everything but `type`, `run` and `seq` is kept verbatim in
/// `members`, so the event can be written again unchanged.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UnknownEvent {
    /// The event type (wire member `type`): not empty, and none of [`Event::TYPES`].
    #[serde(rename = "type", deserialize_with = "unknown_event_type")]
    pub event_type: String,
    /// Run the event belongs to.
    pub run: RunId,
    /// Position in the durable log.
    #[serde(deserialize_with = "int")]
    pub seq: u64,
    /// Every other member of the event. It must not contain `type`, `run` or `seq`.
    #[serde(flatten)]
    pub members: Map<String, Value>,
}

/// What a host accepts where an event is expected: a defined event, or an event of an unknown
/// type.
///
/// An event of a defined type that does not follow its definition is an error, not an unknown
/// event.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq)]
pub enum AnyEvent {
    /// An event type version 1 defines.
    Known(Event),
    /// An event type version 1 does not define. Ignore it, and advance the cursor past it.
    Unknown(UnknownEvent),
}

impl AnyEvent {
    /// The member `type`.
    pub fn event_type(&self) -> &str {
        match self {
            AnyEvent::Known(event) => event.event_type(),
            AnyEvent::Unknown(event) => &event.event_type,
        }
    }

    /// Run the event belongs to.
    pub fn run(&self) -> &RunId {
        match self {
            AnyEvent::Known(event) => event.run(),
            AnyEvent::Unknown(event) => &event.run,
        }
    }

    /// Position in the durable log; for an ephemeral event, the position of the last durable
    /// event.
    pub fn seq(&self) -> u64 {
        match self {
            AnyEvent::Known(event) => event.seq(),
            AnyEvent::Unknown(event) => event.seq,
        }
    }

    /// The event, when version 1 defines its type.
    pub fn known(&self) -> Option<&Event> {
        match self {
            AnyEvent::Known(event) => Some(event),
            AnyEvent::Unknown(_) => None,
        }
    }

    /// The event, when version 1 defines its type.
    pub fn into_known(self) -> Option<Event> {
        match self {
            AnyEvent::Known(event) => Some(event),
            AnyEvent::Unknown(_) => None,
        }
    }
}

impl From<Event> for AnyEvent {
    fn from(event: Event) -> AnyEvent {
        AnyEvent::Known(event)
    }
}

impl From<UnknownEvent> for AnyEvent {
    fn from(event: UnknownEvent) -> AnyEvent {
        AnyEvent::Unknown(event)
    }
}

impl Serialize for AnyEvent {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            AnyEvent::Known(event) => event.serialize(serializer),
            AnyEvent::Unknown(event) => event.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for AnyEvent {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        let defined = value
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|event_type| Event::TYPES.contains(&event_type));
        if defined {
            Event::from_value(value)
                .map(AnyEvent::Known)
                .map_err(de::Error::custom)
        } else {
            UnknownEvent::deserialize(value)
                .map(AnyEvent::Unknown)
                .map_err(de::Error::custom)
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn an_event_round_trips_through_its_struct_and_the_enum() {
        let text = json!({
            "type": "approval.requested", "run": "run_42", "seq": 17, "id": "req_8",
            "tool": "workspace.apply_patch", "workspace_revision": "rev_5", "patch_ref": "diff_21",
            "base_hashes": {"src/a.py": null}, "x_trace": "t"
        });
        let event: ApprovalRequested = serde_json::from_value(text.clone()).unwrap();
        assert_eq!(event.id, "req_8");
        assert_eq!(event.base_hashes.as_ref().unwrap()["src/a.py"], None);
        assert_eq!(event.extensions.get("x_trace"), Some(&json!("t")));
        assert_eq!(serde_json::to_value(&event).unwrap(), text);

        let any: Event = serde_json::from_value(text.clone()).unwrap();
        assert_eq!(any, Event::ApprovalRequested(event));
        assert_eq!(any.event_type(), "approval.requested");
        assert_eq!(any.seq(), 17);
        assert_eq!(any.run(), "run_42");
        assert!(!any.is_ephemeral());
        assert_eq!(serde_json::to_value(&any).unwrap(), text);
    }

    #[test]
    fn the_type_is_fixed_per_struct() {
        let other = json!({"type": "input.expired", "run": "r", "seq": 2, "id": "q"});
        assert!(serde_json::from_value::<InputExpired>(other.clone()).is_ok());
        assert!(serde_json::from_value::<ApprovalExpired>(other).is_err());
        assert!(
            serde_json::from_value::<InputExpired>(json!({"run": "r", "seq": 2, "id": "q"}))
                .is_err()
        );
        let unknown_member =
            json!({"type": "input.expired", "run": "r", "seq": 2, "id": "q", "extra": 1});
        assert!(serde_json::from_value::<InputExpired>(unknown_member.clone()).is_err());
        assert!(serde_json::from_value::<Event>(unknown_member.clone()).is_err());
        // A defined type that does not follow its definition is not an unknown event.
        assert!(serde_json::from_value::<AnyEvent>(unknown_member).is_err());
    }

    #[test]
    fn constructors_fill_the_constants() {
        let delta = ModelDelta::new(
            "r".parse().unwrap(),
            4,
            "call_1".parse().unwrap(),
            "coder".parse().unwrap(),
            json!({"text": "Hi"}),
        );
        assert_eq!(
            serde_json::to_value(&delta).unwrap(),
            json!({"type": "model.delta", "run": "r", "seq": 4, "ephemeral": true, "call": "call_1", "name": "coder", "delta": {"text": "Hi"}})
        );
        assert!(Event::from(delta).is_ephemeral());
        let not_ephemeral = json!({"type": "model.delta", "run": "r", "seq": 4, "ephemeral": false, "call": "c", "name": "n", "delta": 1});
        assert!(serde_json::from_value::<Event>(not_ephemeral).is_err());
        assert_eq!(TypeTag::<RunFailed>::new().as_str(), "run.failed");
        assert_eq!(
            format!("{:?}", TypeTag::<RunFailed>::new()),
            "\"run.failed\""
        );
    }

    #[test]
    fn unknown_events_are_kept_verbatim() {
        let text = json!({"type": "workspace.snapshotted", "run": "r", "seq": 9, "ts": "2026-01-01T00:00:00Z", "size": {"bytes": 3}});
        let any: AnyEvent = serde_json::from_value(text.clone()).unwrap();
        assert!(any.known().is_none());
        assert_eq!(any.event_type(), "workspace.snapshotted");
        assert_eq!(any.seq(), 9);
        assert_eq!(serde_json::to_value(&any).unwrap(), text);

        assert!(serde_json::from_value::<Event>(text).is_err());
        for bad in [
            json!({"type": "", "run": "r", "seq": 1}),
            json!({"type": 7, "run": "r", "seq": 1}),
            json!({"run": "r", "seq": 1}),
            json!({"type": "later.added", "seq": 1}),
            json!({"type": "later.added", "run": "r"}),
        ] {
            assert!(
                serde_json::from_value::<AnyEvent>(bad.clone()).is_err(),
                "{bad}"
            );
        }
        let defined = json!({"type": "run.failed", "run": "r", "seq": 1});
        assert!(serde_json::from_value::<UnknownEvent>(defined).is_err());
    }

    #[test]
    fn the_type_list_matches_the_variants() {
        assert_eq!(Event::TYPES.len(), 33);
        assert_eq!(Event::TYPES[0], "run.started");
        assert_eq!(Event::TYPES[32], "custom");
        assert_eq!(
            RunStatus::from(ActiveStatus::AwaitingInput),
            RunStatus::AwaitingInput
        );
    }
}
