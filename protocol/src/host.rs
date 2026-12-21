//! Contract 1, host and runtime: the operations a host calls, their replies, and the two
//! notifications of a subscription (`schema/host.schema.json`, specification section 8).
//!
//! Every operation is a request with `op` and `params`, answered with a reply that carries
//! `result`. The requests are aliases of [`Request`], the replies aliases of [`Reply`];
//! [`HostRequest`] is any of the requests, for a runtime that dispatches on `op`.

use serde::de::{self, Deserializer, Error as _};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::adapter::{CancelOp, HelloOp, PutArtifactOp, PutArtifactParams};
use crate::common::{
    string_enum, ApprovalDecision, ArtifactRef, BaseHashes, BoundEvidence, Capabilities, DiffRef,
    EffectClasses, JsonSchema, NamedItem, Paths, PeerInfo, ProtocolRange, ProvidedController,
    ProvidedModel, RunStatus, ToolSpec, Usage, WorkspaceSpec,
};
use crate::config::RunConfig;
use crate::envelope::{Empty, Extensions, Reply, Request, Version};
use crate::error::ErrorObject;
use crate::events::AnyEvent;
use crate::ident::{
    ArtifactId, Digest, EffectId, MessageId, Name, RequestId, RevisionId, RunId, SignalId,
    SubscriptionId, Timestamp, WorkspaceId,
};
use crate::serde_util::{int, opt_int, present, string_constant};

string_constant! {
    /// The `op` of a start request: `"start"`.
    StartOp = "start"
}

string_constant! {
    /// The `op` of an events request: `"events"`.
    EventsOp = "events"
}

string_constant! {
    /// The `op` of a subscribe request: `"subscribe"`.
    SubscribeOp = "subscribe"
}

string_constant! {
    /// The `op` of an unsubscribe request: `"unsubscribe"`.
    UnsubscribeOp = "unsubscribe"
}

string_constant! {
    /// The `op` of a signal request: `"signal"`.
    SignalOp = "signal"
}

string_constant! {
    /// The `op` of a resolve request: `"resolve"`.
    ResolveOp = "resolve"
}

string_constant! {
    /// The `op` of a resume request: `"resume"`.
    ResumeOp = "resume"
}

string_constant! {
    /// The `op` of a result request: `"result"`.
    ResultOp = "result"
}

string_constant! {
    /// The `op` of an artifact request: `"artifact"`.
    ArtifactOp = "artifact"
}

string_constant! {
    /// The `op` of a provide request: `"provide"` (section 8.15, revision 1.4).
    ProvideOp = "provide"
}

string_constant! {
    /// The `op` of an event notification: `"event"`.
    EventOp = "event"
}

string_constant! {
    /// The `op` of an end notification: `"end"`.
    EndOp = "end"
}

/// What the host serves on its own connection, as its `hello` states it. With the host capability
/// `provide` the host changes it later ([`ProvideParams`], section 8.15, revision 1.4); `hello`
/// never carries the members that `provide` adds.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostProvides {
    /// Controllers, invoked with `decide`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controllers: Option<Vec<NamedItem>>,
    /// Tools, invoked as `tool:<name>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<ToolSpec>>,
    /// Model providers, invoked as `model:<name>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models: Option<Vec<NamedItem>>,
    /// Policies, invoked as `policy:<name>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policies: Option<Vec<NamedItem>>,
}

/// Items a host adds with `provide` (section 8.15). An item whose kind and name the host already
/// provides replaces it. At least one member. Revision 1.4.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostProvision {
    /// Controllers, invoked with `decide`, each with the capabilities it handles if it says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controllers: Option<Vec<ProvidedController>>,
    /// Tools, invoked as `tool:<name>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<ToolSpec>>,
    /// Model providers, invoked as `model:<name>`, each with its chat features if it has any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models: Option<Vec<ProvidedModel>>,
    /// Policies, invoked as `policy:<name>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policies: Option<Vec<NamedItem>>,
    /// Context builders, invoked as `context:<name>` (section 7.9).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_builders: Option<Vec<NamedItem>>,
    /// Observers, invoked as `observer:<name>` (section 7.9).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observers: Option<Vec<NamedItem>>,
}

/// Names a host stops providing with `provide`, per kind (section 8.15). A name the host does not
/// provide is ignored. At least one member. Revision 1.4.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostWithdrawal {
    /// Controllers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controllers: Option<Vec<Name>>,
    /// Tools.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<Name>>,
    /// Model providers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models: Option<Vec<Name>>,
    /// Policies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policies: Option<Vec<Name>>,
    /// Context builders.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_builders: Option<Vec<Name>>,
    /// Observers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observers: Option<Vec<Name>>,
}

/// `params` of `provide` (section 8.15): what to add or replace, and what to stop providing. At
/// least one member. Revision 1.4.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProvideParams {
    /// Items to add or replace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provides: Option<HostProvision>,
    /// Names to stop providing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub withdraw: Option<HostWithdrawal>,
}

/// The names a host connection provides, per kind, each list sorted (section 8.15). Revision
/// 1.4.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProvidedNames {
    /// Controllers.
    pub controllers: Vec<Name>,
    /// Tools.
    pub tools: Vec<Name>,
    /// Model providers.
    pub models: Vec<Name>,
    /// Policies.
    pub policies: Vec<Name>,
    /// Context builders.
    pub context_builders: Vec<Name>,
    /// Observers.
    pub observers: Vec<Name>,
}

/// `result` of `provide`. Revision 1.4.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProvideResult {
    /// What the connection provides after the request.
    pub provides: ProvidedNames,
}

/// What to do.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Task {
    /// Task input. Its shape is defined by the controller.
    pub input: Value,
    /// Workspace of the run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<WorkspaceSpec>,
    /// Controller name; overrides `config.controller.name`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controller: Option<Name>,
}

impl Task {
    /// A task with input and nothing else.
    pub fn new(input: Value) -> Self {
        Self {
            input,
            workspace: None,
            controller: None,
        }
    }
}

/// Where a run stands.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunSnapshot {
    /// The run.
    pub run: RunId,
    /// Its state.
    pub status: RunStatus,
    /// Sequence number of the run's last durable event.
    #[serde(deserialize_with = "int")]
    pub seq: u64,
}

/// Answer to an approval request.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalResponse {
    /// Whether the action may run.
    pub decision: ApprovalDecision,
    /// Why, for people. Passed on to the controller with a denial.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Who authorizes the decision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<String>,
}

impl ApprovalResponse {
    /// An approval: the action may run, once.
    pub fn allow() -> Self {
        Self {
            decision: ApprovalDecision::Allow,
            reason: None,
            identity: None,
        }
    }

    /// A denial: the action must not run.
    pub fn deny() -> Self {
        Self {
            decision: ApprovalDecision::Deny,
            reason: None,
            identity: None,
        }
    }
}

/// Answer to an input request.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputResponse {
    /// The requested information.
    pub value: Value,
    /// Who supplies the value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<String>,
}

impl InputResponse {
    /// A response that carries `value`.
    pub fn new(value: Value) -> Self {
        Self {
            value,
            identity: None,
        }
    }
}

/// The `response` of a `resolve`: an approval response for an approval request, an input
/// response for an input request.
#[derive(Clone, Debug, PartialEq)]
pub enum ResolveResponse {
    /// Answer to an approval request. It has the member `decision`.
    Approval(ApprovalResponse),
    /// Answer to an input request. It has the member `value`.
    Input(InputResponse),
}

impl From<ApprovalResponse> for ResolveResponse {
    fn from(response: ApprovalResponse) -> Self {
        ResolveResponse::Approval(response)
    }
}

impl From<InputResponse> for ResolveResponse {
    fn from(response: InputResponse) -> Self {
        ResolveResponse::Input(response)
    }
}

impl Serialize for ResolveResponse {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            ResolveResponse::Approval(response) => response.serialize(serializer),
            ResolveResponse::Input(response) => response.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for ResolveResponse {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // The two forms are told apart by their required member. Both are closed, so an object
        // with `decision` and `value` is neither.
        let value = Value::deserialize(deserializer)?;
        if value.get("decision").is_some() {
            ApprovalResponse::deserialize(value)
                .map(ResolveResponse::Approval)
                .map_err(de::Error::custom)
        } else {
            InputResponse::deserialize(value)
                .map(ResolveResponse::Input)
                .map_err(de::Error::custom)
        }
    }
}

/// An approval request that awaits `resolve`. It repeats what `approval.requested` reported.
///
/// On the wire it has the member `"kind":"approval"`, which [`PendingRequest`] adds and checks.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingApproval {
    /// Identifier of the request, to pass to `resolve`.
    pub id: RequestId,
    /// Sequence number of the `approval.requested` event.
    #[serde(deserialize_with = "int")]
    pub seq: u64,
    /// The tool the action names.
    pub tool: Name,
    /// The effect of the action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect: Option<EffectId>,
    /// Workspace the action runs on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<WorkspaceId>,
    /// Revision the approval is bound to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_revision: Option<RevisionId>,
    /// Diff the tool would apply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch_ref: Option<ArtifactId>,
    /// Exact arguments, when they fit the inline limit. Never together with `args_ref`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Map<String, Value>>,
    /// Artifact holding the arguments as JSON, when they do not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args_ref: Option<ArtifactId>,
    /// Digest of the RFC 8785 canonical form of the arguments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args_hash: Option<Digest>,
    /// Declared effects of the tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effects: Option<EffectClasses>,
    /// Resource scope of the call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paths: Option<Paths>,
    /// Digest of each file the approval is bound to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_hashes: Option<BaseHashes>,
    /// When the request expires. Absent means it never does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<Timestamp>,
    /// Why policy deferred.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// An input request that awaits `resolve`. It repeats what `input.requested` reported.
///
/// On the wire it has the member `"kind":"input"`, which [`PendingRequest`] adds and checks.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingInput {
    /// Identifier of the request, to pass to `resolve`.
    pub id: RequestId,
    /// Sequence number of the `input.requested` event.
    #[serde(deserialize_with = "int")]
    pub seq: u64,
    /// Question for the host.
    pub prompt: String,
    /// Schema the response value must satisfy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<JsonSchema>,
    /// When the request expires. Absent means it never does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<Timestamp>,
    /// The effect of the `input` action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect: Option<EffectId>,
}

/// A pending request: something a run waits for the host to resolve.
// An approval request carries more than an input request. A result lists a handful of pending
// requests at most, so the variants are not boxed: matching stays plain.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PendingRequest {
    /// An approval request.
    Approval(PendingApproval),
    /// An input request.
    Input(PendingInput),
}

impl PendingRequest {
    /// Identifier of the request, to pass to `resolve`.
    pub fn id(&self) -> &RequestId {
        match self {
            PendingRequest::Approval(request) => &request.id,
            PendingRequest::Input(request) => &request.id,
        }
    }

    /// Sequence number of the event that reported the request.
    pub fn seq(&self) -> u64 {
        match self {
            PendingRequest::Approval(request) => request.seq,
            PendingRequest::Input(request) => request.seq,
        }
    }
}

/// `params` of `hello`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostHelloParams {
    /// Versions the host speaks.
    pub protocol: ProtocolRange,
    /// The host, for diagnostics.
    pub host: PeerInfo,
    /// Protocol capabilities the host supports.
    pub capabilities: Capabilities,
    /// What the host serves on its own connection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provides: Option<HostProvides>,
}

/// `result` of `hello`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostHelloResult {
    /// Version chosen from the offered range.
    #[serde(deserialize_with = "int")]
    pub protocol: u32,
    /// The runtime, for diagnostics.
    pub runtime: PeerInfo,
    /// Protocol capabilities the runtime supports.
    pub capabilities: Capabilities,
}

/// `params` of `start`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartParams {
    /// What to do.
    pub task: Task,
    /// The run configuration.
    pub config: RunConfig,
    /// Run identifier chosen by the host. Absent means the runtime chooses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<RunId>,
}

/// `params` of `events`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventsParams {
    /// The run.
    pub run: RunId,
    /// Cursor: return events with a greater `seq`. 0 reads from the beginning.
    #[serde(deserialize_with = "int")]
    pub after: u64,
    /// Maximum number of events, at most 1000. Absent means 100.
    #[serde(
        default,
        deserialize_with = "opt_int",
        skip_serializing_if = "Option::is_none"
    )]
    pub limit: Option<u32>,
    /// How long to wait for a first event when none is available. Absent means 0.
    #[serde(
        default,
        deserialize_with = "opt_int",
        skip_serializing_if = "Option::is_none"
    )]
    pub wait_ms: Option<u64>,
}

/// `result` of `events`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventsResult {
    /// Durable events in `seq` order.
    pub events: Vec<AnyEvent>,
    /// Cursor for the next read.
    #[serde(deserialize_with = "int")]
    pub next: u64,
    /// The state of the run.
    pub status: RunStatus,
    /// True when the run is in a final state and no durable event follows `next`.
    pub done: bool,
}

/// `params` of `subscribe`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubscribeParams {
    /// The run.
    pub run: RunId,
    /// Cursor: deliver events with a greater `seq`. 0 delivers from the beginning.
    #[serde(deserialize_with = "int")]
    pub after: u64,
}

/// `result` of `subscribe`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubscribeResult {
    /// Identifier of the subscription. Its notifications carry it.
    pub sub: SubscriptionId,
}

/// `params` of `unsubscribe`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnsubscribeParams {
    /// The subscription to stop.
    pub sub: SubscriptionId,
}

/// `params` of `signal`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignalParams {
    /// The run.
    pub run: RunId,
    /// Host-defined content, delivered to the controller verbatim.
    pub input: Value,
}

impl SignalParams {
    /// The run, which goes into the path of the HTTP request, and the body.
    pub fn into_http(self) -> (RunId, SignalBody) {
        (self.run, SignalBody { input: self.input })
    }
}

/// HTTP request body of `signal` (specification section 11.4): its params without `run`, which
/// is in the path.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignalBody {
    /// Host-defined content, delivered to the controller verbatim.
    pub input: Value,
}

impl SignalBody {
    /// The params of the operation on `run`.
    pub fn into_params(self, run: RunId) -> SignalParams {
        SignalParams {
            run,
            input: self.input,
        }
    }
}

/// `result` of `signal`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignalResult {
    /// Identifier of the accepted signal.
    pub signal: SignalId,
    /// Sequence number of the `signal.accepted` event.
    #[serde(deserialize_with = "int")]
    pub seq: u64,
}

/// `params` of `resolve`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolveParams {
    /// The run.
    pub run: RunId,
    /// The pending request to satisfy.
    pub request: RequestId,
    /// An approval response for an approval request, an input response for an input request.
    pub response: ResolveResponse,
}

impl ResolveParams {
    /// The run and the request, which go into the path of the HTTP request, and the body.
    pub fn into_http(self) -> (RunId, RequestId, ResolveBody) {
        (
            self.run,
            self.request,
            ResolveBody {
                response: self.response,
            },
        )
    }
}

/// HTTP request body of `resolve` (specification section 11.4): its params without `run` and
/// `request`, which are in the path.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolveBody {
    /// An approval response for an approval request, an input response for an input request.
    pub response: ResolveResponse,
}

impl ResolveBody {
    /// The params of the operation on `request` of `run`.
    pub fn into_params(self, run: RunId, request: RequestId) -> ResolveParams {
        ResolveParams {
            run,
            request,
            response: self.response,
        }
    }
}

/// `result` of `resolve`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolveResult {
    /// The run.
    pub run: RunId,
    /// The request that was resolved.
    pub request: RequestId,
    /// The state of the run.
    pub status: RunStatus,
    /// Sequence number of the run's last durable event.
    #[serde(deserialize_with = "int")]
    pub seq: u64,
}

/// `params` of `cancel`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CancelParams {
    /// The run.
    pub run: RunId,
    /// Why, for people. Reported in `run.cancelled`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl CancelParams {
    /// The run, which goes into the path of the HTTP request, and the body.
    pub fn into_http(self) -> (RunId, CancelBody) {
        (
            self.run,
            CancelBody {
                reason: self.reason,
            },
        )
    }
}

/// HTTP request body of `cancel` (specification section 11.4): its params without `run`, which
/// is in the path. An empty request body means `{}`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CancelBody {
    /// Why, for people. Reported in `run.cancelled`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl CancelBody {
    /// The params of the operation on `run`.
    pub fn into_params(self, run: RunId) -> CancelParams {
        CancelParams {
            run,
            reason: self.reason,
        }
    }
}

/// `params` of `resume`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResumeParams {
    /// The run.
    pub run: RunId,
}

/// `params` of `result`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResultParams {
    /// The run.
    pub run: RunId,
    /// How long to wait for the run to leave `running`. Absent means 0.
    #[serde(
        default,
        deserialize_with = "opt_int",
        skip_serializing_if = "Option::is_none"
    )]
    pub wait_ms: Option<u64>,
}

/// `result` of `result`: what a run produced so far, or in the end.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResultResult {
    /// The run.
    pub run: RunId,
    /// The state of the run.
    pub status: RunStatus,
    /// Output of the accepted `finish` action.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub output: Option<Value>,
    /// Diffs of the candidate revision, or of the partial result.
    pub diffs: Vec<DiffRef>,
    /// Evidence bound to that revision.
    pub evidence: Vec<BoundEvidence>,
    /// What the run consumed.
    pub usage: Usage,
    /// Why the run failed. Present exactly when `status` is `failed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorObject>,
    /// Requests that await `resolve`.
    pub pending: Vec<PendingRequest>,
}

/// `params` of `artifact`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactParams {
    /// The run that produced the artifact.
    pub run: RunId,
    /// The artifact (wire member `ref`).
    #[serde(rename = "ref")]
    pub reference: ArtifactId,
    /// First byte to return. Absent means 0.
    #[serde(
        default,
        deserialize_with = "opt_int",
        skip_serializing_if = "Option::is_none"
    )]
    pub offset: Option<u64>,
    /// Maximum number of bytes, at most 1048576. Absent means 65536. 0 returns the descriptor
    /// only.
    #[serde(
        default,
        deserialize_with = "opt_int",
        skip_serializing_if = "Option::is_none"
    )]
    pub limit: Option<u64>,
}

string_enum! {
    /// How the content of an artifact is written in a reply.
    ArtifactEncoding, kind = "artifact encoding" {
        /// `content` is the text itself.
        Utf8 = "utf8",
        /// `content` is RFC 4648 base64 of the bytes.
        Base64 = "base64",
    }
}

/// `result` of `artifact`: a range of the bytes of an artifact.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactResult {
    /// Descriptor of the artifact.
    pub artifact: ArtifactRef,
    /// Offset of the first returned byte.
    #[serde(deserialize_with = "int")]
    pub offset: u64,
    /// Offset of the first byte that was not returned.
    #[serde(deserialize_with = "int")]
    pub next: u64,
    /// True when `next` equals the size of the artifact.
    pub eof: bool,
    /// How `content` is written.
    pub encoding: ArtifactEncoding,
    /// The returned bytes, encoded as `encoding` says.
    pub content: String,
}

/// `hello`: the handshake, the first request on a host connection.
pub type HostHelloRequest = Request<HelloOp, HostHelloParams>;
/// Successful reply to `hello`.
pub type HostHelloReply = Reply<HostHelloResult>;
/// `start`: create a run. The parameters are boxed because the configuration makes them large.
pub type StartRequest = Request<StartOp, Box<StartParams>>;
/// `result` of `start`.
pub type StartResult = RunSnapshot;
/// Successful reply to `start`.
pub type StartReply = Reply<StartResult>;
/// `events`: read durable events after a cursor.
pub type EventsRequest = Request<EventsOp, EventsParams>;
/// Successful reply to `events`.
pub type EventsReply = Reply<EventsResult>;
/// `subscribe`: stream events after a cursor as notifications.
pub type SubscribeRequest = Request<SubscribeOp, SubscribeParams>;
/// Successful reply to `subscribe`.
pub type SubscribeReply = Reply<SubscribeResult>;
/// `unsubscribe`: stop a subscription.
pub type UnsubscribeRequest = Request<UnsubscribeOp, UnsubscribeParams>;
/// `result` of `unsubscribe`: an object without members.
pub type UnsubscribeResult = Empty;
/// Successful reply to `unsubscribe`.
pub type UnsubscribeReply = Reply<UnsubscribeResult>;
/// `signal`: supply a correction or new constraint. Capability `signal`.
pub type SignalRequest = Request<SignalOp, SignalParams>;
/// Successful reply to `signal`.
pub type SignalReply = Reply<SignalResult>;
/// `resolve`: satisfy exactly one pending request.
pub type ResolveRequest = Request<ResolveOp, ResolveParams>;
/// Successful reply to `resolve`.
pub type ResolveReply = Reply<ResolveResult>;
/// `cancel`: stop a run and keep its partial result.
///
/// This is the host operation. The notification of the same name, which the runtime sends to
/// stop a request, is [`CancelNotification`](crate::adapter::CancelNotification).
pub type CancelRequest = Request<CancelOp, CancelParams>;
/// `result` of `cancel`.
pub type CancelResult = RunSnapshot;
/// Successful reply to `cancel`.
pub type CancelReply = Reply<CancelResult>;
/// `resume`: recover a run from the store.
pub type ResumeRequest = Request<ResumeOp, ResumeParams>;
/// `result` of `resume`.
pub type ResumeResult = RunSnapshot;
/// Successful reply to `resume`.
pub type ResumeReply = Reply<ResumeResult>;
/// `result`: read the result of a run.
pub type ResultRequest = Request<ResultOp, ResultParams>;
/// Successful reply to `result`.
pub type ResultReply = Reply<ResultResult>;
/// `artifact`: read part of an artifact.
pub type ArtifactRequest = Request<ArtifactOp, ArtifactParams>;
/// Successful reply to `artifact`.
pub type ArtifactReply = Reply<ArtifactResult>;
/// `provide`: change what the host serves on its connection. Host capability `provide`; pipe
/// only. Revision 1.4.
pub type ProvideRequest = Request<ProvideOp, ProvideParams>;
/// Successful reply to `provide`.
pub type ProvideReply = Reply<ProvideResult>;
/// `put_artifact`: create an artifact during an `invoke` in flight on the host connection.
/// Host capability `artifacts`; pipe only. Revision 1.4.
pub type PutArtifactRequest = Request<PutArtifactOp, PutArtifactParams>;
/// Successful reply to `put_artifact`: the descriptor of the stored artifact.
pub type PutArtifactReply = Reply<ArtifactRef>;

macro_rules! host_requests {
    ($( $(#[$meta:meta])* $variant:ident($request:ty) = $op:literal, )+) => {
        /// Any request a host sends to the runtime.
        ///
        /// It serializes as the request itself and deserializes by the member `op`. An `op`
        /// that is not a host operation is an error; the codec reports it as `unsupported_op`
        /// before a message reaches this type.
        #[derive(Clone, Debug, PartialEq)]
        pub enum HostRequest {
            $( $(#[$meta])* $variant($request), )+
        }

        impl HostRequest {
            /// The `op` of every host operation, in the order of the specification.
            pub const OPS: &'static [&'static str] = &[$( $op, )+];

            /// The member `op`.
            pub fn op(&self) -> &'static str {
                match self {
                    $( HostRequest::$variant(_) => $op, )+
                }
            }

            /// The member `id`.
            pub fn id(&self) -> &MessageId {
                match self {
                    $( HostRequest::$variant(request) => &request.id, )+
                }
            }

            /// Extension members of the request.
            pub fn extensions(&self) -> &Extensions {
                match self {
                    $( HostRequest::$variant(request) => &request.extensions, )+
                }
            }

            fn from_value(value: Value) -> Result<HostRequest, serde_json::Error> {
                let op = match value.get("op") {
                    Some(Value::String(op)) => op.clone(),
                    Some(_) => return Err(serde_json::Error::custom("the member `op` of a request is a string")),
                    None => return Err(serde_json::Error::missing_field("op")),
                };
                match op.as_str() {
                    $( $op => <$request>::deserialize(value).map(HostRequest::$variant), )+
                    other => Err(serde_json::Error::custom(format_args!("unknown host operation {other:?}"))),
                }
            }
        }

        impl Serialize for HostRequest {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                match self {
                    $( HostRequest::$variant(request) => request.serialize(serializer), )+
                }
            }
        }

        $(
            impl From<$request> for HostRequest {
                fn from(request: $request) -> HostRequest {
                    HostRequest::$variant(request)
                }
            }
        )+
    };
}

host_requests! {
    /// `hello`: the handshake.
    Hello(HostHelloRequest) = "hello",
    /// `start`: create a run.
    Start(StartRequest) = "start",
    /// `events`: read durable events after a cursor.
    Events(EventsRequest) = "events",
    /// `subscribe`: stream events after a cursor as notifications.
    Subscribe(SubscribeRequest) = "subscribe",
    /// `unsubscribe`: stop a subscription.
    Unsubscribe(UnsubscribeRequest) = "unsubscribe",
    /// `signal`: supply a correction or new constraint.
    Signal(SignalRequest) = "signal",
    /// `resolve`: satisfy exactly one pending request.
    Resolve(ResolveRequest) = "resolve",
    /// `cancel`: stop a run and keep its partial result.
    Cancel(CancelRequest) = "cancel",
    /// `resume`: recover a run from the store.
    Resume(ResumeRequest) = "resume",
    /// `result`: read the result of a run.
    Result(ResultRequest) = "result",
    /// `artifact`: read part of an artifact.
    Artifact(ArtifactRequest) = "artifact",
    /// `provide`: change what the host serves on its connection. Revision 1.4.
    Provide(ProvideRequest) = "provide",
    /// `put_artifact`: create an artifact during an `invoke` in flight. Revision 1.4.
    PutArtifact(PutArtifactRequest) = "put_artifact",
}

impl<'de> Deserialize<'de> for HostRequest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        HostRequest::from_value(value).map_err(de::Error::custom)
    }
}

/// Delivers one event of a subscription. Never answered.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EventNotification {
    /// Protocol version.
    pub v: Version,
    /// `"event"`.
    pub op: EventOp,
    /// The subscription the event belongs to.
    pub sub: SubscriptionId,
    /// The event.
    pub event: AnyEvent,
    /// Extension members.
    #[serde(flatten)]
    pub extensions: Extensions,
}

impl EventNotification {
    /// The notification that delivers `event` to the subscription `sub`.
    pub fn new(sub: SubscriptionId, event: impl Into<AnyEvent>) -> Self {
        Self {
            v: Version,
            op: EventOp,
            sub,
            event: event.into(),
            extensions: Extensions::new(),
        }
    }
}

/// Last message of a subscription: the run is in a final state and every durable event was
/// delivered. Never answered.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EndNotification {
    /// Protocol version.
    pub v: Version,
    /// `"end"`.
    pub op: EndOp,
    /// The subscription that ends.
    pub sub: SubscriptionId,
    /// Extension members.
    #[serde(flatten)]
    pub extensions: Extensions,
}

impl EndNotification {
    /// The notification that ends the subscription `sub`.
    pub fn new(sub: SubscriptionId) -> Self {
        Self {
            v: Version,
            op: EndOp,
            sub,
            extensions: Extensions::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn http_bodies_are_params_without_the_path() {
        let params: ResolveParams = serde_json::from_value(json!({
            "run": "run_42", "request": "req_8", "response": {"value": {"branch": "main"}}
        }))
        .unwrap();
        let (run, request, body) = params.clone().into_http();
        assert_eq!(
            serde_json::to_value(&body).unwrap(),
            json!({"response": {"value": {"branch": "main"}}})
        );
        assert_eq!(body.into_params(run, request), params);

        let signal = SignalParams {
            run: "run_42".parse().unwrap(),
            input: json!("Also update the changelog."),
        };
        let (run, body) = signal.clone().into_http();
        assert_eq!(
            serde_json::to_value(&body).unwrap(),
            json!({"input": "Also update the changelog."})
        );
        assert_eq!(body.into_params(run), signal);

        let cancel: CancelBody = serde_json::from_value(json!({})).unwrap();
        assert_eq!(cancel, CancelBody::default());
        let params = cancel.into_params("run_42".parse().unwrap());
        assert_eq!(params.reason, None);
        assert_eq!(params.into_http().1, CancelBody::default());

        for (bad, what) in [
            (json!({"run": "run_42", "input": 1}), "signal with run"),
            (json!({}), "signal without input"),
        ] {
            assert!(serde_json::from_value::<SignalBody>(bad).is_err(), "{what}");
        }
        assert!(serde_json::from_value::<ResolveBody>(
            json!({"request": "req_8", "response": {"decision": "allow"}})
        )
        .is_err());
        assert!(serde_json::from_value::<CancelBody>(json!({"run": "run_42"})).is_err());
    }

    #[test]
    fn requests_are_dispatched_by_op() {
        let text = json!({"v": 1, "id": "h7", "op": "resolve", "params": {
            "run": "run_42", "request": "req_8", "response": {"decision": "allow", "identity": "reviewer"}
        }, "x_trace": "t"});
        let request: HostRequest = serde_json::from_value(text.clone()).unwrap();
        assert_eq!(request.op(), "resolve");
        assert_eq!(request.id(), "h7");
        assert_eq!(request.extensions().len(), 1);
        let HostRequest::Resolve(resolve) = &request else {
            panic!("not a resolve request")
        };
        assert!(matches!(
            resolve.params.response,
            ResolveResponse::Approval(_)
        ));
        assert_eq!(serde_json::to_value(&request).unwrap(), text);

        // The same text as the specific type, and as another operation.
        assert!(serde_json::from_value::<ResolveRequest>(text.clone()).is_ok());
        assert!(serde_json::from_value::<CancelRequest>(text).is_err());

        for bad in [
            json!({"v": 1, "id": "h1", "op": "teleport", "params": {}}),
            json!({"v": 1, "id": "h1", "params": {"run": "r"}}),
            json!({"v": 1, "id": "h1", "op": 3, "params": {"run": "r"}}),
            json!({"v": 1, "id": "h1", "op": "resume"}),
            json!({"v": 1, "id": "h1", "op": "resume", "params": {"run": "r"}, "extra": true}),
            json!({"v": 1, "id": "h1", "op": "resume", "params": {"run": "r", "extra": true}}),
        ] {
            assert!(
                serde_json::from_value::<HostRequest>(bad.clone()).is_err(),
                "{bad}"
            );
        }
        assert_eq!(HostRequest::OPS.len(), 13);
    }

    #[test]
    fn provide_and_put_artifact_are_host_requests() {
        // Section 8.15: a registration and a withdrawal in one request; the reply lists what the
        // connection now serves.
        let text = json!({"v": 1, "id": "h7", "op": "provide", "params": {
            "provides": {"tools": [{
                "name": "search", "description": "Search the code.",
                "input_schema": {"type": "object"}, "effects": ["fs.read"], "idempotent": true
            }]},
            "withdraw": {"models": ["fast"]}
        }});
        let request: HostRequest = serde_json::from_value(text.clone()).unwrap();
        let HostRequest::Provide(provide) = &request else {
            panic!("{request:?}")
        };
        let withdraw = provide.params.withdraw.as_ref().unwrap();
        assert_eq!(
            withdraw.models.as_deref(),
            Some(&["fast".parse().unwrap()][..])
        );
        assert_eq!(serde_json::to_value(&request).unwrap(), text);
        // "At least one member" is the schema's rule (`minProperties`), checked when the message is
        // validated; the type itself takes an empty `params`.
        assert!(serde_json::from_value::<HostRequest>(
            json!({"v": 1, "id": "h7", "op": "provide", "params": {}})
        )
        .is_ok_and(|request| matches!(request, HostRequest::Provide(_))));
        let reply = json!({"v": 1, "id": "h7", "result": {"provides": {
            "controllers": [], "tools": ["search"], "models": [], "policies": [],
            "context_builders": [], "observers": []
        }}});
        let reply: ProvideReply = serde_json::from_value(reply).unwrap();
        assert_eq!(reply.result.provides.tools, ["search"]);

        // Section 8.16: one artifact put while a tool call runs, answered with its reference.
        let text = json!({"v": 1, "id": "h8", "op": "put_artifact", "params": {
            "invoke": "i3", "kind": "binary", "content": "AAEC", "encoding": "base64",
            "media_type": "application/octet-stream"
        }});
        let request: HostRequest = serde_json::from_value(text.clone()).unwrap();
        let HostRequest::PutArtifact(put) = &request else {
            panic!("{request:?}")
        };
        assert_eq!(put.params.artifact().encoding(), ArtifactEncoding::Base64);
        assert_eq!(serde_json::to_value(&request).unwrap(), text);
        assert_eq!(request.op(), "put_artifact");
    }

    #[test]
    fn constructors_build_wire_messages() {
        let resume = ResumeRequest::new(
            "h2".parse().unwrap(),
            ResumeParams {
                run: "run_42".parse().unwrap(),
            },
        );
        assert_eq!(
            serde_json::to_value(HostRequest::from(resume)).unwrap(),
            json!({"v": 1, "id": "h2", "op": "resume", "params": {"run": "run_42"}})
        );
        assert_eq!(
            serde_json::to_value(EndNotification::new("sub_1".parse().unwrap())).unwrap(),
            json!({"v": 1, "op": "end", "sub": "sub_1"})
        );
        let reply = UnsubscribeReply::new("h3".parse().unwrap(), Empty {});
        assert_eq!(
            serde_json::to_value(&reply).unwrap(),
            json!({"v": 1, "id": "h3", "result": {}})
        );
        assert_eq!(
            serde_json::to_value(ApprovalResponse::deny()).unwrap(),
            json!({"decision": "deny"})
        );
        assert_eq!(
            serde_json::to_value(InputResponse::new(json!(null))).unwrap(),
            json!({"value": null})
        );
        assert_eq!(
            serde_json::to_value(Task::new(json!("t"))).unwrap(),
            json!({"input": "t"})
        );
    }

    #[test]
    fn responses_and_pending_requests_are_told_apart() {
        let input: ResolveResponse =
            serde_json::from_value(json!({"value": {"decision": "allow"}})).unwrap();
        assert!(matches!(input, ResolveResponse::Input(_)));
        assert!(serde_json::from_value::<ResolveResponse>(
            json!({"decision": "allow", "value": 1})
        )
        .is_err());
        assert!(serde_json::from_value::<ResolveResponse>(json!({})).is_err());

        let text = json!([
            {"kind": "approval", "id": "req_8", "seq": 17, "tool": "apply_patch", "base_hashes": {"a.py": null}},
            {"kind": "input", "id": "req_9", "seq": 18, "prompt": "Which branch?"}
        ]);
        let pending: Vec<PendingRequest> = serde_json::from_value(text.clone()).unwrap();
        assert_eq!(pending[0].id(), "req_8");
        assert_eq!(pending[1].seq(), 18);
        assert_eq!(serde_json::to_value(&pending).unwrap(), text);
        for bad in [
            json!({"kind": "input", "id": "q", "seq": 1, "tool": "t"}),
            json!({"kind": "approval", "id": "q", "seq": 1, "tool": "t", "prompt": "p"}),
            json!({"kind": "other", "id": "q", "seq": 1}),
            json!({"id": "q", "seq": 1, "prompt": "p"}),
        ] {
            assert!(
                serde_json::from_value::<PendingRequest>(bad.clone()).is_err(),
                "{bad}"
            );
        }
    }
}
