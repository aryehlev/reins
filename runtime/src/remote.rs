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

use std::sync::Arc;

use async_trait::async_trait;
use reins_core::call::{CancelToken, DeltaSink, ProgressSink};
use reins_core::controller::{Controller, DecideCall, Decision};
use reins_core::error::errors;
use reins_core::model::{ModelCall, ModelOutput, ModelProvider};
use reins_core::policy::Policy;
use reins_core::tool::{Reconciliation, Tool, ToolCall, ToolOutput};
use reins_protocol::adapter::{
    InvokeReply, InvokeRequest, ModelCallOptions, PolicyDecision, PolicyQuery,
};
use reins_protocol::capability::CapabilitySet;
use reins_protocol::common::{
    AdapterCapability, Handles, IsolationLevel, PolicyDecisionKind, ToolSpec,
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

    async fn call(&self, request: Request) -> Result<Value, ErrorObject> {
        let call = match self.peer.request(
            &request.id,
            request.decide,
            &request.message,
            request.deltas,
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

/// A controller served by the host or a worker (kinds `host` and `worker`).
pub(crate) struct RemoteController {
    channel: Arc<dyn Channel>,
    capabilities: CapabilitySet,
    /// The `controller` member: set when the server provides more than one controller.
    name: Option<Name>,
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
        }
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
        let mut request = call.to_request_within(deadline_ms);
        request.controller = self.name.clone();
        let message = serde_json::to_value(&request)
            .map_err(|error| internal(format!("the decide request cannot be written: {error}")))?;
        let reply = cancellable(
            self.channel.call(Request {
                id: call.id.as_str().to_owned(),
                decide: true,
                message,
                deltas: None,
                resend: Resend::Yes,
                cancel: Some(cancel.clone()),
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
}

impl RemoteTool {
    pub(crate) fn new(channel: Arc<dyn Channel>, spec: ToolSpec, restartable: bool) -> Self {
        Self {
            channel,
            spec,
            restartable,
            contained: None,
        }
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
        // What the connection itself reports passes as it is when it is `unknown_outcome`, which
        // only the runtime can know (the worker exited during the call); everything else, and
        // every error the tool's server sent, is restricted as section 4.4 says.
        let reply = cancellable(
            self.channel.call(Request {
                id,
                decide: false,
                message,
                deltas: Some(progress),
                resend,
                cancel: Some(cancel.clone()),
            }),
            &cancel,
            "the tool call",
        )
        .await
        .map_err(|error| {
            if error.code == ErrorCode::UnknownOutcome {
                error
            } else {
                error.from_tool()
            }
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
        }
    }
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
            }),
            &cancel,
            "the model call",
        )
        .await?;
        let reply: InvokeReply = serde_json::from_value(payload(reply, Definition::INVOKE_REPLY)?)
            .map_err(|error| ErrorObject::invalid_message(error.to_string(), None))?;
        Ok(ModelOutput::new(reply.value))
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
        }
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
