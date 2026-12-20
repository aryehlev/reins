//! Retention (specification section 10.3, revision 1.4): a run's record keeps when it became
//! final (`ended_ms`), which is what `Store::final_runs` pages by and what `eligible` reads; a
//! provider releases the workspaces of a final run without changing its result; a store deletes
//! a final run, after which every operation on it is `not_found`, and refuses to delete a run
//! that is not final.

mod support;

use std::sync::Arc;

use reins_core::controller::{DecideCall, Decision, FnController};
use reins_core::engine::Engine;
use reins_core::store::{eligible, record_ended_ms, Store, StoreError};
use reins_core::time::Clock;
use reins_core::tool::{FnTool, ToolOutput};
use reins_core::workspace::WorkspaceProvider;
use reins_protocol::common::RunStatus;
use reins_protocol::controller::{Action, ControllerEvent};
use reins_protocol::host::{ApprovalResponse, PendingRequest, ResolveResponse};
use reins_protocol::ident::RunId;
use reins_protocol::ErrorObject;
use serde_json::{json, Map, Value};
use support::*;

fn action(value: Value) -> Action {
    serde_json::from_value(value).unwrap()
}

/// `hold` (deferred to the host by the policy), then finish.
fn decide(call: DecideCall) -> Result<Decision, ErrorObject> {
    let next = match &call.event {
        ControllerEvent::Start => json!({"type": "tool", "name": "hold", "args": {}}),
        _ => json!({"type": "finish", "output": {"done": true}}),
    };
    Ok(Decision::new(Map::new(), action(next)))
}

fn engine(harness: &Harness) -> Engine {
    let hold = FnTool::new(
        spec(
            json!({"name": "hold", "description": "Waits for an approval.", "input_schema": {"type": "object"}, "effects": ["fs.read"], "idempotent": true}),
        ),
        |_call, _progress, _cancel| async { Ok(ToolOutput::new(json!("held"))) },
    );
    harness
        .builder()
        .controller("c", controller(FnController::new(decide)))
        .tool(tool(hold))
        .build()
        .unwrap()
}

async fn start(engine: &Engine, name: &str) -> RunId {
    let config = config(json!({
        "version": 1, "controller": {"kind": "builtin", "name": "c"}, "tools": ["hold"],
        "policy": {"default": "allow", "rules": [{"tool": "hold", "decision": "defer"}]},
        "grants": ["fs.read"]
    }));
    let run = engine
        .start(start_params(
            name,
            json!({}),
            Some(shout_workspace(&all_grants())),
            config,
        ))
        .await
        .unwrap()
        .run;
    assert_eq!(
        settle(engine, &run).await.status,
        RunStatus::AwaitingApproval
    );
    run
}

async fn approve(engine: &Engine, run: &RunId) {
    let pending = engine.pending(run).await.unwrap();
    let PendingRequest::Approval(approval) = &pending[0] else {
        panic!("an approval")
    };
    engine
        .resolve(
            run,
            &approval.id,
            ResolveResponse::Approval(ApprovalResponse::allow()),
        )
        .await
        .unwrap();
}

async fn ended_ms(harness: &Harness, run: &RunId) -> Option<u64> {
    record_ended_ms(&harness.store.load(run).await.unwrap().unwrap().record)
}

async fn final_runs(harness: &Harness, before: u64) -> Vec<String> {
    harness
        .store
        .final_runs(before, None, 10)
        .await
        .unwrap()
        .runs
        .iter()
        .map(ToString::to_string)
        .collect()
}

#[tokio::test]
async fn ended_ms_is_the_time_the_run_became_final() {
    let harness = Harness::new();
    let engine = engine(&harness);
    let started_at = harness.clock.now_ms();
    let run = start(&engine, "run_completed").await;
    assert_eq!(
        ended_ms(&harness, &run).await,
        None,
        "the run has not ended"
    );
    assert!(!eligible(&harness.store, &run).await.unwrap());
    assert!(final_runs(&harness, u64::MAX).await.is_empty());

    harness.clock.advance(5_000);
    approve(&engine, &run).await;
    assert_eq!(ended(&engine, &run).await.status, RunStatus::Completed);
    let at = started_at + 5_000;
    assert_eq!(ended_ms(&harness, &run).await, Some(at));
    assert!(eligible(&harness.store, &run).await.unwrap());
    assert_eq!(final_runs(&harness, at + 1).await, ["run_completed"]);
    assert!(
        final_runs(&harness, at).await.is_empty(),
        "strictly before the bound"
    );

    // What happens to the run afterwards never moves its end.
    harness.clock.advance(120_000);
    let _ = engine.cancel(&run, Some("late".into())).await;
    let _ = engine.result(&run, None).await.unwrap();
    let _ = engine.resume(&run).await;
    assert_eq!(ended_ms(&harness, &run).await, Some(at));

    // A cancelled run ends when it is cancelled.
    let cancelled = start(&engine, "run_cancelled").await;
    harness.clock.advance(1_000);
    let now = harness.clock.now_ms();
    engine.cancel(&cancelled, None).await.unwrap();
    assert_eq!(
        ended(&engine, &cancelled).await.status,
        RunStatus::Cancelled
    );
    assert_eq!(ended_ms(&harness, &cancelled).await, Some(now));
    assert_eq!(
        final_runs(&harness, now + 1).await,
        ["run_cancelled", "run_completed"]
    );
    assert!(!eligible(&harness.store, &run_id("run_never"))
        .await
        .unwrap());
    harness.check.assert_clean();
}

#[tokio::test]
async fn released_workspaces_keep_the_result_and_a_deleted_run_is_gone() {
    let harness = Harness::new();
    let first = engine(&harness);
    let run = start(&first, "run_kept").await;

    // A run that is not final is not deleted.
    match harness.store.delete_run(&run).await {
        Err(StoreError::Rejected(message)) => assert!(message.contains("not final")),
        other => panic!("{other:?}"),
    }
    approve(&first, &run).await;
    let result = ended(&first, &run).await;
    assert_eq!(result.status, RunStatus::Completed);
    let events = all_events(&first, &run).await;
    first.shutdown().await;

    // Another process releases the workspaces: the result and the events stay.
    let second = engine(&harness);
    let workspaces: Arc<dyn WorkspaceProvider> = harness.workspaces.clone();
    assert!(workspaces.release_run(&run).await.unwrap());
    assert!(harness
        .workspaces
        .get(&run, &"ws_1".parse().unwrap())
        .is_none());
    // A repeat succeeds and reports that there was nothing left to release.
    assert!(!workspaces.release_run(&run).await.unwrap());
    assert_eq!(second.result(&run, None).await.unwrap(), result);
    assert_eq!(all_events(&second, &run).await, events);

    // Then deletes the run: every operation on it is `not_found`.
    harness.store.delete_run(&run).await.unwrap();
    harness.store.delete_run(&run).await.unwrap();
    let third = engine(&harness);
    for engine in [&second, &third] {
        assert_eq!(
            code(&engine.result(&run, None).await.unwrap_err()),
            "not_found"
        );
        assert_eq!(
            code(&engine.events(&run, 0, None, None).await.unwrap_err()),
            "not_found"
        );
        assert_eq!(code(&engine.resume(&run).await.unwrap_err()), "not_found");
        assert_eq!(
            code(&engine.cancel(&run, None).await.unwrap_err()),
            "not_found"
        );
    }
    assert!(!eligible(&harness.store, &run).await.unwrap());
    assert!(final_runs(&harness, u64::MAX).await.is_empty());
}
