//! Controllers, tools, model providers and policies served on another connection: by the host
//! (section 8.12) or by a worker process (section 7). Each implements the core trait by sending
//! `decide` or `invoke` requests and checking the replies as sections 6.5 and 7.4 require.
//!
//! Deadlines and cancellation are the engine's: it gives every call a token of its own, which it
//! cancels with a [`StopReason`](reins_core::call::StopReason) when it stops waiting (the
//! deadline, or a cancellation of the run). Each of these extensions stops waiting as soon as the
//! token fires and drops its request, which closes it: a pipe sends the receiver a `cancel`
//! notification (see [`peer`](crate::peer)), and a lease is closed with the token's reason (see
//! [`lease`](crate::lease)). A `decide` request carries the time the engine waits when the run
//! negotiated `deadline` (section 6.1), and a policy query always carries it (section 7.8).

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use reins_core::artifacts::{collect_refs, Artifacts};
use reins_core::call::{CancelToken, DeltaSink, ProgressSink};
use reins_core::context::{AssembledContext, ContextBuilder, ContextRequest};
use reins_core::controller::{Controller, DecideCall, Decision};
use reins_core::error::errors;
use reins_core::model::{ModelCall, ModelOutput, ModelProvider};
use reins_core::policy::Policy;
use reins_core::tool::{Reconciliation, Tool, ToolCall, ToolOutput};
use reins_protocol::adapter::{
    ContextArgs, ContextValue, InvokeReply, InvokeRequest, ModelCallOptions, PolicyDecision,
    PolicyQuery,
};
use reins_protocol::capability::CapabilitySet;
use reins_protocol::common::{
    AdapterCapability, AdapterKind, ChatFeatureSet, EffectClass, Handles, IsolationLevel,
    PolicyDecisionKind, ToolSpec, WorkspaceHandle,
};
use reins_protocol::controller::DecideReply;
use reins_protocol::ident::{EffectId, Name, RunId};
use reins_protocol::schema::{self, Definition};
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::{Map, Value};

use crate::log::Log;
use crate::peer::{error_of, payload, Outcome, Peer};

/// What to do with a request whose connection ended while it was in flight.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Resend {
    /// Send it again on a new connection (a `decide`, a model call, an idempotent tool).
    Yes,
    /// Never send it again; the outcome is unknown (a tool that is not idempotent).
    Unknown,
    /// Never send it again (a policy query, anything on the host connection).
    No,
}

/// One request to send.
pub(crate) struct Request {
    /// Its `id`, also the `id` member of `message`.
    pub id: String,
    /// Whether it is a `decide` request.
    pub decide: bool,
    /// The complete message.
    pub message: Value,
    /// Where the stream items of an `invoke` go.
    pub deltas: Option<DeltaSink>,
    /// What to do when the connection ends while it is in flight.
    pub resend: Resend,
    /// The call's token: cancelled, with the reason, when the engine stops waiting. A lease
    /// registry reads the reason from it when it closes the request (section 11.6).
    pub cancel: Option<CancelToken>,
    /// What the receiver may read and create while the request is in flight, through the
    /// requests `artifact` and `put_artifact` or the lease steps `artifact_read` and
    /// `artifact_put` (section 7.10, revision 1.4): the handle of a tool call (reads and puts)
    /// or of a decide request (reads only), scoped to the references the request names. `None`
    /// for every other request, which then allows neither.
    pub artifacts: Option<Artifacts>,
}

/// A connection that serves extensions: the host's or a worker's.
#[async_trait]
pub(crate) trait Channel: Send + Sync {
    /// Who serves, for messages.
    fn label(&self) -> String;

    /// The request `id` of the `invoke` that executes call `call` of `run`.
    fn invoke_id(&self, run: &RunId, call: &str) -> String;

    /// The request `id` of a policy query about `effect`.
    fn policy_id(&self, effect: &EffectId) -> String;

    /// The request `id` of an `invoke` of a context builder or an observer (section 7.9,
    /// revision 1.4), from `base`, which the caller made unique within the process. A
    /// connection that carries the requests of several runs keeps it unique on the connection.
    fn extension_id(&self, base: String) -> String {
        base
    }

    /// Send the request and wait for its reply message. Dropping the future closes the request.
    async fn call(&self, request: Request) -> Result<Value, ErrorObject>;

    /// What happened to the `invoke` `id` of `run`, a call of a tool that is not idempotent
    /// whose run was interrupted (section 10.3). Version 1 has no reconcile message for worker
    /// tools, so it is unknown unless the channel knows the request was never sent. `cancel` is
    /// the reconciliation's token: cancelled, with the reason, when the engine stops waiting, at
    /// the latest `deadline_ms` after the reconciliation began.
    async fn reconcile(
        &self,
        _run: &RunId,
        _id: &str,
        _cancel: &CancelToken,
        _deadline_ms: u64,
    ) -> Reconciliation {
        Reconciliation::Unknown
    }
}

/// Examine a reply as section 6.5 (`decide`, with the capability set it is checked against) or
/// section 7.4 (`invoke`) require, after the steps of section 2.7 that the framing does. An
/// error reply is a valid reply when it is a valid `ErrorReply`: the request then fails with
/// the error it carries, which is the sender's, not a fault of the message.
pub(crate) fn examine_reply(
    decide: Option<CapabilitySet>,
    reply: &Value,
) -> Result<(), ErrorObject> {
    if reply.get("error").is_some() {
        return Definition::ERROR_REPLY
            .validate(reply)
            .map_err(|issues| schema::invalid_message(&issues));
    }
    match decide {
        // In the order of section 2.7: the action and the capabilities, then the schema.
        Some(capabilities) => {
            capabilities.check_decide_reply_value(reply)?;
            Definition::DECIDE_REPLY
                .validate(reply)
                .map_err(|issues| schema::invalid_message(&issues))
        }
        None => Definition::INVOKE_REPLY
            .validate(reply)
            .map_err(|issues| schema::invalid_message(&issues)),
    }
}

/// The host connection as a [`Channel`]. Identifiers of the runtime's requests to the host are
/// scoped to the connection, which carries the requests of every run: an `invoke` is
/// `<run>/<call>`, a policy query `<effect>/policy`, a `decide` keeps its `<run>/<revision>`.
pub(crate) struct HostChannel {
    pub(crate) peer: Arc<Peer>,
}

#[async_trait]
impl Channel for HostChannel {
    fn label(&self) -> String {
        self.peer.label().to_owned()
    }

    fn invoke_id(&self, run: &RunId, call: &str) -> String {
        self.peer.unique_id(&format!("{run}/{call}"))
    }

    fn policy_id(&self, effect: &EffectId) -> String {
        self.peer.unique_id(&format!("{effect}/policy"))
    }

    fn extension_id(&self, base: String) -> String {
        self.peer.unique_id(&base)
    }

    async fn call(&self, request: Request) -> Result<Value, ErrorObject> {
        let call = match self.peer.request(
            &request.id,
            request.decide,
            &request.message,
            request.deltas,
            request.artifacts,
        ) {
            Ok(call) => call,
            Err(Outcome::Failed(error) | Outcome::Gone(error)) => return Err(error),
            Err(Outcome::Reply(_)) => unreachable!("a request that was not sent has no reply"),
        };
        match call.outcome().await {
            Outcome::Reply(reply) => Ok(reply),
            Outcome::Failed(error) | Outcome::Gone(error) => Err(error),
        }
    }
}

fn internal(message: impl Into<String>) -> ErrorObject {
    ErrorObject::new(ErrorCode::Internal, message)
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

/// Whether the connection still provides the item a request is formed for (section 8.15,
/// revision 1.4). A run keeps what it resolved on the host connection, but every request the
/// runtime forms for it first checks that the host has not withdrawn the item since; a withdrawn
/// item is missing for the run, and no request is sent.
#[derive(Clone)]
pub(crate) struct Presence(Arc<dyn Fn() -> bool + Send + Sync>);

impl Presence {
    pub(crate) fn new(check: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self(Arc::new(check))
    }

    pub(crate) fn holds(presence: Option<&Presence>) -> bool {
        presence.is_none_or(|presence| (presence.0)())
    }
}

/// A controller served by the host or a worker (kinds `host` and `worker`).
pub(crate) struct RemoteController {
    channel: Arc<dyn Channel>,
    capabilities: CapabilitySet,
    /// The `controller` member: set when the server provides, or may come to provide, more than
    /// one controller.
    name: Option<Name>,
    /// On the host connection: whether the host still provides the controller, and its name.
    provided: Option<(Presence, Name)>,
}

impl RemoteController {
    pub(crate) fn new(
        channel: Arc<dyn Channel>,
        capabilities: CapabilitySet,
        name: Option<Name>,
    ) -> Self {
        Self {
            channel,
            capabilities,
            name,
            provided: None,
        }
    }

    /// Send a `decide` only while `presence` holds: a decide for a controller the host
    /// withdrew fails with `not_found` and `data.controller` (section 8.15), which fails the run
    /// with `controller_failed`.
    pub(crate) fn while_provided(mut self, presence: Presence, controller: Name) -> Self {
        self.provided = Some((presence, controller));
        self
    }
}

#[async_trait]
impl Controller for RemoteController {
    async fn decide(&self, call: DecideCall) -> Result<Decision, ErrorObject> {
        self.decide_within(call, None, CancelToken::new()).await
    }

    /// The request carries `deadline_ms` when the engine gives one, which it does when the run
    /// negotiated `deadline` (section 6.1, revision 1.4); the request is closed as soon as
    /// `cancel` fires.
    async fn decide_within(
        &self,
        call: DecideCall,
        deadline_ms: Option<u64>,
        cancel: CancelToken,
    ) -> Result<Decision, ErrorObject> {
        if let Some((presence, controller)) = &self.provided {
            if !Presence::holds(Some(presence)) {
                return Err(ErrorObject::new(
                    ErrorCode::NotFound,
                    format!("the host no longer provides the controller {controller}"),
                )
                .with_data("controller", controller.as_str()));
            }
        }
        let mut request = call.to_request_within(deadline_ms);
        request.controller = self.name.clone();
        let message = serde_json::to_value(&request)
            .map_err(|error| internal(format!("the decide request cannot be written: {error}")))?;
        // Reads only, of what the request names (section 7.10, revision 1.4).
        let artifacts = call
            .artifacts
            .as_ref()
            .map(|handle| scoped(handle, &message, DECIDE_SCOPE));
        let reply = cancellable(
            self.channel.call(Request {
                id: call.id.as_str().to_owned(),
                decide: true,
                message,
                deltas: None,
                resend: Resend::Yes,
                cancel: Some(cancel.clone()),
                artifacts,
            }),
            &cancel,
            "the decide request",
        )
        .await?;
        // Section 6.5, in the order of section 2.7: an error reply is the controller's own
        // error; then the action and the capabilities; then the schema.
        if reply.get("error").is_some() {
            return Err(error_of(&reply));
        }
        examine_reply(Some(self.capabilities), &reply)?;
        let reply: DecideReply = serde_json::from_value(reply)
            .map_err(|error| ErrorObject::invalid_message(error.to_string(), None))?;
        Ok(Decision::from_reply(reply))
    }

    fn capabilities(&self) -> CapabilitySet {
        self.capabilities
    }
}

/// The members of a `decide` request whose strings a peer may read as artifact references
/// (section 7.10, revision 1.4).
const DECIDE_SCOPE: &[&str] = &["input", "state", "event", "run_info"];

/// The members of an `invoke` request whose strings a peer may read as artifact references.
const INVOKE_SCOPE: &[&str] = &["args"];

/// The handle a wire peer gets for a request: `handle`, limited to the references that appear as
/// strings in the members `members` of `message`, at most `artifacts.call_reads` of them in the
/// order a walk meets them, and to what the call itself creates (section 7.10).
pub(crate) fn scoped(handle: &Artifacts, message: &Value, members: &[&str]) -> Artifacts {
    let max = usize::try_from(handle.limits().call_reads).unwrap_or(usize::MAX);
    let mut refs = BTreeSet::new();
    for member in members {
        let Some(value) = message.get(*member) else {
            continue;
        };
        let room = max.saturating_sub(refs.len());
        if room == 0 {
            break;
        }
        refs.extend(collect_refs(value, room));
    }
    handle.referenced(refs)
}

/// Wait for `call`, unless `cancel` fires first (then the call is dropped, which closes it).
async fn cancellable(
    call: impl std::future::Future<Output = Result<Value, ErrorObject>>,
    cancel: &CancelToken,
    what: &str,
) -> Result<Value, ErrorObject> {
    tokio::select! {
        result = call => result,
        () = cancel.cancelled() => Err(errors::cancelled(what)),
    }
}

/// A tool served by the host or a worker.
pub(crate) struct RemoteTool {
    channel: Arc<dyn Channel>,
    spec: ToolSpec,
    /// Whether the connection may be a worker's that is restarted: then a call in flight is sent
    /// again when the tool is idempotent, and is `unknown_outcome` otherwise.
    restartable: bool,
    /// The isolation levels the runtime contains the tool at (`Tool::contained`): those of the
    /// process worker that serves it; `[none]` for a host or remote worker whose claims the
    /// settings refuse (`isolation.peer_claims` `refuse`); `None` to accept the peer's claim.
    contained: Option<Vec<IsolationLevel>>,
    /// On the host connection: whether the host still provides the tool.
    provided: Option<Presence>,
}

impl RemoteTool {
    pub(crate) fn new(channel: Arc<dyn Channel>, spec: ToolSpec, restartable: bool) -> Self {
        Self {
            channel,
            spec,
            restartable,
            contained: None,
            provided: None,
        }
    }

    /// Send an `invoke` only while `presence` holds: a call of a tool the host withdrew fails
    /// with `unsupported_capability` and `data.capability` `tool:<name>` (section 8.15).
    pub(crate) fn while_provided(mut self, presence: Presence) -> Self {
        self.provided = Some(presence);
        self
    }

    /// The tool is contained at `levels` (see [`RemoteTool::contained`]).
    pub(crate) fn contained_at(mut self, levels: Option<Vec<IsolationLevel>>) -> Self {
        self.contained = levels;
        self
    }
}

#[async_trait]
impl Tool for RemoteTool {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    fn contained(&self) -> Option<Vec<IsolationLevel>> {
        self.contained.clone()
    }

    async fn invoke(
        &self,
        call: ToolCall,
        progress: ProgressSink,
        cancel: CancelToken,
    ) -> Result<ToolOutput, ErrorObject> {
        if !Presence::holds(self.provided.as_ref()) {
            return Err(withdrawn(AdapterCapability::tool(self.spec.name.clone())));
        }
        let id = self.channel.invoke_id(&call.run, call.call.as_str());
        let mut request = InvokeRequest::new(
            id.parse()
                .map_err(|_| internal("the invoke id is not an identifier"))?,
            AdapterCapability::tool(self.spec.name.clone()),
            call.run.clone(),
            call.args.clone(),
            call.deadline_ms.max(1),
        );
        request.effect = Some(call.effect.clone());
        request.handles = call.handle.clone().map(|handle| Handles {
            workspace: Some(handle),
        });
        let message = serde_json::to_value(&request)
            .map_err(|error| internal(format!("the invoke request cannot be written: {error}")))?;
        let resend = match (self.restartable, self.spec.idempotent) {
            (false, _) => Resend::No,
            (true, true) => Resend::Yes,
            (true, false) => Resend::Unknown,
        };
        // Reads of what the arguments name, and puts (section 7.10, revision 1.4).
        let artifacts = call
            .artifacts
            .as_ref()
            .map(|handle| scoped(handle, &message, INVOKE_SCOPE));
        // What the connection itself reports passes as it is when it is `unknown_outcome`, which
        // only the runtime can know (the worker exited during the call), or
        // `unsupported_capability`, which is how a remote worker's announcement in effect no
        // longer providing the tool fails the call (sections 8.15 and 11.6, revision 1.4);
        // everything else, and every error the tool's server sent, is restricted as section
        // 4.4 says.
        let reply = cancellable(
            self.channel.call(Request {
                id,
                decide: false,
                message,
                deltas: Some(progress),
                resend,
                cancel: Some(cancel.clone()),
                artifacts,
            }),
            &cancel,
            "the tool call",
        )
        .await
        .map_err(|error| match error.code {
            ErrorCode::UnknownOutcome | ErrorCode::UnsupportedCapability => error,
            _ => error.from_tool(),
        })?;
        let reply = payload(reply, Definition::INVOKE_REPLY).map_err(ErrorObject::from_tool)?;
        let reply: InvokeReply = serde_json::from_value(reply)
            .map_err(|error| ErrorObject::invalid_message(error.to_string(), None).from_tool())?;
        Ok(ToolOutput {
            value: reply.value,
            evidence: reply.evidence.unwrap_or_default(),
        })
    }

    fn restricts_errors(&self) -> bool {
        true
    }

    async fn reconcile(&self, call: ToolCall) -> Reconciliation {
        self.reconcile_within(call, CancelToken::new()).await
    }

    async fn reconcile_within(&self, call: ToolCall, cancel: CancelToken) -> Reconciliation {
        let id = self.channel.invoke_id(&call.run, call.call.as_str());
        self.channel
            .reconcile(&call.run, &id, &cancel, call.deadline_ms)
            .await
    }
}

/// A model provider served by the host or a worker.
pub(crate) struct RemoteModel {
    channel: Arc<dyn Channel>,
    provider: Name,
    restartable: bool,
    log: Log,
    /// On the host connection: whether the host still provides the model.
    provided: Option<Presence>,
    /// The chat features the server declared for it (section 7.7, revision 1.4).
    features: ChatFeatureSet,
}

impl RemoteModel {
    pub(crate) fn new(
        channel: Arc<dyn Channel>,
        provider: Name,
        restartable: bool,
        log: Log,
    ) -> Self {
        Self {
            channel,
            provider,
            restartable,
            log,
            provided: None,
            features: ChatFeatureSet::empty(),
        }
    }

    /// The model declares `features` (`ProvidedModel.features`, section 7.7, revision 1.4): the
    /// engine sends it canonical requests that use them, and refuses those that use others.
    pub(crate) fn with_features(mut self, features: ChatFeatureSet) -> Self {
        self.features = features;
        self
    }

    /// Send an `invoke` only while `presence` holds: a call of a model the host withdrew fails
    /// with `unsupported_capability` and `data.capability` `model:<name>`, which the engine
    /// delivers as `model_failed` with that error as `data.cause` (section 8.15).
    pub(crate) fn while_provided(mut self, presence: Presence) -> Self {
        self.provided = Some(presence);
        self
    }
}

/// The error of a request for an item the host withdrew (section 8.15, revision 1.4).
fn withdrawn(capability: AdapterCapability) -> ErrorObject {
    let capability = capability.to_string();
    ErrorObject::new(
        ErrorCode::UnsupportedCapability,
        format!("the host no longer provides {capability}"),
    )
    .with_data("capability", capability)
}

/// The sink of the deltas of a model call whose `args` are a `ChatRequest`: the call uses the
/// canonical shapes, so its deltas are `ChatDelta` (section 7.4). One that is not is dropped and
/// logged, and the host never sees it as a `model.delta`.
fn chat_deltas(deltas: DeltaSink, label: String, log: Log) -> DeltaSink {
    let target = deltas.clone();
    DeltaSink::new(move |delta| match Definition::CHAT_DELTA.validate(&delta) {
        Ok(()) => {
            target.send(delta);
        }
        Err(issues) => log.say(format_args!(
            "dropped a delta of {label} that is not a ChatDelta: {}",
            schema::invalid_message(&issues).message
        )),
    })
}

#[async_trait]
impl ModelProvider for RemoteModel {
    async fn call(
        &self,
        call: ModelCall,
        deltas: DeltaSink,
        cancel: CancelToken,
    ) -> Result<ModelOutput, ErrorObject> {
        if !Presence::holds(self.provided.as_ref()) {
            return Err(withdrawn(AdapterCapability::model(self.provider.clone())));
        }
        let id = self.channel.invoke_id(&call.run, call.call.as_str());
        let deltas = if Definition::CHAT_REQUEST
            .validate(&Value::Object(call.args.clone()))
            .is_ok()
        {
            chat_deltas(
                deltas,
                format!("the model {} of {}", self.provider, self.channel.label()),
                self.log,
            )
        } else {
            deltas
        };
        let mut request = InvokeRequest::new(
            id.parse()
                .map_err(|_| internal("the invoke id is not an identifier"))?,
            AdapterCapability::model(self.provider.clone()),
            call.run.clone(),
            call.args.clone(),
            call.deadline_ms.max(1),
        );
        request.effect = Some(call.effect.clone());
        let options = ModelCallOptions {
            role: call.role.clone(),
            model: call.model.clone(),
            options: call.options.clone(),
        };
        request.options = Some(object(serde_json::to_value(&options).map_err(|error| {
            internal(format!("the model options cannot be written: {error}"))
        })?));
        let message = serde_json::to_value(&request)
            .map_err(|error| internal(format!("the invoke request cannot be written: {error}")))?;
        let reply = cancellable(
            self.channel.call(Request {
                id,
                decide: false,
                message,
                deltas: Some(deltas),
                resend: if self.restartable {
                    Resend::Yes
                } else {
                    Resend::No
                },
                cancel: Some(cancel.clone()),
                artifacts: None,
            }),
            &cancel,
            "the model call",
        )
        .await?;
        let reply: InvokeReply = serde_json::from_value(payload(reply, Definition::INVOKE_REPLY)?)
            .map_err(|error| ErrorObject::invalid_message(error.to_string(), None))?;
        Ok(ModelOutput::new(reply.value))
    }

    fn chat_features(&self) -> ChatFeatureSet {
        self.features
    }
}

/// A unique part of the `id` of an `invoke` of a context builder or an observer.
fn next_serial() -> u64 {
    static SERIAL: AtomicU64 = AtomicU64::new(1);
    SERIAL.fetch_add(1, Ordering::Relaxed)
}

/// `stem`, or a short form with `kind` when `stem` is too long for an identifier.
pub(crate) fn extension_base(stem: String, kind: &str) -> String {
    if stem.len() <= reins_protocol::ident::MAX_ID_LENGTH - 24 {
        stem
    } else {
        format!("{kind}/{}", next_serial())
    }
}

/// A context builder served by the host or a worker (section 7.9, revision 1.4), invoked as
/// `context:<name>` once per model attempt, before the model call.
pub(crate) struct RemoteContextBuilder {
    channel: Arc<dyn Channel>,
    name: Name,
    /// `config.grants` of the run: with the workspace's own, whether the builder gets a
    /// read-only handle of the default workspace.
    grants: Vec<EffectClass>,
    /// The run's `model_ms`: the `deadline_ms` of an invocation whose request carries no
    /// deadline. The engine's request carries what remains of the model call's deadline (less
    /// when the run's elapsed budget leaves less), and the smaller of the two is sent
    /// (section 7.9). The engine stops waiting then, and the request is closed.
    deadline_ms: u64,
    /// Ask again when the first attempt is lost (a worker restarted, a lease expired): a
    /// builder only reads.
    resend: Resend,
    /// On the host connection: whether the host still provides the builder.
    provided: Option<Presence>,
}

impl RemoteContextBuilder {
    pub(crate) fn new(
        channel: Arc<dyn Channel>,
        name: Name,
        grants: Vec<EffectClass>,
        deadline_ms: u64,
        restartable: bool,
    ) -> Self {
        Self {
            channel,
            name,
            grants,
            deadline_ms,
            resend: if restartable { Resend::Yes } else { Resend::No },
            provided: None,
        }
    }

    /// The `deadline_ms` of an invocation: the smaller of the run's `model_ms` and what the
    /// engine says remains of the model call's deadline, at least 1.
    fn deadline_of(model_ms: u64, remaining_ms: Option<u64>) -> u64 {
        remaining_ms
            .map_or(model_ms, |remaining| remaining.min(model_ms))
            .max(1)
    }

    /// Invoke only while `presence` holds: a builder the host withdrew fails the attempt with
    /// `unsupported_capability` and `data.capability` `context:<name>` (section 8.15).
    pub(crate) fn while_provided(mut self, presence: Presence) -> Self {
        self.provided = Some(presence);
        self
    }

    /// The handle of the default workspace, read-only: the run's grants, the workspace's and
    /// `fs.read` intersected. None when they do not all include `fs.read`.
    async fn handle(
        &self,
        workspace: Option<&Arc<dyn reins_core::workspace::Workspace>>,
    ) -> Result<Option<WorkspaceHandle>, ErrorObject> {
        let Some(workspace) = workspace else {
            return Ok(None);
        };
        if !self.grants.contains(&EffectClass::FsRead)
            || !workspace.grants().contains(&EffectClass::FsRead)
        {
            return Ok(None);
        }
        Ok(Some(WorkspaceHandle {
            id: workspace.id().clone(),
            kind: workspace.kind(),
            root: workspace.root(),
            revision: workspace.revision().await?,
            grants: vec![EffectClass::FsRead],
        }))
    }
}

#[async_trait]
impl ContextBuilder for RemoteContextBuilder {
    async fn assemble(&self, request: ContextRequest) -> Result<AssembledContext, ErrorObject> {
        let capability = AdapterCapability::new(AdapterKind::Context, self.name.clone());
        if !Presence::holds(self.provided.as_ref()) {
            return Err(withdrawn(capability));
        }
        let id = self.channel.extension_id(extension_base(
            format!("{}/context", request.effect),
            "context",
        ));
        let args = ContextArgs {
            role: request.role.clone(),
            args: request.args.clone(),
            max_tokens: request.max_tokens,
            max_bytes: request.max_bytes,
        };
        let args =
            object(serde_json::to_value(&args).map_err(|error| {
                internal(format!("the context args cannot be written: {error}"))
            })?);
        let mut invoke = InvokeRequest::new(
            id.parse()
                .map_err(|_| internal("the invoke id is not an identifier"))?,
            capability,
            request.run.clone(),
            args,
            Self::deadline_of(self.deadline_ms, request.deadline_ms),
        );
        invoke.effect = Some(request.effect.clone());
        invoke.options = request.options.clone();
        invoke.handles = self
            .handle(request.workspace.as_ref())
            .await?
            .map(|handle| Handles {
                workspace: Some(handle),
            });
        let message = serde_json::to_value(&invoke)
            .map_err(|error| internal(format!("the invoke request cannot be written: {error}")))?;
        // The engine bounds the assembly by the model call's deadline and drops this future
        // when it stops waiting, which closes the request.
        let reply = self
            .channel
            .call(Request {
                id,
                decide: false,
                message,
                deltas: None,
                resend: self.resend,
                cancel: None,
                artifacts: None,
            })
            .await?;
        let reply = payload(reply, Definition::INVOKE_REPLY)?;
        let value = reply.get("value").cloned().unwrap_or(Value::Null);
        Definition::CONTEXT_VALUE
            .validate(&value)
            .map_err(|issues| schema::invalid_message(&issues))?;
        let value: ContextValue = serde_json::from_value(value)
            .map_err(|error| ErrorObject::invalid_message(error.to_string(), Some("/value")))?;
        Ok(AssembledContext {
            args: value.args,
            items: value.items,
            tokens: value.tokens,
        })
    }
}

/// A policy served by the host (`config.policy` is `{"kind": "host", "name": ...}`) or by a
/// worker (`{"kind": "worker", ...}`, revision 1.4). A query that fails, or a reply that is not
/// a policy decision, denies.
pub(crate) struct RemotePolicy {
    channel: Arc<dyn Channel>,
    name: Name,
    run: RunId,
    deadline_ms: u64,
    resend: Resend,
    /// On the host connection: whether the host still provides the policy.
    provided: Option<Presence>,
}

impl RemotePolicy {
    /// `deadline_ms` is the `deadline_ms` of a query asked through [`Policy::decide`]; the engine
    /// asks through [`Policy::decide_within`], with the time it actually waits (section 7.8).
    pub(crate) fn new(channel: Arc<dyn Channel>, name: Name, run: RunId, deadline_ms: u64) -> Self {
        Self {
            channel,
            name,
            run,
            deadline_ms,
            resend: Resend::No,
            provided: None,
        }
    }

    /// Query only while `presence` holds: a policy the host withdrew fails closed, `deny` with
    /// the reason `withdrawn`, which the engine reports as `denied` with `data.source` `policy`
    /// and `data.reason` `withdrawn` (section 8.15).
    pub(crate) fn while_provided(mut self, presence: Presence) -> Self {
        self.provided = Some(presence);
        self
    }

    /// Ask the query again when its first attempt is lost (a worker restarted, a lease
    /// expired): a policy query has no effects. Used for the policies workers serve
    /// (revision 1.4).
    pub(crate) fn resendable(mut self) -> Self {
        self.resend = Resend::Yes;
        self
    }

    async fn ask(
        &self,
        query: PolicyQuery,
        deadline_ms: u64,
        cancel: &CancelToken,
    ) -> Result<PolicyDecision, ErrorObject> {
        let id = self.channel.policy_id(&query.effect);
        let args =
            object(serde_json::to_value(&query).map_err(|error| {
                internal(format!("the policy query cannot be written: {error}"))
            })?);
        let request = InvokeRequest::new(
            id.parse()
                .map_err(|_| internal("the policy query id is not an identifier"))?,
            AdapterCapability::policy(self.name.clone()),
            self.run.clone(),
            args,
            deadline_ms.max(1),
        );
        let message = serde_json::to_value(&request)
            .map_err(|error| internal(format!("the policy query cannot be written: {error}")))?;
        let reply = cancellable(
            self.channel.call(Request {
                id,
                decide: false,
                message,
                deltas: None,
                resend: self.resend,
                cancel: Some(cancel.clone()),
                artifacts: None,
            }),
            cancel,
            "the policy query",
        )
        .await?;
        let reply = payload(reply, Definition::INVOKE_REPLY)?;
        let value = &reply["value"];
        Definition::POLICY_DECISION
            .validate(value)
            .map_err(|issues| schema::invalid_message(&issues))?;
        serde_json::from_value(value.clone())
            .map_err(|error| ErrorObject::invalid_message(error.to_string(), Some("/value")))
    }
}

#[async_trait]
impl Policy for RemotePolicy {
    async fn decide(&self, query: PolicyQuery) -> PolicyDecision {
        self.decide_within(query, self.deadline_ms, CancelToken::new())
            .await
    }

    /// The query carries the time the engine waits, and is closed (a `cancel` on a pipe) as soon
    /// as the engine stops waiting (section 7.8, revision 1.4).
    async fn decide_within(
        &self,
        query: PolicyQuery,
        deadline_ms: u64,
        cancel: CancelToken,
    ) -> PolicyDecision {
        if !Presence::holds(self.provided.as_ref()) {
            return PolicyDecision {
                decision: PolicyDecisionKind::Deny,
                reason: Some("withdrawn".to_owned()),
                deadline_ms: None,
            };
        }
        match self.ask(query, deadline_ms, &cancel).await {
            Ok(decision) => decision,
            Err(error) => PolicyDecision {
                decision: PolicyDecisionKind::Deny,
                reason: Some(format!(
                    "the policy {} of {} did not decide: {} ({})",
                    self.name,
                    self.channel.label(),
                    error.message,
                    error.code
                )),
                deadline_ms: None,
            },
        }
    }
}
