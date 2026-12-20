//! The script controller: a repair loop written as straight-line code behaves exactly like the
//! hand-written decide function of the reference controller `repair`.

mod support;

use std::sync::{Arc, Mutex};

use reins_core::controller::{Controller, FnController};
use reins_core::reference::Repair;
use reins_core::script::{self, ScriptContext};
use reins_core::tool::{ScriptedTool, ToolOutput};
use reins_core::wire::{MessageKind, SchemaCheck, Tap};
use reins_protocol::common::RunStatus;
use reins_protocol::host::{ApprovalResponse, ResolveResponse, ResultResult};
use serde_json::{json, Value};
use support::*;

/// The `repair` loop as a script.
fn repair_script() -> script::ScriptController {
    script::controller(|ctx: ScriptContext| async move {
        let task = ctx.task()["task"].clone();
        let max_attempts = ctx.task()["max_attempts"].as_i64().unwrap_or(1);
        let mut args = json!({"task": task});
        let mut attempt = 1;
        loop {
            let proposal = match ctx.model("coder", args).await {
                Ok(value) => value,
                Err(error) => return ctx.blocked("model action failed", json!({"cause": error})),
            };
            let patch = proposal["patch"].clone();
            let report = match ctx.tool("check_patch", json!({"patch": patch})).await {
                Ok(report) => report,
                Err(error) => return ctx.blocked("tool action failed", json!({"cause": error})),
            };
            if report.value["passed"] == true {
                return ctx.success(json!({"patch": patch, "attempts": attempt}));
            }
            let failure = report.value["failure"].clone();
            if attempt < max_attempts {
                attempt += 1;
                args = json!({"task": task, "feedback": failure});
                continue;
            }
            return ctx.blocked(
                &format!("check_patch still fails after {attempt} attempts"),
                json!({"failure": failure}),
            );
        }
    })
}

#[derive(Default)]
struct Actions {
    check: SchemaCheck,
    replies: Mutex<Vec<Value>>,
}

impl Tap for Actions {
    fn message(&self, kind: MessageKind, message: &Value) {
        self.check.message(kind, message);
        if kind == MessageKind::DecideReply {
            let mut reply = message.clone();
            reply.as_object_mut().unwrap().remove("state");
            self.replies.lock().unwrap().push(reply);
        }
    }
}

const FAILURE: &str = "test_empty_input: expected '' but got '!'";

/// Run the repair scenario `name` with `controller`; the replies without state, the events and
/// the result.
async fn scenario(
    name: &str,
    controller: Arc<dyn Controller>,
    allow: bool,
) -> (Vec<Value>, Vec<Value>, ResultResult) {
    let harness = Harness::new();
    let actions = Arc::new(Actions::default());
    let check = ScriptedTool::with_spec(check_patch_spec())
        .when(
            json!({"patch": FIRST_PATCH}),
            ToolOutput::new(json!({"passed": false, "failure": FAILURE})).with_evidence(
                "check_patch".parse().unwrap(),
                false,
                None,
            ),
        )
        .when(
            json!({"patch": SECOND_PATCH}),
            ToolOutput::new(json!({"passed": true})).with_evidence(
                "check_patch".parse().unwrap(),
                true,
                None,
            ),
        )
        .with_paths(|args| {
            args.get("patch")
                .and_then(Value::as_str)
                .and_then(reins_core::diff::paths)
        });
    let engine = harness
        .builder()
        .tap(actions.clone())
        .controller("repair", controller)
        .model_provider(
            "scripted",
            provider(&[
                ("coder", json!({"patch": FIRST_PATCH})),
                ("coder", json!({"patch": SECOND_PATCH})),
            ]),
        )
        .tool(tool(check))
        .build()
        .unwrap();
    let config = config(json!({
        "version": 1,
        "controller": {"kind": "builtin", "name": "repair"},
        "models": {"coder": {"provider": "scripted"}},
        "tools": ["check_patch"],
        "policy": {"default": "deny", "rules": [{"tool": "check_patch", "paths": ["shout.py"], "decision": "defer"}]},
        "verify": {"require": ["check_patch"]},
        "grants": ["fs.read", "exec"]
    }));
    let max_attempts = if name == "repair-blocked" { 1 } else { 2 };
    let input = json!({"task": TASK, "max_attempts": max_attempts});
    let run = engine
        .start(start_params(
            name,
            input,
            Some(shout_workspace(&all_grants())),
            config,
        ))
        .await
        .unwrap()
        .run;
    let result = loop {
        let result = settle(&engine, &run).await;
        if result.status.is_final() {
            break result;
        }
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
        }
    };
    actions.check.assert_clean();
    let replies = actions.replies.lock().unwrap().clone();
    (replies, all_events(&engine, &run).await, result)
}

#[tokio::test]
async fn the_script_decides_like_the_hand_written_controller() {
    for (name, allow, status) in [
        ("repair", true, RunStatus::Completed),
        ("repair-blocked", true, RunStatus::Failed),
        ("repair-denied", false, RunStatus::Failed),
    ] {
        let script = repair_script();
        // The hand-written controller, with the same capabilities so that the runs are
        // comparable member for member.
        let capabilities = script.capabilities();
        let by_hand =
            FnController::new(|call| Repair::decide_now(&call)).with_capabilities(capabilities);
        let (script_replies, script_events, script_result) =
            scenario(name, Arc::new(script), allow).await;
        let (hand_replies, hand_events, hand_result) =
            scenario(name, Arc::new(by_hand), allow).await;

        assert_eq!(script_result.status, status, "{name}");
        assert_eq!(
            script_replies, hand_replies,
            "{name}: the same actions, in the same order"
        );
        assert_eq!(script_events, hand_events, "{name}: the same event log");
        assert_eq!(
            serde_json::to_value(&script_result).unwrap(),
            serde_json::to_value(&hand_result).unwrap(),
            "{name}: the same result"
        );
    }
}

#[tokio::test]
async fn a_script_survives_a_new_engine_while_it_waits_for_an_approval() {
    // The journal lives in the controller state, so a second engine continues where the first
    // stopped, without re-running any effect.
    let harness = Harness::new();
    let patch = Counting::new(apply_patch_tool());
    let script = || {
        script::controller(|ctx: ScriptContext| async move {
            let proposal = ctx
                .model("coder", json!({"task": ctx.task()["task"]}))
                .await?;
            ctx.emit(
                "x_proposed",
                Some(json!({"bytes": proposal["patch"].as_str().map(str::len)})),
            );
            let applied = ctx
                .tool("apply_patch", json!({"patch": proposal["patch"]}))
                .await?;
            ctx.checkpoint(Some("applied")).await?;
            ctx.success(json!({"revision": applied.value["revision"]}))
        })
    };
    let model = provider(&[("coder", json!({"patch": SECOND_PATCH}))]);
    let build = || {
        harness
            .builder()
            .controller("scripted", controller(script()))
            .model_provider("scripted", model.clone())
            .tool(tool(patch.share()))
            .build()
            .unwrap()
    };
    let config = config(json!({
        "version": 1, "controller": {"kind": "builtin", "name": "scripted"}, "models": {"coder": {"provider": "scripted"}},
        "tools": ["apply_patch"], "policy": {"default": "defer"}, "grants": ["fs.read", "fs.write"]
    }));
    let first = build();
    let run = first
        .start(start_params(
            "script",
            json!({"task": TASK}),
            Some(shout_workspace(&all_grants())),
            config,
        ))
        .await
        .unwrap()
        .run;
    let waiting = settle(&first, &run).await;
    assert_eq!(waiting.status, RunStatus::AwaitingApproval);
    first.shutdown().await;

    let second = build();
    second
        .resolve(
            &run,
            waiting.pending[0].id(),
            ResolveResponse::Approval(ApprovalResponse::allow()),
        )
        .await
        .unwrap();
    let result = ended(&second, &run).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(
        result.output,
        Some(json!({"revision": shout_revision(SECOND_PATCHED)}))
    );
    assert_eq!(patch.executions(), 1);
    assert_eq!(
        model.calls().len(),
        1,
        "the model output came from the journal, not from a second call"
    );
    let events = all_events(&second, &run).await;
    assert_eq!(
        count(&events, "custom"),
        1,
        "the emit was published once, not on every replay: {:?}",
        types(&events)
    );
    assert_eq!(count(&events, "checkpoint.saved"), 1);
    harness.check.assert_clean();
}
