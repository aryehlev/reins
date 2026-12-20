//! The recorded exchanges of protocol/fixtures/exchanges, replayed through the runtime: the host
//! serves the controller and answers each decide request with the recorded reply, after checking
//! that the runtime's request equals the recorded one as a JSON value. The model and
//! `check_patch` the host serves answer with what the recording says they returned, and the
//! host answers approvals as the scenario says.

mod support;

use std::path::Path;
use std::time::Duration;

use serde_json::{json, Value};
use support::*;

/// The recorded exchanges of `name`. The recordings name the workspace
/// revision `rev_1`; `x_memory` names revisions by their content, so every
/// `rev_1` becomes the revision of the untouched `shout.py`.
fn exchange(name: &str) -> Vec<Value> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../protocol/fixtures/exchanges")
        .join(format!("{name}.jsonl"));
    let shout = reins_core::testing::revision_of_files(&[("shout.py", SHOUT)]);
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

fn without_op(message: &Value) -> Value {
    let mut message = message.clone();
    message.as_object_mut().unwrap().remove("op");
    message
}

fn start(name: &str) -> Value {
    let task = TASK;
    if name == "one-pass" {
        let config = json!({
            "version": 1,
            "controller": {"kind": "host", "name": "replay"},
            "models": {"coder": {"provider": "scripted"}},
            "budget": {"max_steps": 24},
            "deadlines": {"decide_ms": 10000}
        });
        return start_params(name, json!({"task": task}), config, None);
    }
    let max_attempts = if name == "repair-blocked" { 1 } else { 2 };
    let config = json!({
        "version": 1,
        "controller": {"kind": "host", "name": "replay"},
        "models": {"coder": {"provider": "scripted"}},
        "tools": ["check_patch"],
        "policy": {"default": "deny", "rules": [{"tool": "check_patch", "decision": "defer"}]},
        "verify": {"require": ["check_patch"]},
        "budget": {"max_steps": 24},
        "grants": ["fs.read", "exec"],
        "deadlines": {"decide_ms": 10000, "tool_ms": 20000}
    });
    start_params(
        name,
        json!({"task": task, "max_attempts": max_attempts}),
        config,
        Some(shout_workspace(&["fs.read", "fs.write", "exec"])),
    )
}

/// The next decide request, answering the model and tool calls and the approvals that come
/// before it from `upcoming`, the recorded request that follows them.
async fn next_decide(host: &Host, run: &str, upcoming: &Value, approve: bool) -> Value {
    loop {
        if let Some(request) = host.try_next_request(Duration::from_millis(50)).await {
            match request["op"].as_str() {
                Some("decide") => return request,
                Some("invoke") => {
                    let event = &upcoming["event"];
                    let mut reply = json!({"v": 1, "id": request["id"], "value": event["value"]});
                    if let Some(evidence) = event["evidence"].as_array() {
                        // What the tool reports; the engine adds the call, effect, tool,
                        // workspace and revision.
                        let reported: Vec<Value> = evidence
                            .iter()
                            .map(|item| {
                                json!({"name": item["name"], "passed": item["passed"], "summary": item["summary"]})
                            })
                            .collect();
                        reply["evidence"] = json!(reported);
                    }
                    host.send(&reply).await;
                }
                _ => panic!("an unexpected request: {request}"),
            }
            continue;
        }
        let result = host.ok("result", json!({"run": run})).await;
        if result["status"] == "awaiting_approval" {
            let pending = result["pending"][0]["id"].clone();
            let decision = if approve { "allow" } else { "deny" };
            host.ok(
                "resolve",
                json!({"run": run, "request": pending, "response": {"decision": decision}}),
            )
            .await;
        } else {
            assert_eq!(result["status"], "running", "{result}");
        }
    }
}

async fn replay(name: &str) -> Value {
    let lines = exchange(name);
    assert_eq!(lines.len() % 2, 0);
    let host = Host::start();
    host.hello_with(
        json!(["model", "tool", "finish", "fail"]),
        json!({
            "controllers": [{"name": "replay"}],
            "models": [{"name": "scripted"}],
            "tools": [check_patch_spec()]
        }),
    )
    .await;
    host.ok("start", start(name)).await;
    for pair in lines.chunks(2) {
        let (recorded, reply) = (&pair[0], &pair[1]);
        let request = next_decide(&host, name, recorded, name != "repair-denied").await;
        assert_eq!(request["op"], "decide");
        assert_eq!(
            without_op(&request),
            without_op(recorded),
            "{name}: the runtime's request differs from the recording"
        );
        host.send(reply).await;
    }
    let result = host.settle(name).await;
    host.close().await;
    host.assert_clean();
    result
}

#[tokio::test]
async fn one_pass() {
    let result = replay("one-pass").await;
    assert_eq!(result["status"], "completed");
    assert!(result["output"]["patch"].is_string());
}

#[tokio::test]
async fn repair() {
    let result = replay("repair").await;
    assert_eq!(result["status"], "completed", "{result}");
    assert_eq!(result["output"]["attempts"], 2);
}

#[tokio::test]
async fn repair_blocked() {
    let result = replay("repair-blocked").await;
    assert_eq!(result["status"], "failed");
    assert_eq!(result["error"]["code"], "blocked");
}

#[tokio::test]
async fn repair_denied() {
    let result = replay("repair-denied").await;
    assert_eq!(result["status"], "failed");
    assert_eq!(result["error"]["code"], "blocked");
    assert_eq!(result["error"]["data"]["cause"]["code"], "denied");
}
