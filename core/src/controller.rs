//! Contract 2 in Rust: `decide(input, state, event) → (next_state, action)`.
//!
//! A native controller implements [`Controller`]. It receives a [`DecideCall`], which carries
//! exactly what a wire `decide` request carries, and returns a [`Decision`], which is exactly
//! what a decide reply carries. The engine checks a native decision as it checks a reply from a
//! worker (specification section 6.5): action type and capability members first, then the
//! schema. A native controller and a worker controller are therefore interchangeable.
//!
//! The obligations of section 6.6 apply: no effects, everything needed later in `state`,
//! deterministic, untrusted event content.

use std::fmt;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use reins_protocol::capability::CapabilitySet;
use reins_protocol::common::{BudgetRemaining, ToolSpec};
use reins_protocol::controller::{
    Action, ControllerEvent, DecideReply, DecideRequest, EmitItem, RoleFeatures,
    RunInfo as WireRunInfo, Signal,
};
use reins_protocol::ident::{MessageId, Name, RunId};
use reins_protocol::ErrorObject;
use serde_json::{Map, Value};

use crate::artifacts::Artifacts;
use crate::call::CancelToken;
use crate::extensions::RunInfo;

/// One decide request.
///
/// `#[non_exhaustive]`: build one with [`DecideCall::new`] (or [`DecideCall::from_request`]) and
/// set the optional members.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct DecideCall {
    /// The request ID, `<run>/<revision>`. It is also the effect ID of the action the decision
    /// proposes.
    pub id: MessageId,
    /// The run.
    pub run: RunId,
    /// The state revision this request is for: the number of decisions accepted so far. Not a
    /// member of the wire request; provided for convenience.
    pub revision: u64,
    /// Which controller, when a receiver provides several. The engine leaves it out for native
    /// controllers, as for a worker that provides one.
    pub controller: Option<Name>,
    /// The task input, identical in every request of the run.
    pub input: Value,
    /// The controller state: `{}` first, then the state of the last accepted decision.
    pub state: Map<String, Value>,
    /// The outcome of the previous action, or `start`.
    pub event: ControllerEvent,
    /// Signals accepted since the previous decision, oldest first (capability `signal`).
    pub signals: Option<Vec<Signal>>,
    /// What is left of the run's limits (capability `budget`).
    pub budget: Option<BudgetRemaining>,
    /// The run as the engine serving it resolved it: its tools, the chat features of its model
    /// roles, `verify`, `grants` and the controller's options (capability `run_info`, revision
    /// 1.4). Computed when the run becomes active and shared by every request of the run; not
    /// part of the record, so a request sent again after a recovery may carry another value.
    pub run_info: Option<Arc<WireRunInfo>>,
    /// Read access to the artifacts of the run and its descendants while this request is in
    /// flight (section 7.10): the engine sets a read-only handle on every call it makes, and the
    /// runtime serves wire controllers with [`Artifacts::referenced`] derived from it. Not a
    /// member of the wire request.
    pub artifacts: Option<Artifacts>,
}

impl DecideCall {
    /// A call with the required members; `controller`, `signals`, `budget`, `run_info` and
    /// `artifacts` are `None`.
    pub fn new(
        id: MessageId,
        run: RunId,
        revision: u64,
        input: Value,
        state: Map<String, Value>,
        event: ControllerEvent,
    ) -> Self {
        Self {
            id,
            run,
            revision,
            controller: None,
            input,
            state,
            event,
            signals: None,
            budget: None,
            run_info: None,
            artifacts: None,
        }
    }

    /// The tools of the run, as `run_info` lists them; `None` without `run_info`.
    pub fn tools(&self) -> Option<&[ToolSpec]> {
        self.run_info.as_deref().map(|info| info.tools.as_slice())
    }

    /// The wire request this call corresponds to (with `"op":"decide"`, as the runtime always
    /// sends it).
    pub fn to_request(&self) -> DecideRequest {
        let mut request = DecideRequest::new(
            self.id.clone(),
            self.run.clone(),
            self.input.clone(),
            self.state.clone(),
            self.event.clone(),
        );
        request.controller = self.controller.clone();
        request.signals = self.signals.clone();
        request.budget = self.budget;
        request.run_info = self.run_info.as_deref().cloned();
        request
    }

    /// The wire request with the member `deadline_ms` (capability `deadline`, revision 1.4)
    /// when `deadline_ms` is `Some`: the milliseconds the runtime waits for the reply. A request
    /// sent again differs from the first only in this member.
    pub fn to_request_within(&self, deadline_ms: Option<u64>) -> DecideRequest {
        let mut request = self.to_request();
        request.deadline_ms = deadline_ms;
        request
    }

    /// The call for a wire request. `revision` is not on the wire; pass what the caller knows.
    pub fn from_request(request: DecideRequest, revision: u64) -> Self {
        Self {
            id: request.id,
            run: request.run,
            revision,
            controller: request.controller,
            input: request.input,
            state: request.state,
            event: request.event,
            signals: request.signals,
            budget: request.budget,
            run_info: request.run_info.map(Arc::new),
            artifacts: None,
        }
    }
}

/// What a run-aware controller factory ([`RunControllerFactory`]) is given: the options and,
/// unlike a [`ControllerFactory`], the run and what the engine resolved for it. The engine calls
/// the factory after it has resolved the run's tools, model providers, policy and context
/// builder, when the run starts and whenever it becomes active again (a recovery), and for the
/// capability check of a `spawn` that names it.
///
/// `#[non_exhaustive]`: later revisions may add members without breaking factories.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct ControllerSetup<'a> {
    /// `config.controller.options`.
    pub options: Option<&'a Map<String, Value>>,
    /// The run: its ID, task, configuration, controller name, whether it is being recovered and
    /// its parent.
    pub run: RunInfo<'a>,
    /// The run's tools as the engine resolved them, in the order of `config.tools`: what
    /// `run_info.tools` lists.
    pub tools: &'a [ToolSpec],
    /// The chat features of each model role of `config.models`: what `run_info.models` lists.
    pub models: &'a [RoleFeatures],
}

impl<'a> ControllerSetup<'a> {
    /// A setup, for tests of factories and for engines other than this crate's.
    pub fn new(
        options: Option<&'a Map<String, Value>>,
        run: RunInfo<'a>,
        tools: &'a [ToolSpec],
        models: &'a [RoleFeatures],
    ) -> Self {
        Self {
            options,
            run,
            tools,
            models,
        }
    }

    /// The evidence names `config.verify.require` lists: what the gate demands.
    pub fn verify_require(&self) -> &'a [Name] {
        self.run
            .config
            .verify
            .as_ref()
            .map_or(&[][..], |verify| verify.require.as_slice())
    }
}

/// A run-aware controller factory: builds the built-in controller of one run from a
/// [`ControllerSetup`]. Register one with
/// [`EngineBuilder::run_controller_factory`](crate::engine::EngineBuilder::run_controller_factory).
pub type RunControllerFactory =
    dyn Fn(ControllerSetup<'_>) -> Result<Arc<dyn Controller>, ErrorObject> + Send + Sync;

/// One decision: the next state, the action, and custom events to publish.
#[derive(Clone, Debug, PartialEq)]
pub struct Decision {
    /// The next controller state. The engine stores it and hands it back unchanged.
    pub state: Map<String, Value>,
    /// The proposed action.
    pub action: Action,
    /// Custom events to publish before the action is dispatched (capability `emit`).
    pub emit: Option<Vec<EmitItem>>,
}

impl Decision {
    /// A decision without custom events.
    pub fn new(state: Map<String, Value>, action: Action) -> Self {
        Self {
            state,
            action,
            emit: None,
        }
    }

    /// Add a custom event (capability `emit`).
    #[must_use]
    pub fn with_emit(mut self, name: Name, data: Option<Value>) -> Self {
        self.emit
            .get_or_insert_with(Vec::new)
            .push(EmitItem { name, data });
        self
    }

    /// The wire reply to the request `id`.
    pub fn to_reply(&self, id: MessageId) -> DecideReply {
        let mut reply = DecideReply::new(id, self.state.clone(), self.action.clone());
        reply.emit = self.emit.clone();
        reply
    }

    /// The decision a wire reply carries.
    pub fn from_reply(reply: DecideReply) -> Self {
        Self {
            state: reply.state,
            action: reply.action,
            emit: reply.emit,
        }
    }
}

/// A controller: selects the next action and the stopping condition.
#[async_trait]
pub trait Controller: Send + Sync {
    /// Decide. An error is the equivalent of an error reply: the run fails with
    /// `controller_failed` and the error in `data.cause`.
    async fn decide(&self, call: DecideCall) -> Result<Decision, ErrorObject>;

    /// Decide, knowing how long the engine waits and when it stops waiting. The engine calls
    /// this method, never [`decide`](Controller::decide) directly.
    ///
    /// `deadline_ms` is the remaining wait of the decide request: the milliseconds the engine
    /// waits for this decision, which can be shorter than `config.deadlines.decide_ms` when the
    /// run's `max_elapsed_ms` leaves less. It is `Some` exactly when the run negotiated the
    /// capability `deadline` (revision 1.4), and it is then the member `deadline_ms` of the
    /// wire request ([`DecideCall::to_request_within`]). `cancel` is the request's own token,
    /// cancelled with its [reason](crate::call::StopReason) when the engine stops waiting.
    /// A controller served by another process forwards both.
    ///
    /// The default calls [`decide`](Controller::decide): built-in and script controllers
    /// ignore the deadline.
    async fn decide_within(
        &self,
        call: DecideCall,
        deadline_ms: Option<u64>,
        cancel: CancelToken,
    ) -> Result<Decision, ErrorObject> {
        let _ = (deadline_ms, cancel);
        self.decide(call).await
    }

    /// The protocol capabilities this controller uses. The engine offers every capability it
    /// implements; the run's negotiated set is the intersection. The default is the base set
    /// (`model`, `tool`, `finish`, `fail`).
    fn capabilities(&self) -> CapabilitySet {
        CapabilitySet::base()
    }
}

type DecideFn = dyn Fn(DecideCall) -> Result<Decision, ErrorObject> + Send + Sync;

/// A controller made of a function.
pub struct FnController {
    decide: Box<DecideFn>,
    capabilities: CapabilitySet,
}

impl FnController {
    /// A controller with the base capabilities.
    pub fn new(
        decide: impl Fn(DecideCall) -> Result<Decision, ErrorObject> + Send + Sync + 'static,
    ) -> Self {
        Self {
            decide: Box::new(decide),
            capabilities: CapabilitySet::base(),
        }
    }

    /// Declare the capabilities the function uses.
    #[must_use]
    pub fn with_capabilities(mut self, capabilities: CapabilitySet) -> Self {
        self.capabilities = capabilities;
        self
    }
}

impl fmt::Debug for FnController {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FnController")
            .field("capabilities", &self.capabilities)
            .finish()
    }
}

#[async_trait]
impl Controller for FnController {
    async fn decide(&self, call: DecideCall) -> Result<Decision, ErrorObject> {
        (self.decide)(call)
    }

    fn capabilities(&self) -> CapabilitySet {
        self.capabilities
    }
}

/// A controller that returns fixed decisions: the `r`-th entry answers the request for
/// revision `r`, so a request that is sent again after a recovery gets the same answer.
/// Every call it receives is recorded.
#[derive(Debug)]
pub struct ScriptedController {
    decisions: Vec<Result<Decision, ErrorObject>>,
    capabilities: CapabilitySet,
    calls: Mutex<Vec<DecideCall>>,
}

impl ScriptedController {
    /// Decisions by revision. A request beyond the script is answered with `internal`.
    pub fn new(decisions: Vec<Result<Decision, ErrorObject>>) -> Self {
        Self {
            decisions,
            capabilities: CapabilitySet::base(),
            calls: Mutex::new(Vec::new()),
        }
    }

    /// Declare capabilities.
    #[must_use]
    pub fn with_capabilities(mut self, capabilities: CapabilitySet) -> Self {
        self.capabilities = capabilities;
        self
    }

    /// The calls received so far.
    pub fn calls(&self) -> Vec<DecideCall> {
        self.calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl Controller for ScriptedController {
    async fn decide(&self, call: DecideCall) -> Result<Decision, ErrorObject> {
        let revision = call.revision;
        self.calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(call);
        match self.decisions.get(revision as usize) {
            Some(decision) => decision.clone(),
            None => Err(crate::error::errors::internal(format!(
                "the script has no decision for revision {revision}"
            ))),
        }
    }

    fn capabilities(&self) -> CapabilitySet {
        self.capabilities
    }
}

/// Builds a controller from `config.controller.options` when a run starts or is resumed
/// (section 9: "`options` is passed to a built-in controller when it is constructed").
pub type ControllerFactory =
    dyn Fn(Option<&Map<String, Value>>) -> Result<Arc<dyn Controller>, ErrorObject> + Send + Sync;

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn call(revision: u64) -> DecideCall {
        DecideCall {
            id: format!("r/{revision}").parse().unwrap(),
            run: "r".parse().unwrap(),
            revision,
            controller: None,
            input: json!({"task": "t"}),
            state: Map::new(),
            event: ControllerEvent::Start,
            signals: None,
            budget: None,
            run_info: None,
            artifacts: None,
        }
    }

    #[test]
    fn calls_and_decisions_convert_to_wire_messages() {
        let request = call(0).to_request();
        assert_eq!(
            serde_json::to_value(&request).unwrap(),
            json!({"v": 1, "op": "decide", "id": "r/0", "run": "r", "input": {"task": "t"}, "state": {}, "event": {"type": "start"}})
        );
        assert_eq!(DecideCall::from_request(request, 0), call(0));
        let decision = Decision::new(Map::new(), Action::finish(json!(1)))
            .with_emit("note".parse().unwrap(), None);
        let reply = decision.to_reply("r/0".parse().unwrap());
        assert_eq!(
            serde_json::to_value(&reply).unwrap(),
            json!({"v": 1, "id": "r/0", "state": {}, "action": {"type": "finish", "output": 1}, "emit": [{"name": "note"}]})
        );
        assert_eq!(Decision::from_reply(reply), decision);
    }

    #[tokio::test]
    async fn scripted_controllers_answer_by_revision() {
        let controller = ScriptedController::new(vec![Ok(Decision::new(
            Map::new(),
            Action::finish(json!("done")),
        ))]);
        let first = controller.decide(call(0)).await.unwrap();
        let again = controller.decide(call(0)).await.unwrap();
        assert_eq!(first, again);
        assert!(controller.decide(call(1)).await.is_err());
        assert_eq!(controller.calls().len(), 3);
        let function =
            FnController::new(|call| Ok(Decision::new(call.state, Action::finish(Value::Null))));
        assert_eq!(function.capabilities(), CapabilitySet::base());
        assert!(function.decide(call(0)).await.is_ok());
    }
}
