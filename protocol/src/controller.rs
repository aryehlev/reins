//! Contract 2, runtime and controller: `decide(input, state, event) → (next_state, action)`
//! (`schema/controller.schema.json`, specification section 6).

use serde::ser::SerializeMap;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::common::{
    ActionType, BoundEvidence, Budget, BudgetRemaining, ChatFeatureSet, ChatFeatures, DiffRef,
    EffectClasses, JsonSchema, TerminalStatus, ToolSpec,
};
use crate::config::Verify;
use crate::envelope::{Empty, Extensions, Version};
use crate::error::ErrorObject;
use crate::ident::{MessageId, Name, RunId, SignalId, WorkspaceId};
use crate::serde_util::{opt_int, present, string_constant};

string_constant! {
    /// The `op` of a decide request: `"decide"`.
    DecideOp = "decide"
}

/// A correction or new constraint supplied by the host (capability `signal`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Signal {
    /// Identifier of the signal.
    pub id: SignalId,
    /// Host-defined content, verbatim.
    pub input: Value,
}

/// A child run that was created by a `spawn` action.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpawnedChild {
    /// The key the controller chose in the `spawn` action.
    pub key: Name,
    /// Run ID of the child.
    pub run: RunId,
}

/// Final result of a child run, returned to its parent by `join`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChildResult {
    /// The key the controller chose in the `spawn` action.
    pub key: Name,
    /// Run ID of the child.
    pub run: RunId,
    /// How the child ended.
    pub status: TerminalStatus,
    /// Output of the child's `finish` action.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub output: Option<Value>,
    /// Diffs from the base revision of the child's workspace to its final revision.
    pub diffs: Vec<DiffRef>,
    /// Evidence of the child, with its original binding.
    pub evidence: Vec<BoundEvidence>,
    /// Why the child failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorObject>,
}

/// `value` of a `spawn` event: the children that were created.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spawned {
    /// One entry per item of the `spawn` action.
    pub children: Vec<SpawnedChild>,
}

/// `value` of a `join` event: the results of the children that ended.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Joined {
    /// One result per child that was waited for.
    pub children: Vec<ChildResult>,
}

/// What a successful `tool` event carries: the tool's value and the evidence the engine bound.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolOutput {
    /// Tool output.
    pub value: Value,
    /// Evidence the tool returned, bound by the engine. `None` when the member is absent.
    pub evidence: Option<Vec<BoundEvidence>>,
}

/// Event delivered to a controller.
///
/// The first event of a run is [`Start`](ControllerEvent::Start). Every later event mirrors the
/// `type` (and `name`) of the action that produced it and carries exactly one of `value` and
/// `error`, which is a `Result` here.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(try_from = "EventWire")]
pub enum ControllerEvent {
    /// `start`: the run begins.
    Start,
    /// `model`: outcome of a `model` action.
    Model {
        /// Role named by the action.
        name: Name,
        /// The complete model output, or why there is none.
        result: Result<Value, ErrorObject>,
    },
    /// `tool`: outcome of a `tool` action.
    Tool {
        /// Tool named by the action.
        name: Name,
        /// The tool's output and evidence, or why the action did not produce any.
        result: Result<ToolOutput, ErrorObject>,
    },
    /// `input`: outcome of an `input` action. Capability `input`.
    Input {
        /// The host's response, or `request_expired`.
        result: Result<Value, ErrorObject>,
    },
    /// `checkpoint`: outcome of a `checkpoint` action. Capability `checkpoint`.
    Checkpoint {
        /// `Ok` when the state was recorded (the wire value is `{}`).
        result: Result<Empty, ErrorObject>,
    },
    /// `spawn`: outcome of a `spawn` action. Capability `children`.
    Spawn {
        /// The children that were created.
        result: Result<Spawned, ErrorObject>,
    },
    /// `join`: outcome of a `join` action. Capability `children`.
    Join {
        /// The results of the children.
        result: Result<Joined, ErrorObject>,
    },
    /// `finish`: a `finish` action that the verification gate rejected. Capability `verify`.
    Finish {
        /// Always `verification_failed`, with `data.missing`.
        error: ErrorObject,
    },
}

impl ControllerEvent {
    /// Every event type of version 1, in the order of the specification.
    pub const TYPES: &'static [&'static str] = &[
        "start",
        "model",
        "tool",
        "input",
        "checkpoint",
        "spawn",
        "join",
        "finish",
    ];

    /// The `type` member.
    pub fn event_type(&self) -> &'static str {
        match self {
            ControllerEvent::Start => "start",
            ControllerEvent::Model { .. } => "model",
            ControllerEvent::Tool { .. } => "tool",
            ControllerEvent::Input { .. } => "input",
            ControllerEvent::Checkpoint { .. } => "checkpoint",
            ControllerEvent::Spawn { .. } => "spawn",
            ControllerEvent::Join { .. } => "join",
            ControllerEvent::Finish { .. } => "finish",
        }
    }

    /// The `name` member: the model role or the tool the event is about.
    pub fn name(&self) -> Option<&Name> {
        match self {
            ControllerEvent::Model { name, .. } | ControllerEvent::Tool { name, .. } => Some(name),
            _ => None,
        }
    }

    /// The error the event reports, when the action failed.
    pub fn error(&self) -> Option<&ErrorObject> {
        match self {
            ControllerEvent::Start => None,
            ControllerEvent::Model { result, .. } | ControllerEvent::Input { result } => {
                result.as_ref().err()
            }
            ControllerEvent::Tool { result, .. } => result.as_ref().err(),
            ControllerEvent::Checkpoint { result } => result.as_ref().err(),
            ControllerEvent::Spawn { result } => result.as_ref().err(),
            ControllerEvent::Join { result } => result.as_ref().err(),
            ControllerEvent::Finish { error } => Some(error),
        }
    }
}

impl Serialize for ControllerEvent {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        fn outcome<M: SerializeMap, T: Serialize>(
            map: &mut M,
            result: &Result<T, ErrorObject>,
        ) -> Result<(), M::Error> {
            match result {
                Ok(value) => map.serialize_entry("value", value),
                Err(error) => map.serialize_entry("error", error),
            }
        }

        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("type", self.event_type())?;
        match self {
            ControllerEvent::Start => {}
            ControllerEvent::Model { name, result } => {
                map.serialize_entry("name", name)?;
                outcome(&mut map, result)?;
            }
            ControllerEvent::Tool { name, result } => {
                map.serialize_entry("name", name)?;
                match result {
                    Ok(output) => {
                        map.serialize_entry("value", &output.value)?;
                        if let Some(evidence) = &output.evidence {
                            map.serialize_entry("evidence", evidence)?;
                        }
                    }
                    Err(error) => map.serialize_entry("error", error)?,
                }
            }
            ControllerEvent::Input { result } => outcome(&mut map, result)?,
            ControllerEvent::Checkpoint { result } => outcome(&mut map, result)?,
            ControllerEvent::Spawn { result } => outcome(&mut map, result)?,
            ControllerEvent::Join { result } => outcome(&mut map, result)?,
            ControllerEvent::Finish { error } => map.serialize_entry("error", error)?,
        }
        map.end()
    }
}

/// The members a controller event can have, before the rules that tie them to `type` are applied.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EventWire {
    #[serde(rename = "type")]
    event_type: String,
    #[serde(default)]
    name: Option<Name>,
    #[serde(default, deserialize_with = "present")]
    value: Option<Value>,
    #[serde(default)]
    error: Option<ErrorObject>,
    #[serde(default)]
    evidence: Option<Vec<BoundEvidence>>,
}

impl EventWire {
    fn no_name(&self) -> Result<(), String> {
        match self.name {
            Some(_) => Err(format!(
                "a `{}` event has no member `name`",
                self.event_type
            )),
            None => Ok(()),
        }
    }

    fn no_evidence(&self) -> Result<(), String> {
        match self.evidence {
            Some(_) => Err(format!(
                "a `{}` event has no member `evidence`",
                self.event_type
            )),
            None => Ok(()),
        }
    }

    fn take_name(&mut self) -> Result<Name, String> {
        self.name
            .take()
            .ok_or_else(|| format!("a `{}` event requires the member `name`", self.event_type))
    }

    /// Exactly one of `value` and `error`.
    fn take_outcome(&mut self) -> Result<Result<Value, ErrorObject>, String> {
        match (self.value.take(), self.error.take()) {
            (Some(value), None) => Ok(Ok(value)),
            (None, Some(error)) => Ok(Err(error)),
            (Some(_), Some(_)) => Err(format!(
                "a `{}` event carries both `value` and `error`",
                self.event_type
            )),
            (None, None) => Err(format!(
                "a `{}` event carries neither `value` nor `error`",
                self.event_type
            )),
        }
    }

    fn take_typed_outcome<T: serde::de::DeserializeOwned>(
        &mut self,
    ) -> Result<Result<T, ErrorObject>, String> {
        match self.take_outcome()? {
            Ok(value) => T::deserialize(value).map(Ok).map_err(|error| {
                format!("invalid `value` of a `{}` event: {error}", self.event_type)
            }),
            Err(error) => Ok(Err(error)),
        }
    }
}

impl TryFrom<EventWire> for ControllerEvent {
    type Error = String;

    fn try_from(mut wire: EventWire) -> Result<Self, String> {
        match wire.event_type.as_str() {
            "start" => {
                wire.no_name()?;
                wire.no_evidence()?;
                if wire.value.is_some() || wire.error.is_some() {
                    return Err("a `start` event has no other member than `type`".to_owned());
                }
                Ok(ControllerEvent::Start)
            }
            "model" => {
                wire.no_evidence()?;
                let name = wire.take_name()?;
                let result = wire.take_outcome()?;
                Ok(ControllerEvent::Model { name, result })
            }
            "tool" => {
                let name = wire.take_name()?;
                let evidence = wire.evidence.take();
                let result = match wire.take_outcome()? {
                    Ok(value) => Ok(ToolOutput { value, evidence }),
                    Err(_) if evidence.is_some() => {
                        return Err(
                            "a `tool` event carries `evidence` only together with `value`"
                                .to_owned(),
                        );
                    }
                    Err(error) => Err(error),
                };
                Ok(ControllerEvent::Tool { name, result })
            }
            "input" => {
                wire.no_name()?;
                wire.no_evidence()?;
                Ok(ControllerEvent::Input {
                    result: wire.take_outcome()?,
                })
            }
            "checkpoint" => {
                wire.no_name()?;
                wire.no_evidence()?;
                Ok(ControllerEvent::Checkpoint {
                    result: wire.take_typed_outcome()?,
                })
            }
            "spawn" => {
                wire.no_name()?;
                wire.no_evidence()?;
                Ok(ControllerEvent::Spawn {
                    result: wire.take_typed_outcome()?,
                })
            }
            "join" => {
                wire.no_name()?;
                wire.no_evidence()?;
                Ok(ControllerEvent::Join {
                    result: wire.take_typed_outcome()?,
                })
            }
            "finish" => {
                wire.no_name()?;
                wire.no_evidence()?;
                if wire.value.is_some() {
                    return Err("a `finish` event has no member `value`".to_owned());
                }
                let error = wire
                    .error
                    .take()
                    .ok_or("a `finish` event requires the member `error`")?;
                Ok(ControllerEvent::Finish { error })
            }
            other => Err(format!("unknown controller event type {other:?}")),
        }
    }
}

/// A child run to create with a `spawn` action.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChildSpec {
    /// Caller-chosen key, unique among the children of one `spawn`.
    pub key: Name,
    /// Controller name. Absent means the parent's controller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controller: Option<Name>,
    /// Task input of the child.
    pub input: Value,
    /// Limits of the child. They cannot exceed what the parent has left; for `max_steps` that is
    /// its limit less what counts as used, less the two steps the parent keeps to join and to
    /// act on the join (section 10.8).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<Budget>,
    /// Side-effect classes of the child. They cannot exceed the parent's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grants: Option<EffectClasses>,
}

/// Action a controller proposes.
///
/// `model`, `tool`, `finish` and `fail` are the base set and always supported. The other types,
/// and the member `workspace`, require a negotiated capability; see
/// [`CapabilitySet::check_action`](crate::capability::CapabilitySet::check_action).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    /// Ask a model role for output.
    Model {
        /// Model role from the run configuration.
        name: Name,
        /// Request for the model adapter. Live adapters expect a
        /// [`ChatRequest`](crate::model::ChatRequest).
        args: Map<String, Value>,
    },
    /// Execute a tool.
    Tool {
        /// Name of the tool.
        name: Name,
        /// Arguments, validated against the tool's `input_schema`.
        args: Map<String, Value>,
        /// Workspace to run on. Absent means the run's default workspace. Capability `workspaces`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace: Option<WorkspaceId>,
    },
    /// Complete the run.
    Finish {
        /// Structured output of the run. Absent means null.
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        output: Option<Value>,
        /// Workspace that holds the candidate revision. Absent means the run's default
        /// workspace. Capability `workspaces`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace: Option<WorkspaceId>,
    },
    /// End the run as failed. `blocked` is the conventional code for a controller that gave up.
    Fail {
        /// Why the run fails.
        error: ErrorObject,
    },
    /// Ask the host for information and suspend. Capability `input`.
    Input {
        /// Question for the host.
        prompt: String,
        /// Schema the response value must satisfy.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        schema: Option<JsonSchema>,
        /// Milliseconds after which the request expires.
        #[serde(
            default,
            deserialize_with = "opt_int",
            skip_serializing_if = "Option::is_none"
        )]
        deadline_ms: Option<u64>,
    },
    /// Record the state as an explicit recovery point. Capability `checkpoint`.
    Checkpoint {
        /// Name of the recovery point, for people.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
    /// Create child runs. It does not wait for them. Capability `children`.
    Spawn {
        /// The child runs to create.
        children: Vec<ChildSpec>,
    },
    /// Wait for child runs to end. Capability `children`.
    Join {
        /// Children to wait for. Absent means every child that has not been joined.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        runs: Option<Vec<RunId>>,
    },
}

impl Action {
    /// A `model` action.
    pub fn model(name: Name, args: Map<String, Value>) -> Self {
        Action::Model { name, args }
    }

    /// A `tool` action on the run's default workspace.
    pub fn tool(name: Name, args: Map<String, Value>) -> Self {
        Action::Tool {
            name,
            args,
            workspace: None,
        }
    }

    /// A `finish` action for the run's default workspace.
    pub fn finish(output: Value) -> Self {
        Action::Finish {
            output: Some(output),
            workspace: None,
        }
    }

    /// A `fail` action.
    pub fn fail(error: ErrorObject) -> Self {
        Action::Fail { error }
    }

    /// The `type` member.
    pub fn action_type(&self) -> ActionType {
        match self {
            Action::Model { .. } => ActionType::Model,
            Action::Tool { .. } => ActionType::Tool,
            Action::Finish { .. } => ActionType::Finish,
            Action::Fail { .. } => ActionType::Fail,
            Action::Input { .. } => ActionType::Input,
            Action::Checkpoint { .. } => ActionType::Checkpoint,
            Action::Spawn { .. } => ActionType::Spawn,
            Action::Join { .. } => ActionType::Join,
        }
    }

    /// The `name` member: the model role or the tool.
    pub fn name(&self) -> Option<&Name> {
        match self {
            Action::Model { name, .. } | Action::Tool { name, .. } => Some(name),
            _ => None,
        }
    }

    /// The `workspace` member of a `tool` or `finish` action.
    pub fn workspace(&self) -> Option<&WorkspaceId> {
        match self {
            Action::Tool { workspace, .. } | Action::Finish { workspace, .. } => workspace.as_ref(),
            _ => None,
        }
    }

    /// Whether the action ends the run when it is accepted: `finish` or `fail`.
    pub fn is_terminal(&self) -> bool {
        matches!(self, Action::Finish { .. } | Action::Fail { .. })
    }
}

/// A custom event to publish to the host (capability `emit`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmitItem {
    /// Name of the custom event, for example `parity.checked`.
    pub name: Name,
    /// Free-form payload.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub data: Option<Value>,
}

/// Request for one decision: `decide(input, state, event)`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DecideRequest {
    /// Protocol version.
    pub v: Version,
    /// `"decide"`. May be omitted on the wire; the runtime always sends it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub op: Option<DecideOp>,
    /// By convention `<run>/<revision>`. It is also the effect ID of the action the reply
    /// proposes. Opaque all the same.
    pub id: MessageId,
    /// The run the decision is for.
    pub run: RunId,
    /// Which controller to run, when the receiver provides several.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controller: Option<Name>,
    /// Task input, verbatim, identical in every request of the run.
    pub input: Value,
    /// Controller state: `{}` in the first request, afterwards the `state` of the last accepted
    /// reply.
    pub state: Map<String, Value>,
    /// The event that resulted from the previous action.
    pub event: ControllerEvent,
    /// Signals accepted since the previous decision, oldest first. Capability `signal`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signals: Option<Vec<Signal>>,
    /// What is left of the configured limits. Capability `budget`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<BudgetRemaining>,
    /// Milliseconds the runtime waits for the reply, measured from the moment it writes the
    /// request; on a lease, what is left when the lease is granted. Capability `deadline`
    /// (revision 1.4): present in every request once it is negotiated. A request sent again is
    /// identical apart from this member.
    #[serde(
        default,
        deserialize_with = "opt_int",
        skip_serializing_if = "Option::is_none"
    )]
    pub deadline_ms: Option<u64>,
    /// What the run offers the controller, as the runtime that sends the request resolved it.
    /// Capability `run_info` (revision 1.4): present in every request once it is negotiated. It
    /// is an input like `input` but not journaled: a request sent again after a recovery may
    /// carry a different value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_info: Option<RunInfo>,
    /// Extension members.
    #[serde(flatten)]
    pub extensions: Extensions,
}

/// The member `run_info` of a decide request (section 6.1): the run as the runtime serving it
/// resolved it. Computed when the run becomes active, never stored. Revision 1.4.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunInfo {
    /// The tools of the run as resolved by the runtime that sends the request, in the order of
    /// `config.tools`. A tool the configuration names but this runtime could not resolve is
    /// absent.
    pub tools: Vec<ToolSpec>,
    /// One entry per model role of `config.models`, in the order of its members.
    pub models: Vec<RoleFeatures>,
    /// `config.verify`, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify: Option<Verify>,
    /// `config.grants`; empty when absent.
    pub grants: EffectClasses,
    /// `config.controller.options`, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Map<String, Value>>,
}

impl RunInfo {
    /// The resolved tool named `name`.
    pub fn tool(&self, name: &str) -> Option<&ToolSpec> {
        self.tools.iter().find(|tool| tool.name.as_str() == name)
    }

    /// The chat features of the model role `role`. `None` when the run has no such role.
    pub fn features(&self, role: &str) -> Option<ChatFeatureSet> {
        self.models
            .iter()
            .find(|entry| entry.role.as_str() == role)
            .map(RoleFeatures::feature_set)
    }

    /// The evidence names `verify.require` lists; empty without `verify`.
    pub fn verify_require(&self) -> &[Name] {
        self.verify
            .as_ref()
            .map_or(&[][..], |verify| verify.require.as_slice())
    }
}

/// The chat features of one model role (section 7.7): those every binding of the role, the
/// primary and every fallback, supports. Revision 1.4.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoleFeatures {
    /// The role, a member of `config.models`.
    pub role: Name,
    /// Its features.
    pub features: ChatFeatures,
}

impl RoleFeatures {
    /// The features as a set.
    pub fn feature_set(&self) -> ChatFeatureSet {
        self.features.iter().copied().collect()
    }
}

impl DecideRequest {
    /// A request as the runtime sends it, with `"op":"decide"` and none of the optional members.
    pub fn new(
        id: MessageId,
        run: RunId,
        input: Value,
        state: Map<String, Value>,
        event: ControllerEvent,
    ) -> Self {
        Self {
            v: Version,
            op: Some(DecideOp),
            id,
            run,
            controller: None,
            input,
            state,
            event,
            signals: None,
            budget: None,
            deadline_ms: None,
            run_info: None,
            extensions: Extensions::new(),
        }
    }
}

/// A decision: the next state and one action.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DecideReply {
    /// Protocol version.
    pub v: Version,
    /// The `id` of the request.
    pub id: MessageId,
    /// Next controller state. The runtime stores it and hands it back verbatim.
    pub state: Map<String, Value>,
    /// The action to execute.
    pub action: Action,
    /// Custom events to publish before the action is dispatched. Capability `emit`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emit: Option<Vec<EmitItem>>,
    /// Extension members.
    #[serde(flatten)]
    pub extensions: Extensions,
}

impl DecideReply {
    /// The decision for the request `id`.
    pub fn new(id: MessageId, state: Map<String, Value>, action: Action) -> Self {
        Self {
            v: Version,
            id,
            state,
            action,
            emit: None,
            extensions: Extensions::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::error::ErrorCode;

    fn event(value: Value) -> Result<ControllerEvent, serde_json::Error> {
        serde_json::from_value(value)
    }

    #[test]
    fn events_carry_exactly_one_outcome() {
        assert_eq!(
            event(json!({"type": "start"})).unwrap(),
            ControllerEvent::Start
        );
        let model = event(json!({"type": "model", "name": "coder", "value": null})).unwrap();
        assert_eq!(
            model,
            ControllerEvent::Model {
                name: "coder".parse().unwrap(),
                result: Ok(Value::Null)
            }
        );
        assert_eq!(
            serde_json::to_value(&model).unwrap(),
            json!({"type": "model", "name": "coder", "value": null})
        );

        let error = json!({"code": "denied", "message": "no"});
        let tool = event(json!({"type": "tool", "name": "t", "error": error})).unwrap();
        assert_eq!(tool.error().unwrap().code, ErrorCode::Denied);
        assert_eq!(tool.name().unwrap(), "t");
        assert_eq!(tool.event_type(), "tool");

        for bad in [
            json!({"type": "start", "value": 1}),
            json!({"type": "start", "name": "x"}),
            json!({"type": "model", "name": "coder"}),
            json!({"type": "model", "value": 1}),
            json!({"type": "model", "name": "coder", "value": 1, "error": error}),
            json!({"type": "model", "name": "coder", "value": 1, "evidence": []}),
            json!({"type": "tool", "name": "t", "error": error, "evidence": []}),
            json!({"type": "tool", "name": "t", "value": 1, "extra": true}),
            json!({"type": "input", "name": "x", "value": 1}),
            json!({"type": "checkpoint", "value": {"a": 1}}),
            json!({"type": "checkpoint", "value": null}),
            json!({"type": "spawn", "value": {}}),
            json!({"type": "join", "value": {"children": [{"key": "a"}]}}),
            json!({"type": "finish", "value": 1}),
            json!({"type": "finish"}),
            json!({"type": "teleport", "value": 1}),
            json!({"name": "coder", "value": 1}),
        ] {
            assert!(event(bad.clone()).is_err(), "{bad} was accepted");
        }
    }

    #[test]
    fn every_event_type_round_trips() {
        let error = json!({"code": "request_expired", "message": "too late"});
        let bound = json!({"name": "tests", "passed": true, "call": "c1", "effect": "r/1", "tool": "check"});
        let samples = [
            json!({"type": "start"}),
            json!({"type": "model", "name": "coder", "value": {"text": "hi"}}),
            json!({"type": "model", "name": "coder", "error": error}),
            json!({"type": "tool", "name": "check", "value": {"passed": true}}),
            json!({"type": "tool", "name": "check", "value": 3, "evidence": [bound]}),
            json!({"type": "tool", "name": "check", "value": 3, "evidence": []}),
            json!({"type": "tool", "name": "check", "error": error}),
            json!({"type": "input", "value": "yes"}),
            json!({"type": "input", "error": error}),
            json!({"type": "checkpoint", "value": {}}),
            json!({"type": "checkpoint", "error": error}),
            json!({"type": "spawn", "value": {"children": [{"key": "a", "run": "run_2"}]}}),
            json!({"type": "spawn", "error": error}),
            json!({"type": "join", "value": {"children": [{"key": "a", "run": "run_2", "status": "completed", "output": null, "diffs": [], "evidence": [bound]}]}}),
            json!({"type": "join", "error": error}),
            json!({"type": "finish", "error": {"code": "verification_failed", "message": "missing", "data": {"missing": ["tests"]}}}),
        ];
        let mut seen = std::collections::BTreeSet::new();
        for sample in samples {
            let parsed = event(sample.clone()).unwrap_or_else(|error| panic!("{sample}: {error}"));
            seen.insert(parsed.event_type());
            assert_eq!(serde_json::to_value(&parsed).unwrap(), sample);
        }
        assert_eq!(seen.len(), ControllerEvent::TYPES.len());
    }

    #[test]
    fn actions_are_tagged_by_type_and_closed() {
        let action: Action = serde_json::from_value(
            json!({"type": "model", "name": "coder", "args": {"task": "t"}}),
        )
        .unwrap();
        assert_eq!(action.action_type(), ActionType::Model);
        assert_eq!(action.name().unwrap(), "coder");
        assert!(!action.is_terminal());

        let finish: Action = serde_json::from_value(json!({"type": "finish"})).unwrap();
        assert_eq!(
            finish,
            Action::Finish {
                output: None,
                workspace: None
            }
        );
        assert_eq!(
            serde_json::to_value(&finish).unwrap(),
            json!({"type": "finish"})
        );
        let finish: Action =
            serde_json::from_value(json!({"type": "finish", "output": null})).unwrap();
        assert_eq!(
            finish,
            Action::Finish {
                output: Some(Value::Null),
                workspace: None
            }
        );
        assert_eq!(
            serde_json::to_value(&finish).unwrap(),
            json!({"type": "finish", "output": null})
        );
        assert!(finish.is_terminal());

        for bad in [
            json!({"type": "model", "name": "coder"}),
            json!({"type": "model", "name": "coder", "args": []}),
            json!({"type": "model", "name": "coder", "args": {}, "workspace": "ws_1"}),
            json!({"type": "tool", "name": "t", "args": {}, "timeout": 5}),
            json!({"type": "finish", "error": {"code": "blocked", "message": "m"}}),
            json!({"type": "fail"}),
            json!({"type": "fail", "error": {"code": "gave_up", "message": "m"}}),
            json!({"type": "input"}),
            json!({"type": "spawn"}),
            json!({"type": "teleport"}),
            json!({"name": "coder", "args": {}}),
            json!("finish"),
        ] {
            assert!(
                serde_json::from_value::<Action>(bad.clone()).is_err(),
                "{bad} was accepted"
            );
        }
    }

    #[test]
    fn constructors_build_what_the_runtime_sends() {
        let request = DecideRequest::new(
            "run_1/0".parse().unwrap(),
            "run_1".parse().unwrap(),
            json!({"task": "t"}),
            Map::new(),
            ControllerEvent::Start,
        );
        assert_eq!(
            serde_json::to_value(&request).unwrap(),
            json!({"v": 1, "op": "decide", "id": "run_1/0", "run": "run_1", "input": {"task": "t"}, "state": {}, "event": {"type": "start"}})
        );
        let reply = DecideReply::new(
            "run_1/0".parse().unwrap(),
            Map::new(),
            Action::finish(json!("done")),
        );
        assert_eq!(
            serde_json::to_value(&reply).unwrap(),
            json!({"v": 1, "id": "run_1/0", "state": {}, "action": {"type": "finish", "output": "done"}})
        );
        let tool = Action::tool("check".parse().unwrap(), Map::new());
        assert_eq!(tool.workspace(), None);
        let fail = Action::fail(ErrorObject::new(ErrorCode::Blocked, "gave up"));
        assert!(fail.is_terminal());
        assert_eq!(
            Action::model("coder".parse().unwrap(), Map::new()).action_type(),
            ActionType::Model
        );
    }
}
