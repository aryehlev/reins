//! The two reference controllers of specification section 6.7, as native controllers.
//!
//! * [`OnePass`] (`one-pass`): asks the model role `coder` once and finishes with its output.
//!   Input `{"task": string}`.
//! * [`Repair`] (`repair`): asks `coder` for a patch, checks it with the tool `check_patch`, and
//!   feeds a failure back until the check passes or `max_attempts` is reached, then gives up with
//!   `blocked`. Input `{"task": string, "max_attempts": integer}`.
//!
//! Both are pure functions of `(input, state, event)` with base capabilities only, exactly like the
//! workers under `examples/harness_demo/workers/`. Members that are absent read as `null`, so the
//! functions are total over every well-formed request; an event they have no rule for is answered
//! with an error (`internal`, "the controller has no rule for this event"). The recorded exchanges
//! in `protocol/fixtures/exchanges/` pin their decisions; the conformance tests of this crate
//! replay them.
//!
//! **Model arguments.** Their `model` actions carry `{"task": …}` (and `{"task", "feedback"}`),
//! not the canonical chat request of section 7.7: the recorded exchanges pin those arguments, so
//! they cannot change within protocol version 1. The controllers therefore run against providers
//! that accept such arguments (scripted or replayed providers, a host or worker provider), not
//! against the live adapters of `reins-models`, which accept only chat requests and refuse
//! anything else with `validation_failed`.

use async_trait::async_trait;
use reins_protocol::controller::{Action, ControllerEvent};
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::{json, Map, Value};

use crate::controller::{Controller, DecideCall, Decision};

/// The message of the error reply for an event without a rule.
pub const CANNOT_DECIDE: &str = "the controller has no rule for this event";

fn get<'a>(value: &'a Value, name: &str) -> &'a Value {
    value.get(name).unwrap_or(&Value::Null)
}

fn event_value(event: &ControllerEvent) -> Value {
    match event {
        ControllerEvent::Model {
            result: Ok(value), ..
        } => value.clone(),
        ControllerEvent::Tool {
            result: Ok(output), ..
        } => output.value.clone(),
        ControllerEvent::Input { result: Ok(value) } => value.clone(),
        _ => Value::Null,
    }
}

fn decision(state: Map<String, Value>, action: Value) -> Result<Decision, ErrorObject> {
    let action: Action = serde_json::from_value(action).map_err(|error| {
        ErrorObject::new(
            ErrorCode::Internal,
            format!("the controller built an invalid action: {error}"),
        )
    })?;
    Ok(Decision::new(state, action))
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(members) => members,
        _ => Map::new(),
    }
}

/// `fail` with `blocked` after an event that carries an error.
fn blocked(
    state: &Map<String, Value>,
    event: &ControllerEvent,
    error: &ErrorObject,
) -> Result<Decision, ErrorObject> {
    let message = format!("{} action failed", event.event_type());
    decision(
        state.clone(),
        json!({"type": "fail", "error": {"code": "blocked", "message": message, "data": {"cause": error.to_value()}}}),
    )
}

fn cannot_decide() -> ErrorObject {
    ErrorObject::new(ErrorCode::Internal, CANNOT_DECIDE)
}

fn number(value: &Value) -> Option<f64> {
    value.as_f64()
}

fn number_text(value: &Value) -> String {
    match value.as_f64() {
        Some(number) if number.fract() == 0.0 && number.abs() < 9.0e15 => {
            format!("{}", number as i64)
        }
        _ => value.to_string(),
    }
}

/// The reference controller `one-pass`.
#[derive(Clone, Copy, Debug, Default)]
pub struct OnePass;

impl OnePass {
    /// The decision function.
    pub fn decide_now(call: &DecideCall) -> Result<Decision, ErrorObject> {
        if let Some(error) = call.event.error() {
            return blocked(&call.state, &call.event, error);
        }
        match &call.event {
            ControllerEvent::Start => decision(
                object(json!({"attempt": 1})),
                json!({"type": "model", "name": "coder", "args": {"task": get(&call.input, "task")}}),
            ),
            ControllerEvent::Model { .. } => decision(
                call.state.clone(),
                json!({"type": "finish", "output": event_value(&call.event)}),
            ),
            _ => Err(cannot_decide()),
        }
    }
}

#[async_trait]
impl Controller for OnePass {
    async fn decide(&self, call: DecideCall) -> Result<Decision, ErrorObject> {
        Self::decide_now(&call)
    }
}

/// The reference controller `repair`.
#[derive(Clone, Copy, Debug, Default)]
pub struct Repair;

impl Repair {
    /// The decision function.
    pub fn decide_now(call: &DecideCall) -> Result<Decision, ErrorObject> {
        if let Some(error) = call.event.error() {
            return blocked(&call.state, &call.event, error);
        }
        let task = get(&call.input, "task").clone();
        let state = &call.state;
        match &call.event {
            ControllerEvent::Start => decision(
                object(json!({"attempt": 1})),
                json!({"type": "model", "name": "coder", "args": {"task": task}}),
            ),
            ControllerEvent::Model { .. } => {
                let patch = get(&event_value(&call.event), "patch").clone();
                let mut next = state.clone();
                next.insert("patch".into(), patch.clone());
                decision(
                    next,
                    json!({"type": "tool", "name": "check_patch", "args": {"patch": patch}}),
                )
            }
            ControllerEvent::Tool { .. } => {
                let report = event_value(&call.event);
                let attempt = state.get("attempt").cloned().unwrap_or(Value::Null);
                if get(&report, "passed") == &Value::Bool(true) {
                    let output = json!({"patch": state.get("patch").cloned().unwrap_or(Value::Null), "attempts": attempt});
                    return decision(state.clone(), json!({"type": "finish", "output": output}));
                }
                let failure = get(&report, "failure").clone();
                let limit = get(&call.input, "max_attempts");
                if let (Some(current), Some(maximum)) = (number(&attempt), number(limit)) {
                    if current < maximum {
                        let next_attempt = match attempt.as_i64() {
                            Some(whole) => json!(whole + 1),
                            None => json!(current + 1.0),
                        };
                        return decision(
                            object(json!({"attempt": next_attempt})),
                            json!({"type": "model", "name": "coder", "args": {"task": task, "feedback": failure}}),
                        );
                    }
                }
                let message = format!(
                    "check_patch still fails after {} attempts",
                    number_text(&attempt)
                );
                decision(
                    state.clone(),
                    json!({"type": "fail", "error": {"code": "blocked", "message": message, "data": {"failure": failure}}}),
                )
            }
            _ => Err(cannot_decide()),
        }
    }
}

#[async_trait]
impl Controller for Repair {
    async fn decide(&self, call: DecideCall) -> Result<Decision, ErrorObject> {
        Self::decide_now(&call)
    }
}

#[cfg(test)]
mod tests {
    use reins_protocol::controller::{DecideReply, DecideRequest};

    use super::*;

    /// Feed every request line of a recorded exchange to the controller and compare its replies
    /// with the recorded reply lines.
    fn replay(file: &str, decide: fn(&DecideCall) -> Result<Decision, ErrorObject>) {
        let path = format!(
            "{}/../protocol/fixtures/exchanges/{file}",
            env!("CARGO_MANIFEST_DIR")
        );
        let text = std::fs::read_to_string(path).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(lines.len() >= 2 && lines.len() % 2 == 0);
        for pair in lines.chunks(2) {
            let request: DecideRequest = serde_json::from_value(pair[0].clone()).unwrap();
            let id = request.id.clone();
            let call = DecideCall::from_request(request, 0);
            let reply = decide(&call).unwrap().to_reply(id);
            let expected: DecideReply = serde_json::from_value(pair[1].clone()).unwrap();
            assert_eq!(
                serde_json::to_value(&reply).unwrap(),
                serde_json::to_value(&expected).unwrap(),
                "{file}"
            );
            assert_eq!(
                serde_json::to_value(&reply).unwrap(),
                pair[1],
                "{file}: the reply line, as JSON"
            );
        }
    }

    #[test]
    fn the_reference_controllers_reproduce_the_recorded_replies() {
        replay("one-pass.jsonl", OnePass::decide_now);
        replay("repair.jsonl", Repair::decide_now);
        replay("repair-blocked.jsonl", Repair::decide_now);
        replay("repair-denied.jsonl", Repair::decide_now);
    }

    #[test]
    fn an_event_without_a_rule_is_an_error() {
        let call = DecideCall {
            id: crate::ids::id("r/0"),
            run: crate::ids::id("r"),
            revision: 0,
            controller: None,
            input: json!({}),
            state: Map::new(),
            event: ControllerEvent::Checkpoint {
                result: Ok(Default::default()),
            },
            signals: None,
            budget: None,
            run_info: None,
            artifacts: None,
        };
        assert_eq!(
            OnePass::decide_now(&call).unwrap_err().message,
            CANNOT_DECIDE
        );
        assert_eq!(
            Repair::decide_now(&call).unwrap_err().code,
            ErrorCode::Internal
        );
    }
}
