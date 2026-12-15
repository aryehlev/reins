//! The convenience layer: an agent composed from a loop, a model, tools, a policy and a verify
//! requirement, used through `Run` handles only.

mod support;

use std::sync::Arc;

use reins_core::agent::{Agent, AgentConfig, AgentPolicy, Task};
use reins_core::engine::Notification;
use reins_core::ids::SeqIds;
use reins_core::reference::Repair;
use reins_core::store::{MemoryStore, Store};
use reins_core::time::ManualClock;
use reins_core::tool::{ScriptedTool, ToolOutput};
use reins_core::workspace::{MemoryWorkspaces, WorkspaceProvider};
use reins_protocol::common::{EffectClass, IsolationLevel, RunStatus};
use reins_protocol::host::{ApprovalResponse, PendingRequest, ResolveResponse};
use serde_json::{json, Value};
use support::*;

const FAILURE: &str = "test_empty_input: expected '' but got '!'";

fn config(store: MemoryStore, workspaces: Arc<MemoryWorkspaces>) -> AgentConfig {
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
    let policy = serde_json::from_value(json!({"default": "deny", "rules": [{"tool": "check_patch", "paths": ["*.py"], "decision": "defer"}]})).unwrap();
    AgentConfig {
        controller: Arc::new(Repair),
        models: [(
            "coder".to_owned(),
            provider(&[
                ("coder", json!({"patch": FIRST_PATCH})),
                ("coder", json!({"patch": SECOND_PATCH})),
            ]) as _,
        )]
        .into(),
        tools: vec![Arc::new(check)],
        verify: vec!["check_patch".to_owned()],
        policy: AgentPolicy::Rules(policy),
        grants: vec![EffectClass::FsRead, EffectClass::Exec],
        max_steps: Some(24),
        store: Some(Arc::new(store) as Arc<dyn Store>),
        workspaces: Some(workspaces as Arc<dyn WorkspaceProvider>),
        clock: Some(Arc::new(ManualClock::at_example_time())),
        ids: Some(Arc::new(SeqIds::new())),
        isolation: vec![IsolationLevel::None, IsolationLevel::Process],
        ..AgentConfig::default()
    }
}

#[tokio::test]
async fn an_agent_runs_a_task_through_its_run_handle() {
    let agent = Agent::new(config(
        MemoryStore::new(),
        Arc::new(MemoryWorkspaces::new()),
    ))
    .unwrap();
    let config = serde_json::to_value(agent.run_config()).unwrap();
    assert_eq!(
        config["controller"],
        json!({"kind": "builtin", "name": "agent"})
    );
    assert_eq!(config["models"], json!({"coder": {"provider": "coder"}}));
    assert_eq!(config["budget"], json!({"max_steps": 24}));

    let task = Task {
        goal: TASK.to_owned(),
        input: json!({"max_attempts": 2}),
        workspace: Some(shout_workspace(&all_grants())),
    };
    let run = agent.start(task).await.unwrap();
    assert_eq!(run.id().as_str(), "run_1");
    let mut subscription = run.subscribe().await.unwrap();

    // result() returns when the run waits for the host.
    let mut approvals = 0;
    let result = loop {
        let result = run.result().await.unwrap();
        if result.status.is_final() {
            break result;
        }
        assert_eq!(result.status, RunStatus::AwaitingApproval);
        let pending = run.pending().await.unwrap();
        let PendingRequest::Approval(approval) = &pending[0] else {
            panic!("an approval")
        };
        assert_eq!(approval.tool.as_str(), "check_patch");
        run.resolve(
            &approval.id,
            ResolveResponse::Approval(ApprovalResponse::allow()),
        )
        .await
        .unwrap();
        approvals += 1;
    };
    assert_eq!(approvals, 2);
    assert_eq!(result.status, RunStatus::Completed);
    assert_eq!(
        result.output,
        Some(json!({"patch": SECOND_PATCH, "attempts": 2}))
    );
    assert_eq!(result.evidence.len(), 2);

    let page = run.events(0).await.unwrap();
    assert_eq!(
        page.events
            .first()
            .map(|event| serde_json::to_value(event).unwrap()["type"].clone()),
        Some(json!("run.started"))
    );
    let mut seen = 0;
    while let Some(Notification::Event(_)) = subscription.next().await {
        seen += 1;
    }
    assert!(seen as usize >= page.events.len());
}

#[tokio::test]
async fn a_run_handle_outlives_its_agent() {
    let store = MemoryStore::new();
    let workspaces = Arc::new(MemoryWorkspaces::new());
    let first = Agent::new(config(store.clone(), workspaces.clone())).unwrap();
    let task = Task {
        goal: TASK.to_owned(),
        input: json!({"max_attempts": 1}),
        workspace: Some(shout_workspace(&all_grants())),
    };
    let run = first.start(task).await.unwrap();
    let waiting = run.result().await.unwrap();
    assert_eq!(waiting.status, RunStatus::AwaitingApproval);
    let id = run.id().clone();
    drop(run);
    drop(first);

    // Another agent over the same store takes the run over.
    let second = Agent::new(config(store, workspaces)).unwrap();
    let run = second.run(id);
    run.resolve(
        waiting.pending[0].id(),
        ResolveResponse::Approval(ApprovalResponse::deny()),
    )
    .await
    .unwrap();
    let result = run.result().await.unwrap();
    assert_eq!(result.status, RunStatus::Failed);
    assert_eq!(result.error.unwrap().code.as_str(), "blocked");
    assert!(
        run.signal(json!("hello")).await.is_err(),
        "the reference controllers do not take signals"
    );
}

#[tokio::test]
async fn an_invalid_task_input_is_rejected() {
    let agent = Agent::new(AgentConfig::default()).unwrap();
    let task = Task {
        goal: "x".into(),
        input: json!([1, 2]),
        workspace: None,
    };
    let error = agent.start(task).await.unwrap_err();
    assert_eq!(code(&error), "validation_failed");
}
