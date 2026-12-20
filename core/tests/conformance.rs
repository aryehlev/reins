//! Conformance with the recorded exchanges of `protocol/fixtures/exchanges/` (section 6.7).
//!
//! The engine drives the native reference controllers with a scripted provider that returns the
//! recorded model values, a scripted `check_patch` with the prototype's declaration that returns
//! the recorded tool values, the prototype's example policy, and a host that allows (or, for
//! `repair-denied`, denies) every approval request. Every decide request the engine sends must
//! equal the recorded request line as JSON, every reply must equal the recorded reply line, and
//! every message the engine produces must validate against the embedded schemas.

mod support;

use std::sync::{Arc, Mutex};

use reins_core::reference::{OnePass, Repair};
use reins_core::testing::revision_of_files;
use reins_core::tool::{ScriptedTool, ToolOutput};
use reins_core::wire::{MessageKind, SchemaCheck, Tap};
use reins_protocol::common::RunStatus;
use reins_protocol::host::{ApprovalResponse, ResolveResponse};
use reins_protocol::ErrorCode;
use serde_json::{json, Value};
use support::*;

/// Records the decide exchanges and validates everything.
#[derive(Default)]
struct Recording {
    check: SchemaCheck,
    exchanges: Mutex<Vec<Value>>,
}

impl Tap for Recording {
    fn message(&self, kind: MessageKind, message: &Value) {
        self.check.message(kind, message);
        if matches!(kind, MessageKind::DecideRequest | MessageKind::DecideReply) {
            self.exchanges.lock().unwrap().push(message.clone());
        }
    }
}

const FAILURE: &str = "test_empty_input: expected '' but got '!'";

fn check_patch() -> ScriptedTool {
    ScriptedTool::with_spec(check_patch_spec())
        .when(
            json!({"patch": FIRST_PATCH}),
            ToolOutput::new(json!({"passed": false, "failure": FAILURE})).with_evidence(
                "check_patch".parse().unwrap(),
                false,
                Some("1 of 2 tests failed"),
            ),
        )
        .when(
            json!({"patch": SECOND_PATCH}),
            ToolOutput::new(json!({"passed": true})).with_evidence(
                "check_patch".parse().unwrap(),
                true,
                Some("2 of 2 tests passed"),
            ),
        )
        .with_paths(|args| {
            args.get("patch")
                .and_then(Value::as_str)
                .and_then(reins_core::diff::paths)
        })
}

/// The recorded lines, with the recorded revision identifiers replaced by the identifiers this
/// engine's memory provider gives the same content (section 10.10: revisions are opaque, so a
/// recording names them as its provider did). The scripted `check_patch` never writes, so every
/// revision in these recordings is the one of the untouched `shout.py`.
fn recorded(name: &str) -> Vec<Value> {
    let path = format!(
        "{}/../protocol/fixtures/exchanges/{name}.jsonl",
        env!("CARGO_MANIFEST_DIR")
    );
    let shout = revision_of_files(&[("shout.py", SHOUT)]);
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| {
            let mut value = serde_json::from_str(line).unwrap();
            rename(&mut value, "rev_1", shout.as_str());
            value
        })
        .collect()
}

/// Replace every string `from` in `value` with `to`.
fn rename(value: &mut Value, from: &str, to: &str) {
    match value {
        Value::String(text) if text == from => *text = to.to_owned(),
        Value::Array(items) => items.iter_mut().for_each(|item| rename(item, from, to)),
        Value::Object(members) => members.values_mut().for_each(|item| rename(item, from, to)),
        _ => {}
    }
}

/// Run one scenario and compare its exchanges with the recorded file.
async fn scenario(name: &str, allow: bool) -> (RunStatus, Vec<Value>) {
    let harness = Harness::new();
    let recording = Arc::new(Recording::default());
    let repair = name != "one-pass";
    let responses: Vec<(&str, Value)> = if repair {
        vec![
            ("coder", json!({"patch": FIRST_PATCH})),
            ("coder", json!({"patch": SECOND_PATCH})),
        ]
    } else {
        vec![("coder", json!({"patch": SECOND_PATCH}))]
    };
    let engine = harness
        .builder()
        .tap(recording.clone())
        .controller("one-pass", controller(OnePass))
        .controller("repair", controller(Repair))
        .model_provider("scripted", provider(&responses))
        .tool(tool(check_patch()))
        .build()
        .unwrap();
    let (input, workspace, config) = if repair {
        let max_attempts = if name == "repair-blocked" { 1 } else { 2 };
        let config = config(json!({
            "version": 1,
            "controller": {"kind": "builtin", "name": "repair"},
            "models": {"coder": {"provider": "scripted"}},
            "tools": ["check_patch"],
            "policy": {"default": "deny", "rules": [{"tool": "check_patch", "paths": ["shout.py"], "decision": "defer"}]},
            "verify": {"require": ["check_patch"]},
            "budget": {"max_steps": 24},
            "grants": ["fs.read", "exec"],
            "deadlines": {"decide_ms": 10000, "tool_ms": 20000}
        }));
        (
            json!({"task": TASK, "max_attempts": max_attempts}),
            Some(shout_workspace(&all_grants())),
            config,
        )
    } else {
        let config = config(json!({
            "version": 1,
            "controller": {"kind": "builtin", "name": "one-pass"},
            "models": {"coder": {"provider": "scripted"}},
            "budget": {"max_steps": 24},
            "deadlines": {"decide_ms": 10000}
        }));
        (json!({"task": TASK}), None, config)
    };
    let run = engine
        .start(start_params(name, input, workspace, config))
        .await
        .unwrap()
        .run;

    // The host: answer every approval request until the run ends.
    let mut approvals = 0;
    let result = loop {
        let result = settle(&engine, &run).await;
        if result.status.is_final() {
            break result;
        }
        assert_eq!(result.status, RunStatus::AwaitingApproval);
        for pending in &result.pending {
            let response = if allow {
                ApprovalResponse::allow()
            } else {
                ApprovalResponse::deny()
            };
            engine
                .resolve(&run, pending.id(), ResolveResponse::Approval(response))
                .await
                .unwrap();
            approvals += 1;
        }
    };
    assert!(repair == (approvals > 0));

    // Requests and replies, as JSON, line by line.
    let lines = recorded(name);
    let exchanges = recording.exchanges.lock().unwrap().clone();
    assert_eq!(exchanges.len(), lines.len(), "{name}: the number of lines");
    for (index, (sent, line)) in exchanges.iter().zip(&lines).enumerate() {
        let mut sent = sent.clone();
        if index % 2 == 0 && line.get("op").is_none() {
            // The short form without "op" is equivalent (section 6.1); the engine always sends it.
            assert_eq!(
                sent.as_object_mut().unwrap().remove("op"),
                Some(json!("decide"))
            );
        }
        assert_eq!(&sent, line, "{name}: line {}", index + 1);
    }
    recording.check.assert_clean();
    assert!(
        recording.check.saw(MessageKind::Event)
            && recording.check.saw(MessageKind::HostReply("result"))
    );
    let events = all_events(&engine, &run).await;
    (result.status, events)
}

#[tokio::test]
async fn one_pass_matches_the_recorded_exchange() {
    let (status, events) = scenario("one-pass", true).await;
    assert_eq!(status, RunStatus::Completed);
    assert_eq!(
        types(&events),
        [
            "run.started",
            "step.decided",
            "model.started",
            "model.completed",
            "step.decided",
            "run.completed"
        ]
    );
}

#[tokio::test]
async fn repair_matches_the_recorded_exchange() {
    let (status, events) = scenario("repair", true).await;
    assert_eq!(status, RunStatus::Completed);
    assert_eq!(count(&events, "approval.requested"), 2);
    assert_eq!(count(&events, "evidence.recorded"), 2);
    let completed = events.last().unwrap();
    assert_eq!(completed["output"]["attempts"], 2);
    assert_eq!(
        completed["evidence"].as_array().unwrap().len(),
        2,
        "both checks are bound to the revision of the untouched workspace"
    );
}

#[tokio::test]
async fn repair_blocked_matches_the_recorded_exchange() {
    let (status, events) = scenario("repair-blocked", true).await;
    assert_eq!(status, RunStatus::Failed);
    assert_eq!(events.last().unwrap()["error"]["code"], "blocked");
}

#[tokio::test]
async fn repair_denied_matches_the_recorded_exchange() {
    let (status, events) = scenario("repair-denied", false).await;
    assert_eq!(status, RunStatus::Failed);
    assert_eq!(
        count(&events, "tool.started"),
        0,
        "a denied check never runs"
    );
    let failed = events.last().unwrap();
    assert_eq!(failed["error"]["code"], "blocked");
    assert_eq!(
        failed["error"]["data"]["cause"]["code"],
        ErrorCode::Denied.as_str()
    );
}
