//! Contract 3, runtime and adapter: the worker handshake, `invoke`, its reply and stream items,
//! and `cancel` (`schema/adapter.schema.json`, specification section 7).

use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::common::{
    AdapterCapability, Capabilities, EffectClasses, Evidence, Handles, NamedItem, Paths, PeerInfo,
    PolicyDecisionKind, ProtocolRange, ToolSpec,
};
use crate::controller::DecideRequest;
use crate::envelope::{Extensions, Reply, Version};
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

/// What a worker serves. Each member is optional; an absent member means none.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerProvides {
    /// Controllers, invoked with `decide`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controllers: Option<Vec<NamedItem>>,
    /// Tools, invoked as `tool:<name>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<ToolSpec>>,
    /// Model providers, invoked as `model:<name>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models: Option<Vec<NamedItem>>,
    /// Policies, invoked as `policy:<name>` (revision 1.4). A `hello` result or an announcement
    /// lists them only together with the worker capability `policies`
    /// ([`WorkerCapability::Policies`](crate::capability::WorkerCapability::Policies)); the schema
    /// checks that, this type does not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policies: Option<Vec<NamedItem>>,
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
