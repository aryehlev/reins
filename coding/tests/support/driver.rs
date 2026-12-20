//! Drives the loop or the reviewer through direct `decide` calls, with no engine, and checks
//! every chat request it sends against the invariants a provider enforces (not only the
//! canonical schema): roles alternate starting with the user, no message and no text block is
//! empty, and every assistant message with `tool_use` blocks is answered by the next user
//! message with exactly one `tool_result` per call, with unique identifiers.

use std::collections::BTreeSet;

use reins_coding::{RepairLoop, ReviewLoop, Schema};
use reins_core::controller::{DecideCall, Decision};
use reins_protocol::common::BoundEvidence;
use reins_protocol::controller::{Action, ControllerEvent, ToolOutput};
use reins_protocol::ident::Id;
use reins_protocol::schema::Definition;
use reins_protocol::{ErrorObject, Name};
use serde_json::{json, Map, Value};

/// A controller that decides synchronously.
pub trait Decides {
    fn decide_call(&self, call: &DecideCall) -> Result<Decision, ErrorObject>;
    fn output_schema(&self) -> Schema;
}

impl Decides for RepairLoop {
    fn decide_call(&self, call: &DecideCall) -> Result<Decision, ErrorObject> {
        self.decide_now(call)
    }

    fn output_schema(&self) -> Schema {
        Schema::RepairOutput
    }
}

impl Decides for ReviewLoop {
    fn decide_call(&self, call: &DecideCall) -> Result<Decision, ErrorObject> {
        self.decide_now(call)
    }

    fn output_schema(&self) -> Schema {
        Schema::ReviewOutput
    }
}

/// Panics unless `request` is a chat request a provider would accept.
pub fn assert_well_formed(request: &Map<String, Value>) {
    let value = Value::Object(request.clone());
    if let Err(issues) = Definition::CHAT_REQUEST.validate(&value) {
        panic!("the chat request is not canonical: {issues:?}\n{value:#}");
    }
    let messages = request["messages"].as_array().unwrap();
    let mut expected = "user";
    let mut open: Option<Vec<String>> = None;
    for (index, message) in messages.iter().enumerate() {
        let role = message["role"].as_str().unwrap();
        assert_eq!(
            role, expected,
            "message {index}: roles alternate\n{value:#}"
        );
        expected = if role == "user" { "assistant" } else { "user" };
        let blocks: Vec<Value> = match &message["content"] {
            Value::String(text) => {
                assert!(
                    !text.trim().is_empty(),
                    "message {index} has empty content\n{value:#}"
                );
                Vec::new()
            }
            Value::Array(blocks) => {
                assert!(!blocks.is_empty(), "message {index} has no blocks");
                blocks.clone()
            }
            other => panic!("message {index} has content {other}"),
        };
        for block in &blocks {
            if block["type"] == "text" {
                assert!(
                    !block["text"].as_str().unwrap().trim().is_empty(),
                    "message {index} has an empty text block\n{value:#}"
                );
            }
        }
        let results: Vec<String> = blocks
            .iter()
            .filter(|block| block["type"] == "tool_result")
            .map(|block| block["tool_use_id"].as_str().unwrap().to_owned())
            .collect();
        match open.take() {
            Some(uses) => assert_eq!(
                results, uses,
                "message {index} must answer every tool_use of the message before, in order\n{value:#}"
            ),
            None => assert!(
                results.is_empty(),
                "message {index} answers calls nobody made\n{value:#}"
            ),
        }
        let uses: Vec<String> = blocks
            .iter()
            .filter(|block| block["type"] == "tool_use")
            .map(|block| block["id"].as_str().unwrap().to_owned())
            .collect();
        let unique: BTreeSet<&String> = uses.iter().collect();
        assert_eq!(
            unique.len(),
            uses.len(),
            "message {index} has duplicate tool_use ids\n{value:#}"
        );
        if !uses.is_empty() {
            open = Some(uses);
        }
    }
}

/// Drives a controller through direct decide calls, recording every call and decision.
pub struct Driver<C: Decides> {
    pub lp: C,
    pub input: Value,
    pub state: Map<String, Value>,
    pub revision: u64,
    pub log: Vec<(DecideCall, Decision)>,
    pub max_state: usize,
    pub requests: Vec<Map<String, Value>>,
}

impl<C: Decides> Driver<C> {
    pub fn new(lp: C, input: Value) -> Self {
        Self {
            lp,
            input,
            state: Map::new(),
            revision: 0,
            log: Vec::new(),
            max_state: 0,
            requests: Vec::new(),
        }
    }

    pub fn call(&self, event: ControllerEvent) -> DecideCall {
        DecideCall {
            id: Id::new(format!("run_1/{}", self.revision)).unwrap(),
            run: Id::new("run_1").unwrap(),
            revision: self.revision,
            controller: None,
            input: self.input.clone(),
            state: self.state.clone(),
            event,
            signals: None,
            budget: None,
        }
    }

    /// One decision; the state moves on and the request or output is checked.
    pub fn step(&mut self, event: ControllerEvent) -> Action {
        let call = self.call(event);
        let decision = self.lp.decide_call(&call).expect("the controller decides");
        match &decision.action {
            Action::Model { args, .. } => {
                assert_well_formed(args);
                self.requests.push(args.clone());
            }
            Action::Finish {
                output: Some(output),
                ..
            } => {
                self.lp
                    .output_schema()
                    .validate(output, "output")
                    .expect("the finish output matches its schema");
            }
            _ => {}
        }
        self.state = decision.state.clone();
        self.max_state = self
            .max_state
            .max(serde_json::to_vec(&decision.state).unwrap().len());
        self.revision += 1;
        let action = decision.action.clone();
        self.log.push((call, decision));
        action
    }
}

pub fn name(text: &str) -> Name {
    Name::new(text).unwrap()
}

/// A canonical chat output.
pub fn output(text: &str, calls: &[(&str, &str, Value)], stop: &str) -> Value {
    let calls: Vec<Value> = calls
        .iter()
        .map(|(id, name, args)| json!({"id": id, "name": name, "args": args}))
        .collect();
    json!({
        "text": text,
        "tool_calls": calls,
        "stop": stop,
        "usage": {"input_tokens": 10, "output_tokens": 5}
    })
}

pub fn model_event(role: &str, value: Value) -> ControllerEvent {
    ControllerEvent::Model {
        name: name(role),
        result: Ok(value),
    }
}

pub fn model_error(role: &str, error: ErrorObject) -> ControllerEvent {
    ControllerEvent::Model {
        name: name(role),
        result: Err(error),
    }
}

pub fn tool_ok(tool: &str, value: Value) -> ControllerEvent {
    ControllerEvent::Tool {
        name: name(tool),
        result: Ok(ToolOutput {
            value,
            evidence: None,
        }),
    }
}

pub fn tool_with_evidence(
    tool: &str,
    value: Value,
    evidence: Vec<BoundEvidence>,
) -> ControllerEvent {
    ControllerEvent::Tool {
        name: name(tool),
        result: Ok(ToolOutput {
            value,
            evidence: Some(evidence),
        }),
    }
}

pub fn tool_err(tool: &str, error: ErrorObject) -> ControllerEvent {
    ControllerEvent::Tool {
        name: name(tool),
        result: Err(error),
    }
}

pub fn bound(evidence_name: &str, passed: bool, summary: &str) -> BoundEvidence {
    serde_json::from_value(json!({
        "name": evidence_name,
        "passed": passed,
        "summary": summary,
        "call": "call_x",
        "effect": "run_1/1",
        "tool": "check",
        "workspace": "ws_1",
        "revision": super::revision_of(super::CALC)
    }))
    .unwrap()
}

/// The `check` tool's outcome for a profile, shaped like `reins-tools`' value.
pub fn check_event(profile: &str, passed: bool, stdout: &str) -> ControllerEvent {
    let summary = if passed {
        format!("{profile} passed")
    } else {
        format!("{profile} failed (exit 1)")
    };
    tool_with_evidence(
        "check",
        json!({
            "name": profile,
            "passed": passed,
            "summary": summary,
            "exit_code": if passed { 0 } else { 1 },
            "stdout_tail": stdout,
            "stderr_tail": ""
        }),
        vec![bound(profile, passed, &summary)],
    )
}

pub fn model_args(action: &Action) -> &Map<String, Value> {
    match action {
        Action::Model { args, .. } => args,
        other => panic!("expected a model action, got {other:?}"),
    }
}

pub fn messages_of(action: &Action) -> Vec<Value> {
    model_args(action)["messages"].as_array().unwrap().clone()
}

/// The text of all blocks of a message.
pub fn text_of(message: &Value) -> String {
    match &message["content"] {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .map(|block| {
                block["text"]
                    .as_str()
                    .or_else(|| block["content"].as_str())
                    .unwrap_or("")
                    .to_owned()
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

pub fn last_message_text(action: &Action) -> String {
    text_of(messages_of(action).last().unwrap())
}

pub fn tool_of(action: &Action) -> (String, Map<String, Value>) {
    match action {
        Action::Tool { name, args, .. } => (name.to_string(), args.clone()),
        other => panic!("expected a tool action, got {other:?}"),
    }
}

pub fn finish_of(action: &Action) -> Value {
    match action {
        Action::Finish {
            output: Some(output),
            ..
        } => output.clone(),
        other => panic!("expected finish, got {other:?}"),
    }
}

pub fn fail_of(action: &Action) -> ErrorObject {
    match action {
        Action::Fail { error } => error.clone(),
        other => panic!("expected fail, got {other:?}"),
    }
}
