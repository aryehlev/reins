//! Hosts that authorize automatically, defer and deny every write; the permission order of
//! section 10.4 (earlier denial, grants, policy); a host policy that never answers; isolation
//! the executing engine cannot provide (section 10.12); what an approval is bound to; and an
//! input request that expires while no engine runs (section 10.5).

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reins_core::controller::{DecideCall, Decision, FnController};
use reins_core::engine::Engine;
use reins_core::policy::{FnPolicy, Policy};
use reins_core::tool::{FnTool, ScriptedTool, ToolOutput};
use reins_core::workspace::Workspace;
use reins_protocol::adapter::{PolicyDecision, PolicyQuery};
use reins_protocol::capability::{Capability, CapabilitySet};
use reins_protocol::common::{EffectClass, IsolationLevel, PolicyDecisionKind, RunStatus};
use reins_protocol::controller::{Action, ControllerEvent};
use reins_protocol::host::{ApprovalResponse, InputResponse, ResolveResponse, ResultResult};
use reins_protocol::ident::RunId;
use reins_protocol::ErrorObject;
use serde_json::{json, Value};
use support::*;
use tokio::sync::Notify;

fn action(value: Value) -> Action {
    serde_json::from_value(value).unwrap()
}

fn outcome(event: &ControllerEvent) -> Option<Value> {
    let error = |error: &ErrorObject| {
        let source = error
            .data
            .as_ref()
            .and_then(|data| data.get("source"))
            .cloned()
            .unwrap_or(Value::Null);
        json!({"code": error.code.as_str(), "source": source})
    };
    match event {
        ControllerEvent::Start => None,
        ControllerEvent::Tool {
            result: Ok(output), ..
        } => Some(json!({"value": output.value})),
        ControllerEvent::Tool {
            result: Err(failure),
            ..
        }
        | ControllerEvent::Input {
            result: Err(failure),
        } => Some(error(failure)),
        ControllerEvent::Input { result: Ok(value) } => Some(json!({"input": value})),
        other => Some(json!({"event": other.event_type()})),
    }
}

/// Perform `actions` in order, recording the outcome of each; then finish with the outcomes.
fn sequence(actions: Vec<Value>) -> FnController {
    FnController::new(move |call: DecideCall| -> Result<Decision, ErrorObject> {
        let mut state = call.state.clone();
        let mut outcomes = state.get("outcomes").cloned().unwrap_or_else(|| json!([]));
        if let Some(outcome) = outcome(&call.event) {
            outcomes.as_array_mut().unwrap().push(outcome);
        }
        let done = outcomes.as_array().unwrap().len();
        state.insert("outcomes".into(), outcomes.clone());
        let next = actions
            .get(done)
            .cloned()
            .unwrap_or_else(|| json!({"type": "finish", "output": {"outcomes": outcomes}}));
        Ok(Decision::new(state, action(next)))
    })
}

fn patch(text: &str) -> Value {
    json!({"type": "tool", "name": "apply_patch", "args": {"patch": text}})
}

fn read() -> Value {
    json!({"type": "tool", "name": "read", "args": {}})
}

fn read_tool() -> ScriptedTool {
    ScriptedTool::new("read", vec![EffectClass::FsRead], true)
        .then(ToolOutput::new(json!({"read": true})))
}

fn host_config(grants: &[&str]) -> reins_protocol::config::RunConfig {
    config(json!({
        "version": 1, "controller": {"kind": "builtin", "name": "c"}, "tools": ["apply_patch", "read"],
        "policy": {"kind": "host", "name": "host"}, "grants": grants
    }))
}

/// A host policy made of a function that also records every query.
fn recording(
    decide: impl Fn(&PolicyQuery) -> PolicyDecision + Send + Sync + 'static,
) -> (Arc<dyn Policy>, Arc<Mutex<Vec<PolicyQuery>>>) {
    let queries: Arc<Mutex<Vec<PolicyQuery>>> = Arc::default();
    let seen = queries.clone();
    let policy = FnPolicy(move |query: &PolicyQuery| {
        seen.lock().unwrap().push(query.clone());
        decide(query)
    });
    (Arc::new(policy), queries)
}

fn decision(kind: PolicyDecisionKind, reason: &str, deadline_ms: Option<u64>) -> PolicyDecision {
    PolicyDecision {
        decision: kind,
        reason: Some(reason.to_owned()),
        deadline_ms,
    }
}

fn outcomes(result: &ResultResult) -> Vec<Value> {
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    result.output.as_ref().unwrap()["outcomes"]
        .as_array()
        .unwrap()
        .clone()
}

async fn start(
    engine: &Engine,
    run: &str,
    workspace_grants: &[EffectClass],
    config: reins_protocol::config::RunConfig,
) -> RunId {
    engine
        .start(start_params(
            run,
            json!({}),
            Some(shout_workspace(workspace_grants)),
            config,
        ))
        .await
        .unwrap()
        .run
}

async fn workspace(harness: &Harness, run: &RunId) -> Arc<dyn Workspace> {
    harness
        .workspaces
        .get(run, &"ws_1".parse().unwrap())
        .unwrap()
}

// ---------------------------------------------------------------------------------------------
// Three hosts

#[tokio::test]
async fn a_host_that_authorizes_automatically_runs_every_call_without_a_request() {
    let harness = Harness::new();
    let (policy, queries) = recording(|_| decision(PolicyDecisionKind::Allow, "trusted", None));
    let patcher = Counting::new(apply_patch_tool());
    let engine = harness
        .builder()
        .controller("c", controller(sequence(vec![patch(SECOND_PATCH), read()])))
        .tool(tool(patcher.share()))
        .tool(tool(read_tool()))
        .policy("host", policy)
        .build()
        .unwrap();
    let run = start(
        &engine,
        "auto",
        &all_grants(),
        host_config(&["fs.read", "fs.write"]),
    )
    .await;
    let result = ended(&engine, &run).await;
    assert_eq!(outcomes(&result).len(), 2);
    assert!(outcomes(&result)[0].get("value").is_some(), "{result:?}");
    assert_eq!(patcher.executions(), 1);
    assert!(file(&harness, &run, "shout.py")
        .await
        .unwrap()
        .contains("if not text"));

    let events = all_events(&engine, &run).await;
    assert_eq!(count(&events, "approval.requested"), 0);
    let decided: Vec<&Value> = events
        .iter()
        .filter(|event| event["type"] == "policy.decided")
        .collect();
    assert_eq!(
        decided
            .iter()
            .map(|event| event["decision"].clone())
            .collect::<Vec<_>>(),
        [json!("allow"), json!("allow")]
    );

    // The host saw everything the approval would be bound to.
    let queries = queries.lock().unwrap().clone();
    assert_eq!(queries.len(), 2);
    let first = &queries[0];
    assert_eq!(first.tool.as_str(), "apply_patch");
    assert_eq!(first.effects, [EffectClass::FsWrite]);
    assert_eq!(first.paths.as_deref(), Some(&["shout.py".to_owned()][..]));
    assert_eq!(
        first
            .workspace_revision
            .as_ref()
            .map(|revision| revision.as_str()),
        Some(shout_revision(SHOUT).as_str())
    );
    assert!(
        first.patch_ref.is_some(),
        "a patch is stored before the host is asked"
    );
    assert_eq!(first.args_hash, reins_core::hash::args_hash(&first.args));
    harness.check.assert_clean();
}

#[tokio::test]
async fn a_host_that_defers_writes_gets_a_bound_request_with_its_deadline() {
    let harness = Harness::new();
    let (policy, _) = recording(|query| {
        if query.effects.contains(&EffectClass::FsWrite) {
            decision(PolicyDecisionKind::Defer, "a person decides", Some(5000))
        } else {
            decision(PolicyDecisionKind::Allow, "read-only", None)
        }
    });
    let patcher = Counting::new(apply_patch_tool());
    let engine = harness
        .builder()
        .controller("c", controller(sequence(vec![read(), patch(SECOND_PATCH)])))
        .tool(tool(patcher.share()))
        .tool(tool(read_tool()))
        .policy("host", policy)
        .build()
        .unwrap();
    let run = start(
        &engine,
        "deferring",
        &all_grants(),
        host_config(&["fs.read", "fs.write"]),
    )
    .await;
    let waiting = settle(&engine, &run).await;
    assert_eq!(waiting.status, RunStatus::AwaitingApproval);
    let events = all_events(&engine, &run).await;
    let requested = events
        .iter()
        .find(|event| event["type"] == "approval.requested")
        .unwrap();
    // Section 10.4: the event states the whole binding.
    for member in [
        "effect",
        "args_hash",
        "effects",
        "workspace",
        "workspace_revision",
        "paths",
        "base_hashes",
        "patch_ref",
    ] {
        assert!(
            requested.get(member).is_some_and(|value| !value.is_null()),
            "approval.requested lacks {member}: {requested}"
        );
    }
    assert!(requested.get("args").is_some() || requested.get("args_ref").is_some());
    assert!(requested["expires_at"].as_str().is_some(), "{requested}");
    assert_eq!(
        patcher.executions(),
        0,
        "nothing executes before the host answers"
    );

    let request = waiting.pending[0].id().clone();
    harness.clock.advance(4999);
    engine
        .resolve(
            &run,
            &request,
            ResolveResponse::Approval(ApprovalResponse::allow()),
        )
        .await
        .unwrap();
    let result = ended(&engine, &run).await;
    assert_eq!(outcomes(&result).len(), 2);
    assert_eq!(patcher.executions(), 1);
    harness.check.assert_clean();
}

#[tokio::test]
async fn a_host_that_denies_every_write_leaves_the_workspace_untouched() {
    let harness = Harness::new();
    let (policy, queries) = recording(|query| {
        if query.effects.contains(&EffectClass::FsWrite) {
            decision(PolicyDecisionKind::Deny, "no writes", None)
        } else {
            decision(PolicyDecisionKind::Allow, "read-only", None)
        }
    });
    let patcher = Counting::new(apply_patch_tool());
    let actions = vec![
        patch(SECOND_PATCH),
        patch(FIRST_PATCH),
        patch(SECOND_PATCH),
        read(),
    ];
    let engine = harness
        .builder()
        .controller("c", controller(sequence(actions)))
        .tool(tool(patcher.share()))
        .tool(tool(read_tool()))
        .policy("host", policy)
        .build()
        .unwrap();
    let run = start(
        &engine,
        "read-only",
        &all_grants(),
        host_config(&["fs.read", "fs.write"]),
    )
    .await;
    let result = ended(&engine, &run).await;
    let outcomes = outcomes(&result);
    assert_eq!(
        outcomes,
        [
            json!({"code": "denied", "source": "policy"}),
            json!({"code": "denied", "source": "policy"}),
            json!({"code": "denied", "source": "previous"}),
            json!({"value": {"read": true}}),
        ]
    );
    assert_eq!(patcher.executions(), 0);
    assert_eq!(
        queries.lock().unwrap().len(),
        3,
        "a repeated denied call is not asked about again"
    );
    assert_eq!(file(&harness, &run, "shout.py").await.unwrap(), SHOUT);
    assert_eq!(
        workspace(&harness, &run).await.revision().await.unwrap(),
        shout_revision(SHOUT)
    );
    let events = all_events(&engine, &run).await;
    assert_eq!(count(&events, "tool.started"), 1, "only the read ran");
    harness.check.assert_clean();
}

/// A host policy that never answers.
struct Silent {
    asked: Arc<Notify>,
}

#[async_trait::async_trait]
impl Policy for Silent {
    async fn decide(&self, _query: PolicyQuery) -> PolicyDecision {
        self.asked.notify_one();
        std::future::pending().await
    }
}

#[tokio::test]
async fn a_host_policy_that_does_not_answer_denies_at_the_deadline() {
    let harness = Harness::new();
    let asked = Arc::new(Notify::new());
    let patcher = Counting::new(apply_patch_tool());
    let engine = harness
        .builder()
        .controller("c", controller(sequence(vec![patch(SECOND_PATCH)])))
        .tool(tool(patcher.share()))
        .tool(tool(read_tool()))
        .policy(
            "host",
            Arc::new(Silent {
                asked: asked.clone(),
            }),
        )
        .build()
        .unwrap();
    let run = start(
        &engine,
        "silent-host",
        &all_grants(),
        host_config(&["fs.read", "fs.write"]),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(5), asked.notified())
        .await
        .unwrap();
    harness.clock.advance(29_999);
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(
        engine.result(&run, None).await.unwrap().status,
        RunStatus::Running,
        "still waiting for the host"
    );
    harness.clock.advance(1);
    let result = ended(&engine, &run).await;
    assert_eq!(
        outcomes(&result),
        [json!({"code": "denied", "source": "policy"})]
    );
    assert_eq!(patcher.executions(), 0, "no answer means deny");
    let events = all_events(&engine, &run).await;
    let decided = events
        .iter()
        .find(|event| event["type"] == "policy.decided")
        .unwrap();
    assert_eq!(decided["decision"], "deny");
    harness.check.assert_clean();
}

#[tokio::test]
async fn grants_are_checked_before_the_host_is_asked() {
    for (name, run_grants, workspace_grants) in [
        ("run-grants", vec!["fs.read"], all_grants()),
        (
            "workspace-grants",
            vec!["fs.read", "fs.write"],
            vec![EffectClass::FsRead],
        ),
    ] {
        let harness = Harness::new();
        let (policy, queries) =
            recording(|_| decision(PolicyDecisionKind::Allow, "anything goes", None));
        let patcher = Counting::new(apply_patch_tool());
        let engine = harness
            .builder()
            .controller("c", controller(sequence(vec![patch(SECOND_PATCH), read()])))
            .tool(tool(patcher.share()))
            .tool(tool(read_tool()))
            .policy("host", policy)
            .build()
            .unwrap();
        let run = start(&engine, name, &workspace_grants, host_config(&run_grants)).await;
        let result = ended(&engine, &run).await;
        assert_eq!(
            outcomes(&result),
            [
                json!({"code": "denied", "source": "grants"}),
                json!({"value": {"read": true}})
            ],
            "{name}"
        );
        assert_eq!(patcher.executions(), 0);
        let asked: Vec<String> = queries
            .lock()
            .unwrap()
            .iter()
            .map(|query| query.tool.to_string())
            .collect();
        assert_eq!(
            asked,
            ["read"],
            "{name}: a policy cannot widen the grants, so it is not asked"
        );
        harness.check.assert_clean();
    }
}

// ---------------------------------------------------------------------------------------------
// Isolation

fn sandboxed(executions: Arc<AtomicUsize>) -> FnTool {
    let declaration = spec(json!({
        "name": "sandboxed", "description": "Needs process isolation.", "input_schema": {"type": "object"},
        "effects": ["exec"], "idempotent": true, "isolation": "process"
    }));
    FnTool::new(declaration, move |_call, _progress, _cancel| {
        let executions = executions.clone();
        async move {
            executions.fetch_add(1, Ordering::SeqCst);
            Ok(ToolOutput::new(json!({"ran": true})))
        }
    })
}

fn isolation_config(policy: &str) -> reins_protocol::config::RunConfig {
    config(
        json!({"version": 1, "controller": {"kind": "builtin", "name": "c"}, "tools": ["sandboxed"], "policy": {"default": policy}, "grants": ["exec"]}),
    )
}

#[tokio::test]
async fn a_tool_that_needs_isolation_this_engine_lacks_never_runs() {
    let harness = Harness::new();
    let executions = Arc::new(AtomicUsize::new(0));
    let engine = harness
        .builder()
        .isolation(&[IsolationLevel::None])
        .controller(
            "c",
            controller(sequence(vec![
                json!({"type": "tool", "name": "sandboxed", "args": {}}),
            ])),
        )
        .tool(tool(sandboxed(executions.clone())))
        .build()
        .unwrap();
    let run = start(
        &engine,
        "no-isolation",
        &all_grants(),
        isolation_config("allow"),
    )
    .await;
    let result = ended(&engine, &run).await;
    assert_eq!(
        outcomes(&result),
        [json!({"code": "isolation_unavailable", "source": null})]
    );
    assert_eq!(executions.load(Ordering::SeqCst), 0);
    let events = all_events(&engine, &run).await;
    assert_eq!(count(&events, "tool.started"), 0);
    assert_eq!(
        count(&events, "policy.decided"),
        0,
        "a disabled operation is not put to the policy"
    );
    harness.check.assert_clean();
}

#[tokio::test]
async fn an_approval_resolved_on_an_engine_without_the_isolation_does_not_run_the_tool() {
    let harness = Harness::new();
    let executions = Arc::new(AtomicUsize::new(0));
    let build = |levels: &[IsolationLevel]| {
        harness
            .builder()
            .isolation(levels)
            .controller(
                "c",
                controller(sequence(vec![
                    json!({"type": "tool", "name": "sandboxed", "args": {}}),
                ])),
            )
            .tool(tool(sandboxed(executions.clone())))
            .build()
            .unwrap()
    };
    let capable = build(&[IsolationLevel::None, IsolationLevel::Process]);
    let run = start(
        &capable,
        "moved-isolation",
        &all_grants(),
        isolation_config("defer"),
    )
    .await;
    let waiting = settle(&capable, &run).await;
    assert_eq!(waiting.status, RunStatus::AwaitingApproval);
    let request = waiting.pending[0].id().clone();
    drop(capable);

    // The approval arrives at an engine on a machine that cannot isolate processes.
    let plain = build(&[IsolationLevel::None]);
    plain
        .resolve(
            &run,
            &request,
            ResolveResponse::Approval(ApprovalResponse::allow()),
        )
        .await
        .unwrap();
    let result = ended(&plain, &run).await;
    assert_eq!(
        outcomes(&result),
        [json!({"code": "isolation_unavailable", "source": null})]
    );
    assert_eq!(
        executions.load(Ordering::SeqCst),
        0,
        "an approval does not lift the isolation requirement"
    );
    harness.check.assert_clean();
}

/// A tool whose server reports the isolation levels it is contained at (`Tool::contained`).
struct Contained {
    inner: FnTool,
    levels: Option<Vec<IsolationLevel>>,
}

#[async_trait::async_trait]
impl reins_core::tool::Tool for Contained {
    fn spec(&self) -> reins_protocol::common::ToolSpec {
        self.inner.spec()
    }

    fn contained(&self) -> Option<Vec<IsolationLevel>> {
        self.levels.clone()
    }

    async fn invoke(
        &self,
        call: reins_core::tool::ToolCall,
        progress: reins_core::call::ProgressSink,
        cancel: reins_core::call::CancelToken,
    ) -> Result<ToolOutput, ErrorObject> {
        self.inner.invoke(call, progress, cancel).await
    }
}

/// The error of the one `tool.failed` event of `run`.
async fn tool_failure(engine: &Engine, run: &RunId) -> Value {
    let events = all_events(engine, run).await;
    let failed: Vec<&Value> = events
        .iter()
        .filter(|event| event["type"] == "tool.failed")
        .collect();
    assert_eq!(failed.len(), 1, "{events:?}");
    failed[0]["error"].clone()
}

/// Run the tool `sandboxed` (requires `process`) once on an engine whose machine provides
/// `machine`, served by a process contained at `contained`; the error it failed with, if any.
async fn isolation_outcome(
    machine: &[IsolationLevel],
    contained: Option<Vec<IsolationLevel>>,
) -> (Vec<Value>, usize, Option<Value>) {
    let harness = Harness::new();
    let executions = Arc::new(AtomicUsize::new(0));
    let engine = harness
        .builder()
        .isolation(machine)
        .controller(
            "c",
            controller(sequence(vec![
                json!({"type": "tool", "name": "sandboxed", "args": {}}),
            ])),
        )
        .tool(Arc::new(Contained {
            inner: sandboxed(executions.clone()),
            levels: contained,
        }))
        .build()
        .unwrap();
    let run = start(
        &engine,
        "contained",
        &all_grants(),
        isolation_config("allow"),
    )
    .await;
    let result = ended(&engine, &run).await;
    let events = all_events(&engine, &run).await;
    let failure = (count(&events, "tool.failed") > 0).then_some(());
    let error = match failure {
        Some(()) => Some(tool_failure(&engine, &run).await),
        None => None,
    };
    assert_eq!(
        count(&events, "policy.decided"),
        usize::from(error.is_none()),
        "a disabled operation is not put to the policy"
    );
    harness.check.assert_clean();
    (outcomes(&result), executions.load(Ordering::SeqCst), error)
}

#[tokio::test]
async fn a_tool_that_is_not_contained_is_disabled_with_reason_not_contained() {
    use IsolationLevel::{None as Plain, Process};
    // The machine provides `process`, but the process that serves the tool is not contained.
    let (outcomes, executions, error) =
        isolation_outcome(&[Plain, Process], Some(vec![Plain])).await;
    assert_eq!(
        outcomes,
        [json!({"code": "isolation_unavailable", "source": null})]
    );
    assert_eq!(executions, 0, "a tool that is not contained never runs");
    let error = error.unwrap();
    assert_eq!(
        error["data"],
        json!({"tool": "sandboxed", "isolation": "process", "reason": "not_contained"}),
        "{error}"
    );

    // A server contained at the level runs the tool; so does one that leaves it to the machine.
    for contained in [Some(vec![Plain, Process]), None] {
        let (outcomes, executions, error) =
            isolation_outcome(&[Plain, Process], contained.clone()).await;
        assert_eq!(outcomes, [json!({"value": {"ran": true}})], "{contained:?}");
        assert_eq!(executions, 1, "{contained:?}");
        assert_eq!(error, None);
    }
}

#[tokio::test]
async fn machine_reason_is_kept_for_unavailable_levels() {
    use IsolationLevel::{None as Plain, Process};
    // A machine without the level gives `machine`, whatever the server says.
    for contained in [None, Some(vec![Plain, Process]), Some(vec![Plain])] {
        let (outcomes, executions, error) = isolation_outcome(&[Plain], contained.clone()).await;
        assert_eq!(
            outcomes,
            [json!({"code": "isolation_unavailable", "source": null})],
            "{contained:?}"
        );
        assert_eq!(executions, 0);
        assert_eq!(
            error.unwrap()["data"],
            json!({"tool": "sandboxed", "isolation": "process", "reason": "machine"}),
            "{contained:?}"
        );
    }
}

/// A provider that refuses every kind of workspace without saying why.
struct NoWorkspaces;

#[async_trait::async_trait]
impl reins_core::workspace::WorkspaceProvider for NoWorkspaces {
    async fn open(
        &self,
        _request: reins_core::workspace::OpenWorkspace,
    ) -> Result<Arc<dyn Workspace>, ErrorObject> {
        Err(ErrorObject::new(
            reins_protocol::ErrorCode::IsolationUnavailable,
            "no workspaces here",
        ))
    }
}

#[tokio::test]
async fn a_start_with_an_unavailable_workspace_kind_says_workspace() {
    // The memory provider names the reason itself; for a provider that does not, the engine
    // adds it (sections 4.3 and 8.3, revision 1.4).
    for silent in [false, true] {
        let harness = Harness::new();
        let mut builder = harness
            .builder()
            .controller("c", controller(sequence(vec![])));
        if silent {
            builder = builder.workspaces(Arc::new(NoWorkspaces));
        }
        let engine = builder.build().unwrap();
        let mut workspace = shout_workspace(&all_grants());
        workspace.kind = reins_protocol::common::WorkspaceKind::Disposable;
        let error = engine
            .start(start_params(
                "no-kind",
                json!({}),
                Some(workspace),
                config(json!({"version": 1, "controller": {"kind": "builtin", "name": "c"}})),
            ))
            .await
            .unwrap_err();
        assert_eq!(
            error.code(),
            &reins_protocol::ErrorCode::IsolationUnavailable,
            "{error}"
        );
        assert_eq!(error.data_member("reason").unwrap(), "workspace", "{error}");
        assert_eq!(error.data_member("tool"), None);
        assert_eq!(error.data_member("isolation"), None);
    }
}

// ---------------------------------------------------------------------------------------------
// What an approval is bound to

fn deferred_config(tools: &[&str]) -> reins_protocol::config::RunConfig {
    config(
        json!({"version": 1, "controller": {"kind": "builtin", "name": "c"}, "tools": tools, "policy": {"default": "defer"}, "grants": ["fs.read", "fs.write", "exec"]}),
    )
}

async fn approve_after(
    harness: &Harness,
    engine: &Engine,
    run: &RunId,
    edit: impl AsyncFnOnce(Arc<dyn Workspace>),
) -> Result<(), reins_core::Error> {
    let waiting = settle(engine, run).await;
    assert_eq!(waiting.status, RunStatus::AwaitingApproval);
    let request = waiting.pending[0].id().clone();
    edit(workspace(harness, run).await).await;
    engine
        .resolve(
            run,
            &request,
            ResolveResponse::Approval(ApprovalResponse::allow()),
        )
        .await
        .map(|_| ())
}

#[tokio::test]
async fn an_approved_patch_is_bound_to_its_files_not_to_the_rest_of_the_workspace() {
    let harness = Harness::new();
    let patcher = Counting::new(apply_patch_tool());
    let engine = harness
        .builder()
        .controller("c", controller(sequence(vec![patch(SECOND_PATCH)])))
        .tool(tool(patcher.share()))
        .build()
        .unwrap();
    let run = start(
        &engine,
        "unrelated-change",
        &all_grants(),
        deferred_config(&["apply_patch"]),
    )
    .await;
    approve_after(
        &harness,
        &engine,
        &run,
        async |workspace: Arc<dyn Workspace>| {
            workspace
                .write("NOTES.md", Some(b"unrelated\n".to_vec()))
                .await
                .unwrap();
        },
    )
    .await
    .unwrap();
    let result = ended(&engine, &run).await;
    assert!(outcomes(&result)[0].get("value").is_some(), "{result:?}");
    assert_eq!(patcher.executions(), 1);
    assert!(file(&harness, &run, "shout.py")
        .await
        .unwrap()
        .contains("if not text"));
    assert_eq!(
        file(&harness, &run, "NOTES.md").await.unwrap(),
        "unrelated\n"
    );
    harness.check.assert_clean();
}

#[tokio::test]
async fn a_file_changed_and_changed_back_keeps_the_approval() {
    let harness = Harness::new();
    let patcher = Counting::new(apply_patch_tool());
    let engine = harness
        .builder()
        .controller("c", controller(sequence(vec![patch(SECOND_PATCH)])))
        .tool(tool(patcher.share()))
        .build()
        .unwrap();
    let run = start(
        &engine,
        "changed-back",
        &all_grants(),
        deferred_config(&["apply_patch"]),
    )
    .await;
    approve_after(
        &harness,
        &engine,
        &run,
        async |workspace: Arc<dyn Workspace>| {
            workspace
                .write(
                    "shout.py",
                    Some(b"def shout(text):\n    return text\n".to_vec()),
                )
                .await
                .unwrap();
            workspace
                .write("shout.py", Some(SHOUT.as_bytes().to_vec()))
                .await
                .unwrap();
        },
    )
    .await
    .unwrap();
    let result = ended(&engine, &run).await;
    assert!(
        outcomes(&result)[0].get("value").is_some(),
        "the digest is what is bound: {result:?}"
    );
    assert_eq!(patcher.executions(), 1);
    harness.check.assert_clean();
}

#[tokio::test]
async fn an_approval_without_base_hashes_is_bound_to_the_workspace_revision() {
    let harness = Harness::new();
    let tests = Counting::new(
        ScriptedTool::new(
            "run_tests",
            vec![EffectClass::FsRead, EffectClass::Exec],
            true,
        )
        .then(ToolOutput::new(json!({"passed": true}))),
    );
    let action = json!({"type": "tool", "name": "run_tests", "args": {}});
    let engine = harness
        .builder()
        .controller("c", controller(sequence(vec![action])))
        .tool(tool(tests.share()))
        .build()
        .unwrap();
    let run = start(
        &engine,
        "revision-bound",
        &all_grants(),
        deferred_config(&["run_tests"]),
    )
    .await;
    let answer = approve_after(
        &harness,
        &engine,
        &run,
        async |workspace: Arc<dyn Workspace>| {
            workspace
                .write("NOTES.md", Some(b"any change\n".to_vec()))
                .await
                .unwrap();
        },
    )
    .await;
    // The engine may notice when the response arrives (SHOULD) or right before execution (MUST).
    if let Err(error) = answer {
        assert_eq!(code(&error), "request_not_pending", "{error}");
    }
    let result = ended(&engine, &run).await;
    assert_eq!(
        outcomes(&result),
        [json!({"code": "request_invalidated", "source": null})]
    );
    assert_eq!(
        tests.executions(),
        0,
        "the tests would have run against a revision nobody approved"
    );
    harness.check.assert_clean();
}

// ---------------------------------------------------------------------------------------------
// Input requests

#[tokio::test]
async fn an_input_request_that_expires_while_no_engine_runs_expires_on_recovery() {
    let harness = Harness::new();
    let capabilities = CapabilitySet::base().with(Capability::Input);
    let build = || {
        let ask = sequence(vec![
            json!({"type": "input", "prompt": "Which file?", "deadline_ms": 1000}),
        ])
        .with_capabilities(capabilities);
        harness
            .builder()
            .controller("c", controller(ask))
            .build()
            .unwrap()
    };
    let first = build();
    let run = first
        .start(start_params(
            "input-expiry",
            json!({}),
            None,
            config(json!({"version": 1, "controller": {"kind": "builtin", "name": "c"}})),
        ))
        .await
        .unwrap()
        .run;
    let waiting = settle(&first, &run).await;
    assert_eq!(waiting.status, RunStatus::AwaitingInput);
    let request = waiting.pending[0].id().clone();
    drop(first);
    harness.clock.advance(5000);

    let second = build();
    let late = second
        .resolve(
            &run,
            &request,
            ResolveResponse::Input(InputResponse::new(json!("shout.py"))),
        )
        .await
        .unwrap_err();
    assert_eq!(code(&late), "request_not_pending", "{late}");
    let result = ended(&second, &run).await;
    assert_eq!(
        outcomes(&result),
        [json!({"code": "request_expired", "source": null})]
    );
    let events = all_events(&second, &run).await;
    assert_eq!(count(&events, "input.expired"), 1);
    assert_eq!(count(&events, "input.resolved"), 0);
    harness.check.assert_clean();
}

/// A patch tool that can tell what is no patch, and counts what it applies.
struct Strict(Arc<AtomicUsize>);

#[async_trait::async_trait]
impl reins_core::tool::Tool for Strict {
    fn spec(&self) -> reins_protocol::common::ToolSpec {
        let mut spec = apply_patch_tool().spec();
        spec.output_schema = None;
        spec
    }

    fn check(&self, args: &serde_json::Map<String, Value>) -> Result<(), ErrorObject> {
        match args["patch"].as_str() {
            Some("not a patch") => Err(reins_core::error::errors::validation_failed_at(
                "input",
                "/patch",
                "patch is not a diff",
            )),
            Some("not mine to judge") => Err(ErrorObject::new(
                reins_protocol::ErrorCode::Denied,
                "a tool denies nothing",
            )),
            _ => Ok(()),
        }
    }

    fn paths(&self, args: &serde_json::Map<String, Value>) -> Option<Vec<String>> {
        self.check(args).ok().map(|()| vec!["shout.py".to_owned()])
    }

    async fn invoke(
        &self,
        _call: reins_core::tool::ToolCall,
        _progress: reins_core::call::ProgressSink,
        _cancel: reins_core::call::CancelToken,
    ) -> Result<ToolOutput, ErrorObject> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(ToolOutput::new(json!({"applied": true})))
    }
}

/// What the tool itself refuses in the arguments comes before the policy, which would answer
/// `denied` or ask for an approval, and after the grants.
#[tokio::test]
async fn a_tool_refuses_wrong_arguments_before_the_policy_is_asked() {
    let applied = Arc::new(AtomicUsize::new(0));
    let (host, queries) = recording(|_| decision(PolicyDecisionKind::Allow, "", None));
    let patches = ["not a patch", "not mine to judge", "a patch"].map(patch);
    let engine = Harness::new()
        .builder()
        .controller("c", controller(sequence(patches.to_vec())))
        .tool(tool(Strict(applied.clone())))
        .tool(tool(read_tool()))
        .policy("host", host)
        .build()
        .unwrap();
    let grants = ["fs.read", "fs.write"];
    let run = start(&engine, "strict", &all_grants(), host_config(&grants)).await;
    let result = ended(&engine, &run).await;
    assert_eq!(
        outcomes(&result),
        [
            json!({"code": "validation_failed", "source": null}),
            json!({"code": "tool_failed", "source": null}),
            json!({"value": {"applied": true}}),
        ]
    );
    assert_eq!(queries.lock().unwrap().len(), 1, "only the usable patch");
    assert_eq!(applied.load(Ordering::SeqCst), 1);

    // A call that no grant covers learns only that.
    let read_only = host_config(&["fs.read"]);
    let run = start(&engine, "read-only", &all_grants(), read_only).await;
    let result = ended(&engine, &run).await;
    assert_eq!(
        outcomes(&result),
        vec![json!({"code": "denied", "source": "grants"}); 3]
    );
}
