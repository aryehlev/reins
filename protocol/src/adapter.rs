//! Contract 3, runtime and adapter: the worker handshake, `invoke`, its reply and stream items,
//! and `cancel` (`schema/adapter.schema.json`, specification section 7).

use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::common::{
    AdapterCapability, ArtifactPut, ArtifactRef, Capabilities, EffectClasses, Evidence, Handles,
    NamedItem, Paths, PeerInfo, PolicyDecisionKind, ProtocolRange, ProvidedController,
    ProvidedModel, PutKind, ToolSpec,
};
use crate::controller::DecideRequest;
use crate::envelope::{Extensions, Reply, Request, Version};
use crate::events::{AnyEvent, ContextItem};
use crate::host::{ArtifactEncoding, ArtifactOp, ArtifactResult};
use crate::ident::{
    ArtifactId, CallId, Digest, EffectId, LeaseId, MessageId, Name, RevisionId, RunId, WorkspaceId,
};
use crate::serde_util::{int, opt_int, string_constant};

string_constant! {
    /// The `op` of a handshake request: `"hello"`.
    HelloOp = "hello"
}

string_constant! {
    /// The `op` of an invoke request: `"invoke"`.
    InvokeOp = "invoke"
}

string_constant! {
    /// The `op` of a cancel notification: `"cancel"`.
    CancelOp = "cancel"
}

string_constant! {
    /// The `op` of a request that creates an artifact during a call in flight: `"put_artifact"`
    /// (sections 7.10 and 8.16, revision 1.4).
    PutArtifactOp = "put_artifact"
}

/// What a worker serves. Each member is optional; an absent member means none.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerProvides {
    /// Controllers, invoked with `decide`. An item's `capabilities` requires the worker
    /// capability `provide` (revision 1.4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controllers: Option<Vec<ProvidedController>>,
    /// Tools, invoked as `tool:<name>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<ToolSpec>>,
    /// Model providers, invoked as `model:<name>`. An item's `features` requires the worker
    /// capability `provide` (revision 1.4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models: Option<Vec<ProvidedModel>>,
    /// Policies, invoked as `policy:<name>` (revision 1.4). A `hello` result or an announcement
    /// lists them only together with the worker capability `policies`
    /// ([`WorkerCapability::Policies`](crate::capability::WorkerCapability::Policies)); the schema
    /// checks that, this type does not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policies: Option<Vec<NamedItem>>,
    /// Context builders, invoked as `context:<name>` (section 7.9, revision 1.4). Listed only
    /// together with the worker capability `provide`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_builders: Option<Vec<NamedItem>>,
    /// Observers, invoked as `observer:<name>` (section 7.9, revision 1.4). Listed only
    /// together with the worker capability `provide`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observers: Option<Vec<NamedItem>>,
}

impl WorkerProvides {
    /// What is left of these provides when the worker capability `provide` was not negotiated
    /// (sections 3.2 and 7.2): the controllers without `capabilities`, the models without
    /// `features`, and no context builders or observers. The schema refuses those members
    /// without the capability in a `hello` result or an announcement; a runtime that reads
    /// provides some other way uses this to ignore them.
    #[must_use]
    pub fn without_provide(mut self) -> Self {
        for controller in self.controllers.iter_mut().flatten() {
            controller.capabilities = None;
        }
        for model in self.models.iter_mut().flatten() {
            model.features = None;
        }
        self.context_builders = None;
        self.observers = None;
        self
    }

    /// Whether these provides use a member that needs the worker capability `provide`.
    pub fn uses_provide(&self) -> bool {
        self.controllers
            .iter()
            .flatten()
            .any(|controller| controller.capabilities.is_some())
            || self
                .models
                .iter()
                .flatten()
                .any(|model| model.features.is_some())
            || self.context_builders.is_some()
            || self.observers.is_some()
    }
}

/// Handshake, the first message the runtime sends to a worker.
///
/// Unlike host operations, the members are at the top level of the message.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkerHelloRequest {
    /// Protocol version: the lowest version the runtime speaks.
    pub v: Version,
    /// `"hello"`.
    pub op: HelloOp,
    /// Identifier of the request.
    pub id: MessageId,
    /// Versions the runtime speaks.
    pub protocol: ProtocolRange,
    /// The runtime, for diagnostics.
    pub runtime: PeerInfo,
    /// Protocol capabilities the runtime supports.
    pub capabilities: Capabilities,
    /// Extension members.
    #[serde(flatten)]
    pub extensions: Extensions,
}

impl WorkerHelloRequest {
    /// A handshake request.
    pub fn new(
        id: MessageId,
        protocol: ProtocolRange,
        runtime: PeerInfo,
        capabilities: Capabilities,
    ) -> Self {
        Self {
            v: Version,
            op: HelloOp,
            id,
            protocol,
            runtime,
            capabilities,
            extensions: Extensions::new(),
        }
    }
}

/// `result` of a worker's answer to the handshake.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerHelloResult {
    /// Version chosen from the offered range.
    #[serde(deserialize_with = "int")]
    pub protocol: u32,
    /// The worker, for diagnostics.
    pub worker: PeerInfo,
    /// Protocol capabilities the worker supports.
    pub capabilities: Capabilities,
    /// What the worker serves.
    pub provides: WorkerProvides,
}

/// A worker's answer to the handshake.
pub type WorkerHelloReply = Reply<WorkerHelloResult>;

/// Invoke a named adapter capability.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InvokeRequest {
    /// Protocol version.
    pub v: Version,
    /// `"invoke"`.
    pub op: InvokeOp,
    /// Call ID, unique per attempt.
    pub id: CallId,
    /// What to invoke, for example `tool:parity`.
    pub capability: AdapterCapability,
    /// The run the call belongs to.
    pub run: RunId,
    /// Arguments. For tools they were validated against `input_schema`. For a policy they are a
    /// [`PolicyQuery`].
    pub args: Map<String, Value>,
    /// Milliseconds the receiver has to send the final reply, measured by the runtime from the
    /// moment it writes the request.
    #[serde(deserialize_with = "int")]
    pub deadline_ms: u64,
    /// Effect this call executes. It is the same in every attempt of that effect, so a tool can
    /// use it as a deduplication key. Absent for a policy query.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect: Option<EffectId>,
    /// Scoped resource handles of the call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handles: Option<Handles>,
    /// Static configuration of the adapter taken from the run configuration. For a model adapter
    /// it is a [`ModelCallOptions`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Map<String, Value>>,
    /// Extension members.
    #[serde(flatten)]
    pub extensions: Extensions,
}

impl InvokeRequest {
    /// An invoke request without effect, handles or options.
    pub fn new(
        id: CallId,
        capability: AdapterCapability,
        run: RunId,
        args: Map<String, Value>,
        deadline_ms: u64,
    ) -> Self {
        Self {
            v: Version,
            op: InvokeOp,
            id,
            capability,
            run,
            args,
            deadline_ms,
            effect: None,
            handles: None,
            options: None,
            extensions: Extensions::new(),
        }
    }
}

/// Successful final reply to an `invoke`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InvokeReply {
    /// Protocol version.
    pub v: Version,
    /// The call ID.
    pub id: CallId,
    /// Result. Required: a call with nothing to return sends `null`. For tools it is validated
    /// against `output_schema`.
    pub value: Value,
    /// Observations of the call. The engine binds them; a tool cannot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<Vec<Evidence>>,
    /// Extension members.
    #[serde(flatten)]
    pub extensions: Extensions,
}

impl InvokeReply {
    /// The reply to the call `id`, without evidence.
    pub fn new(id: CallId, value: Value) -> Self {
        Self {
            v: Version,
            id,
            value,
            evidence: None,
            extensions: Extensions::new(),
        }
    }
}

/// Stream item: partial output of an `invoke` that is still running.
///
/// Deltas are progress for the host only. The final reply contains the complete result.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InvokeDelta {
    /// Protocol version.
    pub v: Version,
    /// The call ID.
    pub id: CallId,
    /// Increment. Model adapters with canonical shapes send a
    /// [`ChatDelta`](crate::model::ChatDelta).
    pub delta: Value,
    /// Extension members.
    #[serde(flatten)]
    pub extensions: Extensions,
}

impl InvokeDelta {
    /// A stream item of the call `id`.
    pub fn new(id: CallId, delta: Value) -> Self {
        Self {
            v: Version,
            id,
            delta,
            extensions: Extensions::new(),
        }
    }
}

/// Tells the receiver to stop working on a request that is in flight. Never answered.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CancelNotification {
    /// Protocol version.
    pub v: Version,
    /// `"cancel"`.
    pub op: CancelOp,
    /// The `id` of the request to stop.
    pub id: MessageId,
    /// Extension members.
    #[serde(flatten)]
    pub extensions: Extensions,
}

impl CancelNotification {
    /// The notification that stops the request `id`.
    pub fn new(id: MessageId) -> Self {
        Self {
            v: Version,
            op: CancelOp,
            id,
            extensions: Extensions::new(),
        }
    }
}

/// `options` of an `invoke` that targets `model:<provider>`. Credentials are never part of it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelCallOptions {
    /// Model role the controller named.
    pub role: Name,
    /// Provider's model identifier from the run configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Provider options from the run configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Map<String, Value>>,
}

/// `args` of an `invoke` that targets `policy:<name>`: the effect to decide on.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyQuery {
    /// The effect the decision is for.
    pub effect: EffectId,
    /// The tool the action names.
    pub tool: Name,
    /// Exact arguments of the tool action.
    pub args: Map<String, Value>,
    /// Digest of the RFC 8785 canonical form of `args`.
    pub args_hash: Digest,
    /// Declared effects of the tool.
    pub effects: EffectClasses,
    /// Workspace the action runs on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<WorkspaceId>,
    /// Revision of that workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_revision: Option<RevisionId>,
    /// Paths the call touches, when the tool can tell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paths: Option<Paths>,
    /// Diff the call would apply, when it is a patch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch_ref: Option<ArtifactId>,
}

/// `value` of a reply from `policy:<name>`. A policy decides; it cannot widen the grants of the
/// run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyDecision {
    /// The decision.
    pub decision: PolicyDecisionKind,
    /// Why, for people. Reported in `policy.decided`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// With `defer`: milliseconds after which the approval request expires.
    #[serde(
        default,
        deserialize_with = "opt_int",
        skip_serializing_if = "Option::is_none"
    )]
    pub deadline_ms: Option<u64>,
}

/// `args` of an `invoke` that targets `context:<name>` (section 7.9): the model action to
/// assemble the context for. Revision 1.4.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextArgs {
    /// The model role of the action.
    pub role: Name,
    /// The model action's `args`, usually a [`ChatRequest`](crate::model::ChatRequest).
    pub args: Map<String, Value>,
    /// `config.context.max_tokens`, when present.
    #[serde(
        default,
        deserialize_with = "opt_int",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_tokens: Option<u64>,
    /// `config.context.max_bytes`, when present.
    #[serde(
        default,
        deserialize_with = "opt_int",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_bytes: Option<u64>,
}

/// `value` of the reply to an `invoke` of `context:<name>` (section 7.9). Revision 1.4.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextValue {
    /// The assembled `args` of the model call. A chat request stays a chat request.
    pub args: Map<String, Value>,
    /// What the builder put into the context, as `context.assembled` reports it.
    pub items: Vec<ContextItem>,
    /// Estimated size of the assembled context in tokens.
    #[serde(
        default,
        deserialize_with = "opt_int",
        skip_serializing_if = "Option::is_none"
    )]
    pub tokens: Option<u64>,
}

/// `args` of an `invoke` that targets `observer:<name>` (section 7.9): a batch of committed,
/// redacted events of one run. Revision 1.4.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObserverArgs {
    /// Events of the run of the `invoke`, oldest first. At least one.
    pub events: Vec<AnyEvent>,
    /// Events of the run dropped since the previous batch because the queue was full. Absent
    /// means none; never 0.
    #[serde(
        default,
        deserialize_with = "opt_int",
        skip_serializing_if = "Option::is_none"
    )]
    pub dropped: Option<u64>,
}

/// `params` of the worker request `artifact` (section 7.10): a range of an artifact of the call
/// in flight. Revision 1.4.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerArtifactParams {
    /// The `id` of the `invoke` or `decide` request in flight on this connection that the read
    /// belongs to.
    pub invoke: MessageId,
    /// The artifact (wire member `ref`).
    #[serde(rename = "ref")]
    pub reference: ArtifactId,
    /// The run of the artifact: the run of the request, or a descendant. Absent means the run
    /// of the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<RunId>,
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

/// `params` of `put_artifact` (sections 7.10 and 8.16): an [`ArtifactPut`] and the request in
/// flight it belongs to. Revision 1.4.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PutArtifactParams {
    /// The `id` of the `invoke` in flight that creates the artifact: on a worker connection the
    /// `id` of the request, on the host connection the host-connection invoke id.
    pub invoke: MessageId,
    /// What the artifact holds. Never `diff`.
    pub kind: PutKind,
    /// The content, encoded as `encoding` says.
    pub content: String,
    /// How `content` is written. Absent means `utf8`; `binary` requires `base64`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoding: Option<ArtifactEncoding>,
    /// Media type of the content, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_type: Option<String>,
}

impl PutArtifactParams {
    /// The params that put `artifact` during the request `invoke`.
    pub fn new(invoke: MessageId, artifact: ArtifactPut) -> Self {
        Self {
            invoke,
            kind: artifact.kind,
            content: artifact.content,
            encoding: artifact.encoding,
            media_type: artifact.media_type,
        }
    }

    /// The artifact to create, without the request it belongs to.
    pub fn artifact(&self) -> ArtifactPut {
        ArtifactPut {
            kind: self.kind,
            content: self.content.clone(),
            encoding: self.encoding,
            media_type: self.media_type.clone(),
        }
    }
}

/// A worker reads part of an artifact of a call in flight (section 7.10). Worker capability
/// `artifacts`. Revision 1.4.
pub type WorkerArtifactRequest = Request<ArtifactOp, WorkerArtifactParams>;
/// Successful reply to a worker's `artifact`.
pub type WorkerArtifactReply = Reply<ArtifactResult>;
/// A worker creates an artifact during a tool call in flight (section 7.10). Worker capability
/// `artifacts`. Revision 1.4.
pub type WorkerPutArtifactRequest = Request<PutArtifactOp, PutArtifactParams>;
/// Successful reply to a worker's `put_artifact`: the descriptor of the stored artifact.
pub type WorkerPutArtifactReply = Reply<ArtifactRef>;

/// Body of the remote-worker step `announce` (specification section 11.6): what a worker's
/// `hello` result contains, with `protocol` as the range of versions the worker speaks.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerAnnouncement {
    /// Versions the worker speaks.
    pub protocol: ProtocolRange,
    /// The worker, for diagnostics.
    pub worker: PeerInfo,
    /// Protocol capabilities the worker supports.
    pub capabilities: Capabilities,
    /// What the worker serves.
    pub provides: WorkerProvides,
}

/// Body of the remote-worker step `lease` (specification section 11.6).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeaseParams {
    /// How long to wait for a request when none is available. Absent means 0. The runtime may
    /// cap it, at no less than 30 000.
    #[serde(
        default,
        deserialize_with = "opt_int",
        skip_serializing_if = "Option::is_none"
    )]
    pub wait_ms: Option<u64>,
}

/// The request of a [`Lease`]: a complete `decide` or `invoke` message, as it would be written to
/// a worker's pipe. It always carries `op`, which tells the two apart.
#[derive(Clone, Debug, PartialEq)]
pub enum LeasedRequest {
    /// A request for one decision of a controller the worker provides.
    Decide(DecideRequest),
    /// A call of a tool or model the worker provides.
    Invoke(InvokeRequest),
}

impl LeasedRequest {
    /// The `id` of the request, which the reply copies.
    pub fn id(&self) -> &MessageId {
        match self {
            LeasedRequest::Decide(request) => &request.id,
            LeasedRequest::Invoke(request) => &request.id,
        }
    }

    /// The run the request belongs to.
    pub fn run(&self) -> &RunId {
        match self {
            LeasedRequest::Decide(request) => &request.run,
            LeasedRequest::Invoke(request) => &request.run,
        }
    }
}

impl From<DecideRequest> for LeasedRequest {
    fn from(request: DecideRequest) -> Self {
        LeasedRequest::Decide(request)
    }
}

impl From<InvokeRequest> for LeasedRequest {
    fn from(request: InvokeRequest) -> Self {
        LeasedRequest::Invoke(request)
    }
}

impl Serialize for LeasedRequest {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            LeasedRequest::Decide(request) => request.serialize(serializer),
            LeasedRequest::Invoke(request) => request.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for LeasedRequest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        match value.get("op").map(|op| op.as_str()) {
            Some(Some("decide")) => DecideRequest::deserialize(value)
                .map(LeasedRequest::Decide)
                .map_err(de::Error::custom),
            Some(Some("invoke")) => InvokeRequest::deserialize(value)
                .map(LeasedRequest::Invoke)
                .map_err(de::Error::custom),
            Some(Some(other)) => Err(de::Error::custom(format_args!(
                "a leased request is a `decide` or an `invoke` request, not `{other}`"
            ))),
            Some(None) => Err(de::Error::custom(
                "`op` of a leased request is not a string",
            )),
            None => Err(de::Error::missing_field("op")),
        }
    }
}

/// Response of the remote-worker step `lease` when there is work (specification section 11.6).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lease {
    /// The lease: the right to answer `request` until it expires.
    pub lease: LeaseId,
    /// Milliseconds from the response until the lease expires unless it is renewed.
    #[serde(deserialize_with = "int")]
    pub expires_in_ms: u64,
    /// The leased request.
    pub request: LeasedRequest,
}

/// Response of the remote-worker step `renew` (specification section 11.6).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeaseRenewal {
    /// Milliseconds from the response until the lease expires unless it is renewed again.
    #[serde(deserialize_with = "int")]
    pub expires_in_ms: u64,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::common::{ArtifactKind, ChatFeature, ChatFeatureSet};

    #[test]
    fn constructors_build_wire_messages() {
        let request = InvokeRequest::new(
            "call_7".parse().unwrap(),
            "tool:parity".parse().unwrap(),
            "run_1".parse().unwrap(),
            Map::new(),
            30_000,
        );
        assert_eq!(
            serde_json::to_value(&request).unwrap(),
            json!({"v": 1, "op": "invoke", "id": "call_7", "capability": "tool:parity", "run": "run_1", "args": {}, "deadline_ms": 30000})
        );
        assert_eq!(
            serde_json::to_value(InvokeReply::new("call_7".parse().unwrap(), Value::Null)).unwrap(),
            json!({"v": 1, "id": "call_7", "value": null})
        );
        assert_eq!(
            serde_json::to_value(InvokeDelta::new(
                "call_7".parse().unwrap(),
                json!({"text": "Hi"})
            ))
            .unwrap(),
            json!({"v": 1, "id": "call_7", "delta": {"text": "Hi"}})
        );
        assert_eq!(
            serde_json::to_value(CancelNotification::new("call_7".parse().unwrap())).unwrap(),
            json!({"v": 1, "op": "cancel", "id": "call_7"})
        );
        let hello = WorkerHelloRequest::new(
            "hello".parse().unwrap(),
            ProtocolRange::SUPPORTED,
            PeerInfo::new("reins", "0.1.0"),
            vec!["model".parse().unwrap()],
        );
        assert_eq!(
            serde_json::to_value(&hello).unwrap(),
            json!({"v": 1, "op": "hello", "id": "hello", "protocol": {"min": 1, "max": 1}, "runtime": {"name": "reins", "version": "0.1.0"}, "capabilities": ["model"]})
        );
    }

    #[test]
    fn members_of_provide_are_dropped_without_the_capability() {
        let provides: WorkerProvides = serde_json::from_value(json!({
            "controllers": [{"name": "script", "capabilities": ["input", "run_info"]}, {"name": "plan"}],
            "models": [{"name": "vision", "features": ["image", "structured"]}],
            "policies": [{"name": "allow"}],
            "context_builders": [{"name": "repo"}],
            "observers": [{"name": "audit"}]
        }))
        .unwrap();
        assert!(provides.uses_provide());
        assert_eq!(
            provides.models.as_ref().unwrap()[0].feature_set(),
            ChatFeatureSet::empty()
                .with(ChatFeature::Image)
                .with(ChatFeature::Structured)
        );
        let plain = provides.without_provide();
        assert!(!plain.uses_provide());
        assert_eq!(
            serde_json::to_value(&plain).unwrap(),
            json!({
                "controllers": [{"name": "script"}, {"name": "plan"}],
                "models": [{"name": "vision"}],
                "policies": [{"name": "allow"}]
            })
        );
        // A model without `features` has none.
        assert!(plain.models.unwrap()[0].feature_set().is_empty());
    }

    #[test]
    fn served_extensions_and_artifact_requests() {
        let args: ContextArgs = serde_json::from_value(
            json!({"role": "coder", "args": {"focus": "src/"}, "max_tokens": 2000}),
        )
        .unwrap();
        assert_eq!(args.max_bytes, None);
        let value: ContextValue = serde_json::from_value(json!({
            "args": {"focus": "src/"},
            "items": [{"source": "file", "ref": "src/lib.rs", "bytes": 480, "tokens": 120, "selected": true}]
        }))
        .unwrap();
        assert_eq!(value.items.len(), 1);
        let observed: ObserverArgs =
            serde_json::from_value(json!({"events": [], "dropped": 3})).unwrap();
        assert_eq!(observed.dropped, Some(3));

        let put = PutArtifactParams::new(
            "call_3".parse().unwrap(),
            ArtifactPut {
                kind: PutKind::Log,
                content: "line\n".into(),
                encoding: None,
                media_type: None,
            },
        );
        assert_eq!(
            serde_json::to_value(&put).unwrap(),
            json!({"invoke": "call_3", "kind": "log", "content": "line\n"})
        );
        assert_eq!(put.artifact().kind.artifact_kind(), ArtifactKind::Log);
        let read: WorkerArtifactRequest = serde_json::from_value(json!({
            "v": 1, "id": "w1", "op": "artifact",
            "params": {"invoke": "call_3", "ref": "log_0a1b2c3d4e5f6071", "offset": 0, "limit": 4096}
        }))
        .unwrap();
        assert_eq!(read.params.reference.as_str(), "log_0a1b2c3d4e5f6071");
        // The op names the request: an artifact read is not a put.
        assert!(serde_json::from_value::<WorkerPutArtifactRequest>(json!({
            "v": 1, "id": "w1", "op": "artifact",
            "params": {"invoke": "call_3", "kind": "log", "content": ""}
        }))
        .is_err());
    }

    #[test]
    fn leases_carry_a_decide_or_an_invoke_request() {
        let invoke = json!({"v": 1, "op": "invoke", "id": "call_9", "capability": "tool:ci.run", "run": "run_42", "args": {}, "deadline_ms": 1000});
        let lease: Lease = serde_json::from_value(
            json!({"lease": "lease_1", "expires_in_ms": 30000, "request": invoke}),
        )
        .unwrap();
        assert!(matches!(lease.request, LeasedRequest::Invoke(_)));
        assert_eq!(lease.request.id().as_str(), "call_9");
        assert_eq!(lease.request.run().as_str(), "run_42");
        assert_eq!(serde_json::to_value(&lease).unwrap()["request"], invoke);

        let decide = json!({"v": 1, "op": "decide", "id": "run_42/0", "run": "run_42", "input": null, "state": {}, "event": {"type": "start"}});
        let request: LeasedRequest = serde_json::from_value(decide.clone()).unwrap();
        assert!(matches!(request, LeasedRequest::Decide(_)));
        assert_eq!(serde_json::to_value(&request).unwrap(), decide);

        let mut without_op = decide.clone();
        without_op.as_object_mut().unwrap().remove("op");
        for bad in [
            without_op,
            json!({"v": 1, "op": "cancel", "id": "call_9"}),
            json!({"v": 1, "op": 7, "id": "call_9"}),
            json!({"v": 1, "op": "invoke", "id": "call_9"}),
            json!("invoke"),
        ] {
            assert!(
                serde_json::from_value::<LeasedRequest>(bad.clone()).is_err(),
                "{bad}"
            );
        }
        assert!(serde_json::from_value::<Lease>(
            json!({"lease": "lease_1", "expires_in_ms": 30000, "request": decide, "worker": "w"})
        )
        .is_err());

        let renewal: LeaseRenewal =
            serde_json::from_value(json!({"expires_in_ms": 30000.0})).unwrap();
        assert_eq!(renewal.expires_in_ms, 30_000);
        assert_eq!(
            serde_json::from_value::<LeaseParams>(json!({})).unwrap(),
            LeaseParams::default()
        );
        assert!(serde_json::from_value::<LeaseParams>(json!({"wait_ms": -1})).is_err());
    }

    #[test]
    fn the_op_is_fixed_and_value_is_required() {
        let wrong_op = json!({"v": 1, "op": "decide", "id": "c", "capability": "tool:t", "run": "r", "args": {}, "deadline_ms": 1});
        assert!(serde_json::from_value::<InvokeRequest>(wrong_op).is_err());
        assert!(serde_json::from_value::<InvokeReply>(json!({"v": 1, "id": "c"})).is_err());
        assert!(
            serde_json::from_value::<InvokeReply>(json!({"v": 1, "id": "c", "value": null}))
                .is_ok()
        );
        assert!(serde_json::from_value::<InvokeReply>(
            json!({"v": 1, "id": "c", "value": 1, "delta": 2})
        )
        .is_err());
        assert!(serde_json::from_value::<CancelNotification>(
            json!({"v": 1, "op": "cancel", "id": "c", "params": {}})
        )
        .is_err());
    }
}
