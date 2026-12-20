//! Discarding a fork (specification section 10.10, revision 1.4): a linked tool discards a
//! workspace of the run through `ToolCall::discards`; the run's record marks it; a recovery does
//! not reopen it; an action that names it fails with `not_found` and `data.workspace` before any
//! policy is asked; the default workspace is never discarded.

mod support;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use reins_core::controller::{DecideCall, Decision, FnController};
use reins_core::engine::Engine;
use reins_core::store::Store;
use reins_core::tool::{FnTool, ToolOutput};
use reins_core::workspace::{MemoryWorkspaces, OpenWorkspace, Workspace, WorkspaceProvider};
use reins_protocol::capability::{Capability, CapabilitySet};
use reins_protocol::common::RunStatus;
use reins_protocol::controller::{Action, ControllerEvent};
use reins_protocol::host::{ApprovalResponse, PendingRequest, ResolveResponse};
use reins_protocol::ident::{RunId, WorkspaceId};
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::{json, Value};
use support::*;

fn action(value: Value) -> Action {
    serde_json::from_value(value).unwrap()
}

fn ws(id: &str) -> WorkspaceId {
    id.parse().unwrap()
}

/// A controller that takes `actions` in order, then finishes with what each tool action gave:
/// `{"ok": value}` or `{"code": .., "data": ..}`.
fn script(actions: Vec<Value>) -> FnController {
    FnController::new(move |call: DecideCall| {
        let mut state = call.state.clone();
        let mut seen = state
            .get("seen")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if let ControllerEvent::Tool { result, .. } = &call.event {
            seen.push(match result {
                Ok(output) => json!({"ok": output.value}),
                Err(error) => json!({"code": error.code.as_str(), "data": error.data}),
            });
        }
        let step = state.get("step").and_then(Value::as_u64).unwrap_or(0) as usize;
        state.insert("step".into(), json!(step + 1));
        state.insert("seen".into(), json!(seen));
        let next = actions
            .get(step)
            .cloned()
            .unwrap_or_else(|| json!({"type": "finish", "output": {"seen": seen}}));
        Ok(Decision::new(state, action(next)))
    })
    .with_capabilities(CapabilitySet::base().with(Capability::Workspaces))
}

/// `trial`: forks the call's workspace.
fn trial() -> FnTool {
    FnTool::new(
        spec(
            json!({"name": "trial", "description": "Forks the workspace.", "input_schema": {"type": "object"}, "effects": ["fs.read"], "idempotent": false}),
        ),
        |call, _progress, _cancel| async move {
            let parent = call.workspace.as_ref().unwrap().id().clone();
            let forked = call.forks.unwrap().fork(&parent).await?;
            Ok(ToolOutput::new(json!({"workspace": forked.id()})))
        },
    )
}

/// `discard`: discards `args.target`, or the call's own workspace, as `workspace.discard` does;
/// with `args.fail` it fails after the discard.
fn discard() -> FnTool {
    FnTool::new(
        spec(
            json!({"name": "discard", "description": "Discards a workspace.", "input_schema": {"type": "object", "properties": {"target": {"type": "string"}, "fail": {"type": "boolean"}}, "additionalProperties": false}, "effects": ["fs.write"], "idempotent": true}),
        ),
        |call, _progress, _cancel| async move {
            let target = match call.args.get("target").and_then(Value::as_str) {
                Some(target) => ws(target),
                None => call.workspace.as_ref().unwrap().id().clone(),
            };
            call.discards.unwrap().discard(&target).await?;
            if call.args.get("fail") == Some(&json!(true)) {
                return Err(ErrorObject::new(
                    ErrorCode::ToolFailed,
                    "failed after the discard",
                ));
            }
            Ok(ToolOutput::new(json!({"discarded": target})))
        },
    )
}

/// `read`: the content of shout.py in the call's workspace.
fn read() -> FnTool {
    FnTool::new(
        spec(
            json!({"name": "read", "description": "Reads shout.py.", "input_schema": {"type": "object"}, "effects": ["fs.read"], "idempotent": true}),
        ),
        |call, _progress, _cancel| async move {
            let bytes = call.workspace.unwrap().read("shout.py").await?;
            Ok(ToolOutput::new(json!(String::from_utf8(
                bytes.unwrap_or_default()
            )
            .unwrap())))
        },
    )
}

/// `hold`: does nothing, after an approval (the policy defers it).
fn hold() -> FnTool {
    FnTool::new(
        spec(
            json!({"name": "hold", "description": "Waits for an approval.", "input_schema": {"type": "object"}, "effects": ["fs.read"], "idempotent": true}),
        ),
        |_call, _progress, _cancel| async { Ok(ToolOutput::new(json!("held"))) },
    )
}

/// A provider that records what it is asked to open and otherwise is the harness's.
struct Opens {
    inner: Arc<MemoryWorkspaces>,
    opened: Mutex<Vec<(String, bool)>>,
}

#[async_trait]
impl WorkspaceProvider for Opens {
    async fn open(&self, request: OpenWorkspace) -> Result<Arc<dyn Workspace>, ErrorObject> {
        self.opened
            .lock()
            .unwrap()
            .push((request.id.to_string(), request.reopen));
        self.inner.open(request).await
    }

    async fn discard(&self, run: &RunId, id: &WorkspaceId) -> Result<(), ErrorObject> {
        self.inner.discard(run, id).await
    }

    async fn release_run(&self, run: &RunId) -> Result<bool, ErrorObject> {
        self.inner.release_run(run).await
    }
}

fn engine(harness: &Harness, actions: Vec<Value>, workspaces: Option<Arc<Opens>>) -> Engine {
    let mut builder = harness
        .builder()
        .controller("c", Arc::new(script(actions)))
        .tool(tool(trial()))
        .tool(tool(discard()))
        .tool(tool(read()))
        .tool(tool(hold()));
    if let Some(workspaces) = workspaces {
        builder = builder.workspaces(workspaces as Arc<dyn WorkspaceProvider>);
    }
    builder.build().unwrap()
}

async fn start(engine: &Engine, name: &str) -> RunId {
    let config = config(json!({
        "version": 1, "controller": {"kind": "builtin", "name": "c"},
        "tools": ["trial", "discard", "read", "hold"],
        "policy": {"default": "allow", "rules": [{"tool": "hold", "decision": "defer"}]},
        "grants": ["fs.read", "fs.write"]
    }));
    engine
        .start(start_params(
            name,
            json!({}),
            Some(shout_workspace(&all_grants())),
            config,
        ))
        .await
        .unwrap()
        .run
}

async fn record(harness: &Harness, run: &RunId) -> Value {
    harness.store.load(run).await.unwrap().unwrap().record
}

fn discarded_flags(record: &Value) -> Vec<(String, bool)> {
    record["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .map(|workspace| {
            (
                workspace["id"].as_str().unwrap().to_owned(),
                workspace["discarded"].as_bool().unwrap_or(false),
            )
        })
        .collect()
}

/// The events after the `n`-th `step.decided` (from 0), up to the next one. The decision is the
/// action `read` (a decision names the tool, not the workspace).
fn after_step(events: &[Value], n: usize) -> Vec<&Value> {
    let start = events
        .iter()
        .enumerate()
        .filter(|(_, event)| event["type"] == "step.decided")
        .nth(n)
        .map(|(index, _)| index)
        .unwrap_or_else(|| panic!("no decision {n}: {events:#?}"));
    assert_eq!(
        events[start]["action"],
        json!({"type": "tool", "name": "read"})
    );
    events[start + 1..]
        .iter()
        .take_while(|event| event["type"] != "step.decided")
        .collect()
}

/// The refusal of the `n`-th action, which names the discarded `workspace`: `tool.failed` with
/// `not_found` and `data.workspace` right after the decision, and no policy decision.
fn assert_refused(events: &[Value], n: usize, workspace: &str) {
    let after = after_step(events, n);
    assert_eq!(after[0]["type"], "tool.failed", "{after:#?}");
    assert_eq!(after[0]["error"]["code"], "not_found");
    assert_eq!(after[0]["error"]["data"]["workspace"], workspace);
    assert!(
        after[0]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("discarded"),
        "{after:#?}"
    );
    assert!(
        after.iter().all(|event| event["type"] != "policy.decided"),
        "no policy is asked about a discarded workspace: {after:#?}"
    );
}

async fn approve(engine: &Engine, run: &RunId) {
    assert_eq!(
        settle(engine, run).await.status,
        RunStatus::AwaitingApproval
    );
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

#[tokio::test]
async fn discarding_a_fork_marks_it_and_recovery_skips_it() {
    let harness = Harness::new();
    let actions = vec![
        json!({"type": "tool", "name": "trial", "args": {}}),
        json!({"type": "tool", "name": "read", "args": {}, "workspace": "ws_2"}),
        json!({"type": "tool", "name": "discard", "args": {}, "workspace": "ws_2"}),
        json!({"type": "tool", "name": "read", "args": {}, "workspace": "ws_2"}),
        json!({"type": "tool", "name": "hold", "args": {}}),
        json!({"type": "tool", "name": "read", "args": {}, "workspace": "ws_2"}),
        json!({"type": "tool", "name": "read", "args": {}}),
    ];
    let first = engine(&harness, actions.clone(), None);
    let run = start(&first, "discard-fork").await;
    assert_eq!(
        settle(&first, &run).await.status,
        RunStatus::AwaitingApproval
    );
    // The record marks the fork; the provider left a tombstone and removed the content.
    assert_eq!(
        discarded_flags(&record(&harness, &run).await),
        [("ws_1".to_owned(), false), ("ws_2".to_owned(), true)]
    );
    assert!(harness.workspaces.discarded(&run, &ws("ws_2")));
    assert!(harness.workspaces.get(&run, &ws("ws_2")).is_none());
    assert!(!harness.workspaces.discarded(&run, &ws("ws_1")));
    first.shutdown().await;

    // Another engine recovers the run: it reopens the default workspace only.
    let opens = Arc::new(Opens {
        inner: harness.workspaces.clone(),
        opened: Mutex::default(),
    });
    let second = engine(&harness, actions, Some(opens.clone()));
    approve(&second, &run).await;
    let result = ended(&second, &run).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    let opened = opens.opened.lock().unwrap().clone();
    assert!(
        !opened.is_empty() && opened.iter().all(|open| *open == ("ws_1".to_owned(), true)),
        "only the default workspace is reopened, never the discarded one: {opened:?}"
    );

    let seen = result.output.unwrap()["seen"].clone();
    assert_eq!(seen[0], json!({"ok": {"workspace": "ws_2"}}));
    assert_eq!(seen[1], json!({"ok": SHOUT}));
    assert_eq!(seen[2], json!({"ok": {"discarded": "ws_2"}}));
    for index in [3, 5] {
        assert_eq!(seen[index]["code"], "not_found", "{seen:#}");
        assert_eq!(seen[index]["data"]["workspace"], "ws_2", "{seen:#}");
    }
    assert_eq!(seen[4], json!({"ok": "held"}));
    assert_eq!(
        seen[6],
        json!({"ok": SHOUT}),
        "the default workspace is kept"
    );

    let events = all_events(&second, &run).await;
    assert_refused(&events, 3, "ws_2");
    assert_refused(&events, 5, "ws_2");
    // The discard's own completion carries no revision of the workspace it discarded.
    let completed: Vec<&Value> = events
        .iter()
        .filter(|event| event["type"] == "tool.completed" && event["tool"] == "discard")
        .collect();
    assert_eq!(completed.len(), 1);
    harness.check.assert_clean();
}

#[tokio::test]
async fn a_call_that_failed_after_discarding_leaves_the_workspace_discarded() {
    let harness = Harness::new();
    let actions = vec![
        json!({"type": "tool", "name": "trial", "args": {}}),
        json!({"type": "tool", "name": "discard", "args": {"fail": true}, "workspace": "ws_2"}),
        json!({"type": "tool", "name": "read", "args": {}, "workspace": "ws_2"}),
        json!({"type": "tool", "name": "hold", "args": {}}),
        json!({"type": "tool", "name": "read", "args": {}, "workspace": "ws_2"}),
    ];
    let first = engine(&harness, actions.clone(), None);
    let run = start(&first, "discard-failed").await;
    assert_eq!(
        settle(&first, &run).await.status,
        RunStatus::AwaitingApproval
    );
    // The call failed, so the record does not mark the fork, but the provider discarded it.
    assert_eq!(
        discarded_flags(&record(&harness, &run).await),
        [("ws_1".to_owned(), false), ("ws_2".to_owned(), false)]
    );
    assert!(harness.workspaces.discarded(&run, &ws("ws_2")));
    first.shutdown().await;

    // A recovery reopens the fork and finds what is left of it.
    let second = engine(&harness, actions, None);
    approve(&second, &run).await;
    let result = ended(&second, &run).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    let seen = result.output.unwrap()["seen"].clone();
    assert_eq!(seen[1]["code"], "tool_failed", "{seen:#}");
    for index in [2, 4] {
        assert_eq!(seen[index]["code"], "not_found", "{seen:#}");
        assert_eq!(seen[index]["data"]["workspace"], "ws_2", "{seen:#}");
    }
    let events = all_events(&second, &run).await;
    // Before the recovery and after it.
    assert_refused(&events, 2, "ws_2");
    assert_refused(&events, 4, "ws_2");
    harness.check.assert_clean();
}

#[tokio::test]
async fn the_default_workspace_cannot_be_discarded() {
    let harness = Harness::new();
    let actions = vec![
        json!({"type": "tool", "name": "discard", "args": {}}),
        json!({"type": "tool", "name": "discard", "args": {"target": "ws_9"}}),
        json!({"type": "tool", "name": "read", "args": {}}),
    ];
    let engine = engine(&harness, actions, None);
    let run = start(&engine, "discard-default").await;
    let result = ended(&engine, &run).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    let seen = result.output.unwrap()["seen"].clone();
    assert_eq!(seen[0]["code"], "validation_failed", "{seen:#}");
    assert_eq!(
        seen[0]["data"],
        json!({"stage": "input", "reason": "default_workspace"})
    );
    assert_eq!(seen[1]["code"], "not_found", "{seen:#}");
    assert_eq!(seen[1]["data"]["workspace"], "ws_9");
    assert_eq!(seen[2], json!({"ok": SHOUT}), "the workspace is untouched");
    assert!(!harness.workspaces.discarded(&run, &ws("ws_1")));
    assert_eq!(
        discarded_flags(&record(&harness, &run).await),
        [("ws_1".to_owned(), false)]
    );
    harness.check.assert_clean();
}
