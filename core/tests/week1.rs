//! Week-1 exit test: a host starts a task and receives a structured result with no interactive
//! I/O, through the engine's host API alone.

mod support;

use reins_core::controller::{DecideCall, Decision, FnController};
use reins_core::tool::{ScriptedTool, ToolOutput};
use reins_protocol::common::{ChangeKind, EffectClass, RunStatus};
use reins_protocol::controller::{Action, ControllerEvent};
use reins_protocol::ErrorObject;
use serde_json::{json, Map, Value};
use support::*;

fn action(value: Value) -> Action {
    serde_json::from_value(value).unwrap()
}

/// Model, patch, check, finish: a hand-written decide function.
fn decide(call: DecideCall) -> Result<Decision, ErrorObject> {
    let state = Map::new();
    let next = match &call.event {
        ControllerEvent::Start => {
            json!({"type": "model", "name": "coder", "args": {"task": call.input["task"]}})
        }
        ControllerEvent::Model {
            result: Ok(value), ..
        } => json!({"type": "tool", "name": "apply_patch", "args": {"patch": value["patch"]}}),
        ControllerEvent::Tool {
            name,
            result: Ok(_),
        } if name.as_str() == "apply_patch" => json!({"type": "tool", "name": "check", "args": {}}),
        ControllerEvent::Tool {
            name,
            result: Ok(output),
        } if name.as_str() == "check" => {
            json!({"type": "finish", "output": {"checked": output.value["passed"]}})
        }
        other => {
            json!({"type": "fail", "error": {"code": "blocked", "message": format!("unexpected {}", other.event_type())}})
        }
    };
    Ok(Decision::new(state, action(next)))
}

#[tokio::test]
async fn a_host_starts_a_task_and_receives_a_structured_result() {
    let harness = Harness::new();
    let check = ScriptedTool::new("check", vec![EffectClass::FsRead, EffectClass::Exec], true)
        .then(ToolOutput::new(json!({"passed": true})).with_evidence(
            "tests".parse().unwrap(),
            true,
            Some("2 of 2 tests passed"),
        ));
    let engine = harness
        .builder()
        .controller("loop", controller(FnController::new(decide)))
        .model_provider(
            "scripted",
            provider(&[("coder", json!({"patch": SECOND_PATCH}))]),
        )
        .tool(tool(apply_patch_tool()))
        .tool(tool(check))
        .build()
        .unwrap();
    let config = config(json!({
        "version": 1,
        "controller": {"kind": "builtin", "name": "loop"},
        "models": {"coder": {"provider": "scripted"}},
        "tools": ["apply_patch", "check"],
        "policy": {"default": "allow"},
        "verify": {"require": ["tests"]},
        "budget": {"max_steps": 10},
        "grants": ["fs.read", "fs.write", "exec"]
    }));
    let started = engine
        .start(start_params(
            "run_1",
            json!({"task": TASK}),
            Some(shout_workspace(&all_grants())),
            config,
        ))
        .await
        .unwrap();
    assert_eq!(
        (started.run.as_str(), started.status, started.seq),
        ("run_1", RunStatus::Running, 1)
    );

    let result = settle(&engine, &started.run).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(result.output, Some(json!({"checked": true})));
    assert_eq!(result.usage.steps, 4);
    assert!(result.error.is_none() && result.pending.is_empty());

    // The diff of the candidate revision, readable as an artifact.
    assert_eq!(result.diffs.len(), 1);
    let diff = &result.diffs[0];
    assert_eq!(
        (diff.workspace.as_str(), &diff.base_revision, &diff.revision),
        (
            "ws_1",
            &shout_revision(SHOUT),
            &shout_revision(SECOND_PATCHED)
        )
    );
    let files = diff.files.clone().unwrap();
    assert_eq!(
        (files[0].path.as_str(), files[0].change),
        ("shout.py", ChangeKind::Modified)
    );
    let chunk = engine
        .artifact(&started.run, &diff.reference, None, None)
        .await
        .unwrap();
    assert!(chunk.eof);
    assert!(
        chunk.content.contains("+    if not text:"),
        "{}",
        chunk.content
    );

    // The evidence bound to exactly that revision.
    assert_eq!(result.evidence.len(), 1);
    let evidence = &result.evidence[0];
    assert_eq!(
        (
            evidence.name.as_str(),
            evidence.passed,
            evidence.tool.as_str()
        ),
        ("tests", true, "check")
    );
    assert_eq!(evidence.revision.as_ref(), Some(&diff.revision));

    // The durable log, from run.started to run.completed without gaps.
    let events = all_events(&engine, &started.run).await;
    let kinds = types(&events);
    assert_eq!(kinds.first().map(String::as_str), Some("run.started"));
    assert_eq!(kinds.last().map(String::as_str), Some("run.completed"));
    for (index, event) in events.iter().enumerate() {
        assert_eq!(event["seq"].as_u64(), Some(index as u64 + 1));
    }
    assert_eq!(count(&events, "step.decided"), 4);
    assert_eq!(count(&events, "policy.decided"), 2);
    let page = engine
        .events(&started.run, events.len() as u64, None, None)
        .await
        .unwrap();
    assert!(page.done && page.events.is_empty());

    harness.check.assert_clean();
    assert!(harness.check.seen() > 20);
}
