//! The verification gate (section 10.9) against evidence that should not count: a later failing
//! item at the candidate revision, evidence from a call that changed the workspace, evidence
//! for a revision the candidate left and came back to, a second required name, and a run
//! without a workspace.

mod support;

use reins_core::controller::{DecideCall, Decision, FnController};
use reins_core::engine::Engine;
use reins_core::tool::{FnTool, ScriptedTool, ToolOutput};
use reins_protocol::capability::{Capability, CapabilitySet};
use reins_protocol::common::{EffectClass, RunStatus};
use reins_protocol::controller::{Action, ControllerEvent};
use reins_protocol::host::ResultResult;
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::{json, Value};
use support::*;

fn action(value: Value) -> Action {
    serde_json::from_value(value).unwrap()
}

fn finish() -> Value {
    json!({"type": "finish", "output": {"done": true}})
}

fn call(name: &str, args: Value) -> Value {
    json!({"type": "tool", "name": name, "args": args})
}

/// Perform `actions` in order. A rejected finish is recorded in `state.rejected` (its
/// `missing`) and the sequence goes on; a finish outputs the rejections so far; after the last
/// action, fail with `blocked`.
fn sequence(actions: Vec<Value>) -> FnController {
    let decide = move |call: DecideCall| -> Result<Decision, ErrorObject> {
        let mut state = call.state.clone();
        let done = state.get("done").and_then(Value::as_u64).unwrap_or(0) as usize;
        if let ControllerEvent::Finish { error } = &call.event {
            assert_eq!(error.code, ErrorCode::VerificationFailed);
            let mut rejected = state.get("rejected").cloned().unwrap_or_else(|| json!([]));
            rejected
                .as_array_mut()
                .unwrap()
                .push(error.data.as_ref().unwrap()["missing"].clone());
            state.insert("rejected".into(), rejected);
        }
        if let ControllerEvent::Tool {
            result: Err(error), ..
        } = &call.event
        {
            panic!("a tool failed: {error:?}");
        }
        state.insert("done".into(), json!(done + 1));
        let rejected = state.get("rejected").cloned().unwrap_or_else(|| json!([]));
        let mut next = actions.get(done).cloned().unwrap_or_else(|| {
            json!({"type": "fail", "error": {"code": "blocked", "message": "out of actions", "data": {"rejected": rejected}}})
        });
        if next["type"] == "finish" {
            next["output"] = json!({"rejected": rejected});
        }
        Ok(Decision::new(state, action(next)))
    };
    FnController::new(decide).with_capabilities(CapabilitySet::base().with(Capability::Verify))
}

/// `check` reports the evidence `tests` with each of `verdicts` in turn.
fn check(verdicts: &[bool]) -> ScriptedTool {
    check_with(vec![EffectClass::FsRead, EffectClass::Exec], verdicts)
}

fn check_with(effects: Vec<EffectClass>, verdicts: &[bool]) -> ScriptedTool {
    let mut tool = ScriptedTool::new("check", effects, true);
    for (index, passed) in verdicts.iter().enumerate() {
        let summary = format!("check {}", index + 1);
        tool = tool.then(ToolOutput::new(json!({"passed": passed})).with_evidence(
            "tests".parse().unwrap(),
            *passed,
            Some(&summary),
        ));
    }
    tool
}

/// `write` sets `args.path` to `args.content` and, when `args.claim` is set, reports passing
/// tests: a tool that changes the workspace and vouches for the result.
fn write_tool() -> FnTool {
    let declaration = spec(json!({
        "name": "write", "description": "Writes a file.", "input_schema": {"type": "object"},
        "effects": ["fs.read", "fs.write"], "idempotent": true
    }));
    FnTool::new(declaration, |call, _progress, _cancel| async move {
        let workspace = call.workspace.clone().unwrap();
        let path = call.args["path"].as_str().unwrap().to_owned();
        let content = call.args["content"].as_str().unwrap().as_bytes().to_vec();
        let revision = workspace.write(&path, Some(content)).await?;
        let output = ToolOutput::new(json!({"revision": revision}));
        Ok(if call.args.get("claim") == Some(&json!(true)) {
            output.with_evidence("tests".parse().unwrap(), true, Some("all green, trust me"))
        } else {
            output
        })
    })
}

fn gated(require: &[&str], workspace: bool) -> reins_protocol::config::RunConfig {
    let mut value = json!({
        "version": 1, "controller": {"kind": "builtin", "name": "c"}, "tools": ["check", "write", "lint"],
        "policy": {"default": "allow"}, "grants": ["fs.read", "fs.write", "exec"], "verify": {"require": require},
        "budget": {"max_steps": 20}
    });
    if !workspace {
        value["grants"] = json!(["fs.read", "exec"]);
    }
    config(value)
}

fn engine(harness: &Harness, actions: Vec<Value>, check: ScriptedTool) -> Engine {
    let lint = ScriptedTool::new("lint", vec![EffectClass::FsRead], true).then(
        ToolOutput::new(json!({"clean": true})).with_evidence(
            "lint".parse().unwrap(),
            true,
            Some("clean"),
        ),
    );
    harness
        .builder()
        .controller("c", controller(sequence(actions)))
        .tool(tool(check))
        .tool(tool(write_tool()))
        .tool(tool(lint))
        .build()
        .unwrap()
}

async fn run(
    harness: &Harness,
    engine: &Engine,
    name: &str,
    config: reins_protocol::config::RunConfig,
    workspace: bool,
) -> (ResultResult, Vec<Value>) {
    let task = workspace.then(|| shout_workspace(&all_grants()));
    let run = engine
        .start(start_params(name, json!({}), task, config))
        .await
        .unwrap()
        .run;
    let result = ended(engine, &run).await;
    let events = all_events(engine, &run).await;
    harness.check.assert_clean();
    (result, events)
}

fn rejections(events: &[Value]) -> usize {
    events
        .iter()
        .filter(|event| event["type"] == "step.decided" && event["action"]["type"] == "finish")
        .count()
}

#[tokio::test]
async fn the_most_recent_item_at_the_candidate_revision_decides() {
    let harness = Harness::new();
    // pass, fail, finish (rejected: the latest item failed), pass, finish (accepted).
    let actions = vec![
        call("check", json!({})),
        call("check", json!({})),
        finish(),
        call("check", json!({})),
        finish(),
    ];
    let engine = engine(&harness, actions, check(&[true, false, true]));
    let (result, events) = run(
        &harness,
        &engine,
        "latest-decides",
        gated(&["tests"], true),
        true,
    )
    .await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(rejections(&events), 2, "one rejected finish, one accepted");
    assert_eq!(result.output, Some(json!({"rejected": [["tests"]]})));
    // The result carries every item bound to the candidate revision.
    let summaries: Vec<&str> = result
        .evidence
        .iter()
        .map(|item| item.summary.as_deref().unwrap())
        .collect();
    assert_eq!(summaries, ["check 1", "check 2", "check 3"]);
}

#[tokio::test]
async fn evidence_from_a_call_that_changed_the_workspace_describes_the_revision_it_was_given() {
    let harness = Harness::new();
    let write = call(
        "write",
        json!({"path": "shout.py", "content": "def shout(text):\n    return text\n", "claim": true}),
    );
    let actions = vec![write, finish(), call("check", json!({})), finish()];
    let engine = engine(&harness, actions, check(&[true]));
    let (result, events) = run(
        &harness,
        &engine,
        "self-vouching",
        gated(&["tests"], true),
        true,
    )
    .await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(
        rejections(&events),
        2,
        "the tool's own claim did not pass the gate"
    );
    assert_eq!(result.output, Some(json!({"rejected": [["tests"]]})));
    let recorded: Vec<&Value> = events
        .iter()
        .filter(|event| event["type"] == "evidence.recorded")
        .collect();
    assert_eq!(
        recorded[0]["evidence"]["revision"],
        shout_revision(SHOUT).as_str(),
        "bound to the revision the call was given"
    );
    assert_eq!(
        recorded[1]["evidence"]["revision"],
        shout_revision("def shout(text):\n    return text\n").as_str()
    );
    assert_eq!(result.evidence.len(), 1);
    assert_eq!(result.evidence[0].summary.as_deref(), Some("check 1"));
}

#[tokio::test]
async fn a_candidate_that_changed_and_changed_back_keeps_its_evidence() {
    let harness = Harness::new();
    let other = call("write", json!({"path": "shout.py", "content": "changed\n"}));
    let back = call("write", json!({"path": "shout.py", "content": SHOUT}));
    let actions = vec![call("check", json!({})), other, finish(), back, finish()];
    let engine = engine(&harness, actions, check(&[true]));
    let (result, events) = run(
        &harness,
        &engine,
        "round-trip",
        gated(&["tests"], true),
        true,
    )
    .await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(
        rejections(&events),
        2,
        "rejected while the content differed, accepted when it is identical again"
    );
    assert_eq!(result.output, Some(json!({"rejected": [["tests"]]})));
    assert_eq!(result.evidence.len(), 1);
    assert_eq!(
        result.evidence[0].revision.as_ref().unwrap(),
        &shout_revision(SHOUT),
        "the content is identical again, so the revision is too"
    );
}

#[tokio::test]
async fn every_required_name_needs_its_own_passing_item() {
    let harness = Harness::new();
    let actions = vec![
        call("check", json!({})),
        finish(),
        call("lint", json!({})),
        finish(),
    ];
    let engine = engine(&harness, actions, check(&[true]));
    let (result, events) = run(
        &harness,
        &engine,
        "two-names",
        gated(&["tests", "lint"], true),
        true,
    )
    .await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(rejections(&events), 2);
    assert_eq!(
        result.output,
        Some(json!({"rejected": [["lint"]]})),
        "the controller learned exactly what was missing"
    );
    let names: Vec<String> = result
        .evidence
        .iter()
        .map(|item| item.name.to_string())
        .collect();
    assert_eq!(names, ["tests", "lint"]);
}

#[tokio::test]
async fn without_a_workspace_items_without_a_revision_count() {
    let harness = Harness::new();
    let actions = vec![finish(), call("check", json!({})), finish()];
    // Without a workspace there is nothing to read or execute in: the check declares no effects.
    let engine = engine(&harness, actions, check_with(Vec::new(), &[true]));
    let (result, events) = run(
        &harness,
        &engine,
        "no-workspace",
        gated(&["tests"], false),
        false,
    )
    .await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(
        rejections(&events),
        2,
        "the first finish had no evidence at all"
    );
    assert_eq!(result.output, Some(json!({"rejected": [["tests"]]})));
    assert_eq!(result.evidence.len(), 1);
    assert!(result.evidence[0].revision.is_none());
    assert!(result.diffs.is_empty());
}

#[tokio::test]
async fn a_failing_last_check_without_verify_fails_the_run_with_the_partial_result() {
    let harness = Harness::new();
    let decide = |call: DecideCall| -> Result<Decision, ErrorObject> {
        let next = match &call.event {
            ControllerEvent::Start => json!({"type": "tool", "name": "check", "args": {}}),
            ControllerEvent::Tool { .. } if call.revision == 1 => {
                json!({"type": "tool", "name": "check", "args": {}})
            }
            _ => finish(),
        };
        Ok(Decision::new(call.state.clone(), action(next)))
    };
    let engine = harness
        .builder()
        .controller("c", controller(FnController::new(decide)))
        .tool(tool(check(&[true, false])))
        .build()
        .unwrap();
    let mut config = gated(&["tests"], true);
    config.tools = Some(vec!["check".parse().unwrap()]);
    let (result, _) = run(&harness, &engine, "no-verify", config, true).await;
    assert_eq!(result.status, RunStatus::Failed);
    let error = result.error.unwrap();
    assert_eq!(error.code, ErrorCode::VerificationFailed);
    assert_eq!(error.data.unwrap()["missing"], json!(["tests"]));
    assert_eq!(
        result.evidence.len(),
        2,
        "the partial result keeps the ledger items of the candidate"
    );
}

/// A child that writes `content` to `shout.py` and checks it, then finishes.
fn kid(content: &'static str) -> FnController {
    FnController::new(move |decide: DecideCall| -> Result<Decision, ErrorObject> {
        let next = match decide.revision {
            0 => call("write", json!({"path": "shout.py", "content": content})),
            1 => call("check", json!({})),
            _ => json!({"type": "finish", "output": "checked"}),
        };
        Ok(Decision::new(decide.state.clone(), action(next)))
    })
}

/// A parent that spawns `kid`, joins it, writes `content` itself and finishes: the evidence
/// its child joined counts only if the parent's candidate is the revision it describes.
async fn joined_evidence(content: &str) -> (ResultResult, Vec<Value>) {
    let harness = Harness::new();
    let fixed = "def shout(text):\n    return text.upper()\n";
    let actions = vec![
        json!({"type": "spawn", "children": [{"key": "kid", "controller": "kid", "input": {}}]}),
        json!({"type": "join"}),
        call("write", json!({"path": "shout.py", "content": content})),
        finish(),
    ];
    let parent = sequence(actions).with_capabilities(
        CapabilitySet::base()
            .with(Capability::Verify)
            .with(Capability::Children),
    );
    let engine = harness
        .builder()
        .watch_ms(5)
        .controller("c", controller(parent))
        .controller("kid", controller(kid(fixed)))
        .tool(tool(check(&[true])))
        .tool(tool(write_tool()))
        .build()
        .unwrap();
    let mut config = gated(&["tests"], true);
    config.tools = Some(vec!["check".parse().unwrap(), "write".parse().unwrap()]);
    let run = engine
        .start(start_params(
            "joined-evidence",
            json!({}),
            Some(shout_workspace(&all_grants())),
            config,
        ))
        .await
        .unwrap()
        .run;
    wait_for_events(&engine, &run, |events| count(events, "child.started") == 1).await;
    let child = run_id("joined-evidence/0/kid");
    engine.resume(&child).await.unwrap();
    let child_result = ended(&engine, &child).await;
    assert_eq!(
        child_result.status,
        RunStatus::Completed,
        "{child_result:?}"
    );
    assert_eq!(child_result.evidence.len(), 1);
    let result = ended(&engine, &run).await;
    let events = all_events(&engine, &run).await;
    harness.check.assert_clean();
    // The joined item is recorded in the parent's ledger with the revision it was bound to.
    let recorded: Vec<&Value> = events
        .iter()
        .filter(|event| event["type"] == "evidence.recorded")
        .collect();
    assert_eq!(recorded.len(), 1);
    assert_eq!(
        recorded[0]["evidence"]["revision"],
        shout_revision(fixed).as_str()
    );
    (result, events)
}

#[tokio::test]
async fn joined_evidence_counts_only_for_the_identical_revision() {
    let (result, events) = joined_evidence("def shout(text):\n    return text.upper()\n").await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(rejections(&events), 1, "the finish was accepted");
    assert_eq!(result.evidence.len(), 1);
    assert_eq!(result.evidence[0].summary.as_deref(), Some("check 1"));

    // The parent's candidate differs from the child's: the child's evidence does not count.
    let (result, events) = joined_evidence("def shout(text):\n    return text\n").await;
    assert_eq!(result.status, RunStatus::Failed, "{result:?}");
    assert_eq!(rejections(&events), 1);
    let error = result.error.unwrap();
    assert_eq!(error.code, ErrorCode::Blocked);
    assert_eq!(error.data.unwrap()["rejected"], json!([["tests"]]));
}
