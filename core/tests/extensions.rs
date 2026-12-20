//! Where a run's extensions come from and what they are given (specification sections 7.8, 8.12,
//! 9, 10.4 and 10.10): controllers built from `config.controller.options`, a resolver that serves
//! a worker controller, the processes of `config.workers` and tools, providers and policies that
//! are not registered statically (at start and again at recovery in another engine), the default
//! context builder, the run's workspaces for a builder, a patch a host policy can read while it
//! decides, a patch applied only on the content it was authorized for, and the agent layer's
//! model bindings with fallback.

mod support;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use async_trait::async_trait;
use reins_core::agent::{Agent, AgentConfig, Task as AgentTask};
use reins_core::call::{CancelToken, ProgressSink};
use reins_core::context::{AssembledContext, ContextBuilder, ContextRequest};
use reins_core::controller::{Controller, ControllerFactory, DecideCall, Decision, FnController};
use reins_core::engine::Engine;
use reins_core::extensions::{Extensions, RunInfo};
use reins_core::model::{ModelProvider, ScriptedProvider, ScriptedResponse};
use reins_core::policy::{FnPolicy, Policy};
use reins_core::reference::OnePass;
use reins_core::store::Store;
use reins_core::tool::{FnTool, Tool, ToolCall, ToolOutput};
use reins_core::workspace::{MemoryWorkspaces, Workspace};
use reins_protocol::adapter::{PolicyDecision, PolicyQuery};
use reins_protocol::common::{BaseHashes, PolicyDecisionKind, RunStatus, ToolSpec};
use reins_protocol::config::{ControllerKind, ModelBinding};
use reins_protocol::controller::{Action, ControllerEvent};
use reins_protocol::host::{ApprovalResponse, PendingRequest, ResolveResponse};
use reins_protocol::ident::{Name, RunId};
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::{json, Map, Value};
use support::*;

type Options = Map<String, Value>;

fn action(value: Value) -> Action {
    serde_json::from_value(value).unwrap()
}

/// Ask for one tool, then finish with the value or the error code it got.
fn one_tool(
    name: &'static str,
    args: Value,
) -> impl Fn(DecideCall) -> Result<Decision, ErrorObject> + Send + Sync + 'static {
    move |call: DecideCall| {
        let next = match &call.event {
            ControllerEvent::Start => json!({"type": "tool", "name": name, "args": args}),
            ControllerEvent::Tool {
                result: Ok(output), ..
            } => json!({"type": "finish", "output": {"value": output.value}}),
            ControllerEvent::Tool {
                result: Err(error), ..
            } => json!({"type": "finish", "output": {"code": error.code.as_str()}}),
            other => {
                json!({"type": "fail", "error": {"code": "internal", "message": format!("unexpected {}", other.event_type())}})
            }
        };
        Ok(Decision::new(call.state, action(next)))
    }
}

fn noop(name: &str) -> FnTool {
    FnTool::new(
        spec(
            json!({"name": name, "description": "Does nothing.", "input_schema": {"type": "object"}, "effects": [], "idempotent": true}),
        ),
        |_call, _progress, _cancel| async { Ok(ToolOutput::new(json!("ok"))) },
    )
}

fn allow() -> ResolveResponse {
    ResolveResponse::Approval(ApprovalResponse::allow())
}

async fn approval(engine: &Engine, run: &RunId) -> reins_protocol::ident::RequestId {
    assert_eq!(
        settle(engine, run).await.status,
        RunStatus::AwaitingApproval
    );
    let pending = engine.pending(run).await.unwrap();
    let PendingRequest::Approval(approval) = &pending[0] else {
        panic!("an approval")
    };
    approval.id.clone()
}

// ---------------------------------------------------------------------------------------------
// Controller options

/// `config.controller.options` reaches a built-in controller when it is constructed (section 9):
/// when the run starts, and again when another engine recovers it. Options the factory refuses
/// refuse the run at `start`.
#[tokio::test]
async fn a_controller_is_constructed_from_its_options_at_start_and_at_recovery() {
    let harness = Harness::new();
    let built: Arc<Mutex<Vec<Option<Options>>>> = Arc::default();
    let factory: Arc<ControllerFactory> = {
        let built = built.clone();
        Arc::new(move |options: Option<&Map<String, Value>>| -> Result<Arc<dyn Controller>, ErrorObject> {
            built.lock().unwrap().push(options.cloned());
            let limit = options
                .and_then(|options| options.get("max_repairs"))
                .and_then(Value::as_u64)
                .ok_or_else(|| ErrorObject::new(ErrorCode::ValidationFailed, "max_repairs is required"))?;
            Ok(Arc::new(FnController::new(move |call: DecideCall| {
                let next = match &call.event {
                    ControllerEvent::Start => json!({"type": "tool", "name": "t", "args": {}}),
                    _ => json!({"type": "finish", "output": {"max_repairs": limit}}),
                };
                Ok(Decision::new(call.state, action(next)))
            })))
        })
    };
    let engine = || {
        harness
            .builder()
            .controller_factory("coding.repair", factory.clone())
            .tool(tool(noop("t")))
            .build()
            .unwrap()
    };
    let config = |options: Value| {
        config(
            json!({"version": 1, "controller": {"kind": "builtin", "name": "coding.repair", "options": options}, "tools": ["t"], "policy": {"default": "defer"}}),
        )
    };

    let refused = engine()
        .start(start_params(
            "no-options",
            json!({}),
            None,
            config(json!({})),
        ))
        .await
        .unwrap_err();
    assert_eq!(code(&refused), "validation_failed");
    assert_eq!(refused.data_member("stage"), Some(&json!("config")));
    assert!(
        harness
            .store
            .load(&run_id("no-options"))
            .await
            .unwrap()
            .is_none(),
        "nothing was created"
    );

    let a = engine();
    let run = a
        .start(start_params(
            "with-options",
            json!({}),
            None,
            config(json!({"max_repairs": 2})),
        ))
        .await
        .unwrap()
        .run;
    let request = approval(&a, &run).await;
    a.shutdown().await;
    let b = engine();
    b.resolve(&run, &request, allow()).await.unwrap();
    let result = ended(&b, &run).await;
    assert_eq!(result.output, Some(json!({"max_repairs": 2})));
    let built = built.lock().unwrap().clone();
    assert_eq!(
        built,
        vec![
            Some(Map::new()),
            Some(json!({"max_repairs": 2}).as_object().unwrap().clone()),
            Some(json!({"max_repairs": 2}).as_object().unwrap().clone())
        ]
    );
    harness.check.assert_clean();
}

/// A factory that refuses its options says where (`data.path`, a JSON pointer into the
/// options): the engine's error at `start` keeps it, relative to the run configuration, and
/// keeps the factory's whole error as `data.cause`, so that a host can point at the member.
#[tokio::test]
async fn a_factory_that_refuses_its_options_points_at_the_member() {
    let harness = Harness::new();
    let factory: Arc<ControllerFactory> = Arc::new(
        |options: Option<&Map<String, Value>>| -> Result<Arc<dyn Controller>, ErrorObject> {
            let options = options.cloned().unwrap_or_default();
            if let Some(limit) = options.get("max_repairs") {
                return Err(reins_core::error::errors::validation_failed_at(
                    "config",
                    "/max_repairs",
                    format!("max_repairs must be at most 5, not {limit}"),
                )
                .with_data("x_limit", 5));
            }
            if options.contains_key("whole") {
                return Err(reins_core::error::errors::validation_failed_at(
                    "config",
                    "",
                    "these options are refused as a whole",
                ));
            }
            if options.contains_key("broken") {
                return Err(ErrorObject::new(ErrorCode::Internal, "the factory broke"));
            }
            Ok(Arc::new(FnController::new(|call: DecideCall| {
                Ok(Decision::new(
                    call.state,
                    action(json!({"type": "finish", "output": {}})),
                ))
            })))
        },
    );
    let engine = harness
        .builder()
        .controller_factory("coding.repair", factory)
        .build()
        .unwrap();
    let start = |run: &str, options: Value| {
        start_params(
            run,
            json!({}),
            None,
            config(
                json!({"version": 1, "controller": {"kind": "builtin", "name": "coding.repair", "options": options}, "policy": {"default": "deny"}}),
            ),
        )
    };

    let refused = engine
        .start(start("too-many", json!({"max_repairs": 9})))
        .await
        .unwrap_err()
        .into_object();
    assert_eq!(refused.code, ErrorCode::ValidationFailed);
    assert_eq!(refused.data_member("stage"), Some(&json!("config")));
    assert_eq!(
        refused.data_member("path"),
        Some(&json!("/config/controller/options/max_repairs"))
    );
    assert!(
        refused
            .message
            .contains("max_repairs must be at most 5, not 9"),
        "{}",
        refused.message
    );
    let cause = refused.cause().expect("the factory's error is the cause");
    assert_eq!(cause.code, ErrorCode::ValidationFailed);
    assert_eq!(cause.data_member("path"), Some(&json!("/max_repairs")));
    assert_eq!(cause.data_member("x_limit"), Some(&json!(5)));

    // The empty pointer names the options themselves.
    let refused = engine
        .start(start("whole", json!({"whole": true})))
        .await
        .unwrap_err()
        .into_object();
    assert_eq!(
        refused.data_member("path"),
        Some(&json!("/config/controller/options"))
    );
    // An error without a pointer gives no path, and is still the cause.
    let refused = engine
        .start(start("broken", json!({"broken": true})))
        .await
        .unwrap_err()
        .into_object();
    assert_eq!(refused.code, ErrorCode::ValidationFailed);
    assert_eq!(refused.data_member("path"), None);
    assert_eq!(refused.cause().unwrap().code, ErrorCode::Internal);
    for run in ["too-many", "whole", "broken"] {
        assert!(harness.store.load(&run_id(run)).await.unwrap().is_none());
    }
    // Good options start.
    engine.start(start("fine", json!({}))).await.unwrap();
}

// ---------------------------------------------------------------------------------------------
// A resolver

/// Serves what a runtime process would get from a host connection or a worker: the controller
/// `remote` of the worker `checker`, the tool `dynamic`, the model provider `hosted` and the
/// host policy `gate`.
#[derive(Default)]
struct Served {
    opened: Mutex<Vec<(String, bool)>>,
    closed: Mutex<Vec<String>>,
    executions: Arc<AtomicUsize>,
}

#[async_trait]
impl Extensions for Served {
    async fn open(&self, run: RunInfo<'_>) -> Result<(), ErrorObject> {
        for worker in run.config.workers.iter().flat_map(|workers| workers.keys()) {
            if worker.as_str() != "checker" {
                return Err(ErrorObject::new(
                    ErrorCode::ValidationFailed,
                    format!("no worker {worker}"),
                ));
            }
        }
        self.opened
            .lock()
            .unwrap()
            .push((run.run.to_string(), run.recovering));
        Ok(())
    }

    async fn controller(
        &self,
        run: RunInfo<'_>,
    ) -> Result<Option<Arc<dyn Controller>>, ErrorObject> {
        let served = run.config.controller.kind == ControllerKind::Worker
            && run.controller.as_str() == "remote";
        Ok(served.then(|| {
            let decide = |call: DecideCall| {
                let next = match &call.event {
                    ControllerEvent::Start => json!({"type": "model", "name": "coder", "args": {}}),
                    ControllerEvent::Model { result: Ok(value), .. } => json!({"type": "tool", "name": "dynamic", "args": {"from": value}}),
                    ControllerEvent::Tool { result: Ok(output), .. } => json!({"type": "finish", "output": output.value}),
                    other => json!({"type": "fail", "error": {"code": "blocked", "message": format!("{other:?}")}}),
                };
                Ok(Decision::new(call.state, action(next)))
            };
            Arc::new(FnController::new(decide)) as Arc<dyn Controller>
        }))
    }

    async fn tool(&self, _run: RunInfo<'_>, name: &Name) -> Option<Arc<dyn Tool>> {
        let executions = self.executions.clone();
        let declaration = spec(
            json!({"name": "dynamic", "description": "Found at run time.", "input_schema": {"type": "object"}, "effects": ["net"], "idempotent": true}),
        );
        (name.as_str() == "dynamic").then(|| {
            Arc::new(FnTool::new(declaration, move |call, _progress, _cancel| {
                let executions = executions.clone();
                async move {
                    executions.fetch_add(1, Ordering::SeqCst);
                    Ok(ToolOutput::new(json!({"echo": call.args["from"]})))
                }
            })) as Arc<dyn Tool>
        })
    }

    async fn model_provider(
        &self,
        _run: RunInfo<'_>,
        name: &Name,
    ) -> Option<Arc<dyn ModelProvider>> {
        (name.as_str() == "hosted").then(|| {
            Arc::new(ScriptedProvider::always(ScriptedResponse::value(json!(
                "from the host"
            )))) as Arc<dyn ModelProvider>
        })
    }

    async fn policy(&self, _run: RunInfo<'_>, name: &Name) -> Option<Arc<dyn Policy>> {
        let defer = |_query: &PolicyQuery| PolicyDecision {
            decision: PolicyDecisionKind::Defer,
            reason: None,
            deadline_ms: None,
        };
        (name.as_str() == "gate").then(|| Arc::new(FnPolicy(defer)) as Arc<dyn Policy>)
    }

    async fn close(&self, run: &RunId) {
        self.closed.lock().unwrap().push(run.to_string());
    }
}

fn served_config() -> reins_protocol::config::RunConfig {
    config(json!({
        "version": 1,
        "controller": {"kind": "worker", "name": "remote", "worker": "checker"},
        "workers": {"checker": {"command": ["checker", "--serve"]}},
        "models": {"coder": {"provider": "hosted"}},
        "tools": ["dynamic"],
        "policy": {"kind": "host", "name": "gate"},
        "grants": ["net"]
    }))
}

/// A resolver serves a worker controller, the run's workers and tools, providers and policies
/// that no engine registers; the run is resolved again when another engine recovers it, and
/// every activation is closed. Without the resolver the same configuration is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resolver_serves_worker_controllers_workers_and_tools_per_run() {
    let harness = Harness::new();
    let plain = harness.builder().build().unwrap();
    let refused = plain
        .start(start_params("unserved", json!({}), None, served_config()))
        .await
        .unwrap_err();
    assert_eq!(code(&refused), "validation_failed", "{refused}");

    let served = Arc::new(Served::default());
    let a = harness
        .builder()
        .extensions(served.clone())
        .build()
        .unwrap();
    let mut wrong = served_config();
    wrong.workers = Some(serde_json::from_value(json!({"other": {"command": ["x"]}})).unwrap());
    wrong.controller.worker = Some("other".parse().unwrap());
    assert_eq!(
        code(
            &a.start(start_params("wrong-worker", json!({}), None, wrong))
                .await
                .unwrap_err()
        ),
        "validation_failed"
    );

    let run = a
        .start(start_params("served", json!({}), None, served_config()))
        .await
        .unwrap()
        .run;
    let request = approval(&a, &run).await;
    a.shutdown().await;
    let b = harness
        .builder()
        .extensions(served.clone())
        .build()
        .unwrap();
    b.resolve(&run, &request, allow()).await.unwrap();
    let result = ended(&b, &run).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(result.output, Some(json!({"echo": "from the host"})));
    assert_eq!(served.executions.load(Ordering::SeqCst), 1);
    assert_eq!(
        *served.opened.lock().unwrap(),
        vec![("served".to_owned(), false), ("served".to_owned(), true)]
    );
    for _ in 0..200 {
        if served.closed.lock().unwrap().len() == 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert_eq!(
        *served.closed.lock().unwrap(),
        vec!["served".to_owned(), "served".to_owned()],
        "closed at shutdown and at the end"
    );
    harness.check.assert_clean();
}

// ---------------------------------------------------------------------------------------------
// A worker policy (revision 1.4)

/// A resolver whose worker `guard` serves the policy `paths` while `present` holds: it allows
/// `{"mode": "allow"}`, defers `{"mode": "ask"}` and denies the rest.
#[derive(Default)]
struct Guard {
    present: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl Extensions for Guard {
    async fn open(&self, _run: RunInfo<'_>) -> Result<(), ErrorObject> {
        Ok(())
    }

    async fn worker_policy(
        &self,
        _run: RunInfo<'_>,
        worker: &Name,
        name: &Name,
    ) -> Option<Arc<dyn Policy>> {
        let served = self.present.load(Ordering::SeqCst)
            && worker.as_str() == "guard"
            && name.as_str() == "paths";
        served.then(|| Arc::new(GuardPolicy) as Arc<dyn Policy>)
    }
}

struct GuardPolicy;

#[async_trait]
impl Policy for GuardPolicy {
    async fn decide(&self, query: PolicyQuery) -> PolicyDecision {
        let (decision, reason) = match query.args.get("mode").and_then(Value::as_str) {
            Some("allow") => (PolicyDecisionKind::Allow, None),
            Some("ask") => (PolicyDecisionKind::Defer, None),
            _ => (
                PolicyDecisionKind::Deny,
                Some("the guard says no".to_owned()),
            ),
        };
        PolicyDecision {
            decision,
            reason,
            deadline_ms: None,
        }
    }
}

fn guarded_config(worker: &str) -> reins_protocol::config::RunConfig {
    config(json!({
        "version": 1,
        "controller": {"kind": "builtin", "name": "c"},
        "workers": {worker: {"command": ["guard"]}},
        "tools": ["noop"],
        "policy": {"kind": "worker", "worker": "guard", "name": "paths"},
        "grants": []
    }))
}

/// noop ask → noop allow → noop deny → finish with what each gave.
fn guarded(call: DecideCall) -> Result<Decision, ErrorObject> {
    let mut state = call.state.clone();
    let mut seen = state
        .get("seen")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if let ControllerEvent::Tool { result, .. } = &call.event {
        seen.push(match result {
            Ok(output) => output.value.clone(),
            Err(error) => json!(error.code.as_str()),
        });
    }
    let next = match seen.len() {
        0 => json!({"type": "tool", "name": "noop", "args": {"mode": "ask"}}),
        1 => json!({"type": "tool", "name": "noop", "args": {"mode": "allow"}}),
        2 => json!({"type": "tool", "name": "noop", "args": {"mode": "deny"}}),
        _ => json!({"type": "finish", "output": {"seen": seen}}),
    };
    state.insert("seen".into(), json!(seen));
    Ok(Decision::new(state, action(next)))
}

fn guarded_engine(harness: &Harness, guard: Arc<Guard>) -> Engine {
    // A host policy of the same name is registered: a worker policy never falls back to it.
    let allow_all = |_query: &PolicyQuery| PolicyDecision {
        decision: PolicyDecisionKind::Allow,
        reason: None,
        deadline_ms: None,
    };
    harness
        .builder()
        .extensions(guard)
        .controller("c", controller(FnController::new(guarded)))
        .tool(tool(noop("noop")))
        .policy("paths", Arc::new(FnPolicy(allow_all)))
        .build()
        .unwrap()
}

fn decisions(events: &[Value]) -> Vec<(String, Option<String>)> {
    events
        .iter()
        .filter(|event| event["type"] == "policy.decided")
        .map(|event| {
            (
                event["decision"].as_str().unwrap().to_owned(),
                event["reason"].as_str().map(str::to_owned),
            )
        })
        .collect()
}

/// `config.policy` of kind `worker` is the policy the run's worker serves: asked like a host
/// policy, with no fallback to a registration of the same name; a start whose worker is not
/// configured, or serves no such policy, is refused at the member that names it; and when the
/// worker is gone (here: not served again at recovery) every action is denied.
#[tokio::test]
async fn a_worker_policy_decides_and_denies_when_its_worker_is_gone() {
    let harness = Harness::new();
    let guard = Arc::new(Guard::default());
    let engine = guarded_engine(&harness, guard.clone());

    // Refused at start, before anything is created.
    for (name, worker, path) in [
        ("unserved", "guard", "/config/policy/name"),
        ("unconfigured", "other", "/config/policy/worker"),
    ] {
        guard
            .present
            .store(name == "unconfigured", Ordering::SeqCst);
        let refused = engine
            .start(start_params(name, json!({}), None, guarded_config(worker)))
            .await
            .unwrap_err();
        assert_eq!(code(&refused), "validation_failed", "{refused}");
        assert_eq!(refused.data_member("stage"), Some(&json!("config")));
        assert_eq!(refused.data_member("path"), Some(&json!(path)), "{refused}");
        assert!(harness.store.load(&run_id(name)).await.unwrap().is_none());
    }

    // Served: allow, defer and deny as the worker decides.
    guard.present.store(true, Ordering::SeqCst);
    let run = engine
        .start(start_params(
            "guarded",
            json!({}),
            None,
            guarded_config("guard"),
        ))
        .await
        .unwrap()
        .run;
    let request = approval(&engine, &run).await;
    engine.resolve(&run, &request, allow()).await.unwrap();
    let result = ended(&engine, &run).await;
    assert_eq!(
        result.output,
        Some(json!({"seen": ["ok", "ok", "denied"]})),
        "{result:?}"
    );
    let events = all_events(&engine, &run).await;
    assert_eq!(
        decisions(&events),
        [
            ("defer".to_owned(), None),
            ("allow".to_owned(), None),
            ("deny".to_owned(), Some("the guard says no".to_owned())),
        ]
    );

    // Gone: another engine recovers the run while the worker serves nothing.
    let run = engine
        .start(start_params(
            "orphaned",
            json!({}),
            None,
            guarded_config("guard"),
        ))
        .await
        .unwrap()
        .run;
    let request = approval(&engine, &run).await;
    engine.shutdown().await;
    guard.present.store(false, Ordering::SeqCst);
    let other = guarded_engine(&harness, guard.clone());
    other.resolve(&run, &request, allow()).await.unwrap();
    let result = ended(&other, &run).await;
    assert_eq!(
        result.output,
        Some(json!({"seen": ["ok", "denied", "denied"]})),
        "{result:?}"
    );
    let gone = "the policy paths of the worker guard is not available".to_owned();
    assert_eq!(
        decisions(&all_events(&other, &run).await),
        [
            ("defer".to_owned(), None),
            ("deny".to_owned(), Some(gone.clone())),
            ("deny".to_owned(), Some(gone)),
        ]
    );
    harness.check.assert_clean();
}

// ---------------------------------------------------------------------------------------------
// Context

/// `context` without `builder` means the runtime's default (section 9): the engine's
/// `WorkspaceFiles`, unless the application registers another under `default`.
#[tokio::test]
async fn a_context_without_a_builder_uses_the_default() {
    let harness = Harness::new();
    let provider = provider(&[("coder", json!({"answer": 1}))]);
    let engine = harness
        .builder()
        .controller("one-pass", controller(OnePass))
        .model_provider("scripted", provider.clone())
        .build()
        .unwrap();
    let config = config(
        json!({"version": 1, "controller": {"kind": "builtin", "name": "one-pass"}, "models": {"coder": {"provider": "scripted"}}, "context": {"max_tokens": 1000, "max_bytes": 1000}}),
    );
    let workspace = shout_workspace(&all_grants());
    let run = engine
        .start(start_params(
            "default-context",
            json!({"task": TASK}),
            Some(workspace),
            config,
        ))
        .await
        .unwrap()
        .run;
    let result = ended(&engine, &run).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    let sent = &provider.calls()[0].args;
    assert_eq!(
        sent["context"],
        json!([{"path": "shout.py", "content": SHOUT}])
    );
    let events = all_events(&engine, &run).await;
    let assembled = events
        .iter()
        .find(|event| event["type"] == "context.assembled")
        .unwrap();
    assert_eq!(assembled["builder"], "default");
    harness.check.assert_clean();
}

/// Records the workspaces a builder is given.
#[derive(Default)]
struct Recorder {
    seen: Mutex<Vec<Vec<String>>>,
}

#[async_trait]
impl ContextBuilder for Recorder {
    async fn assemble(&self, request: ContextRequest) -> Result<AssembledContext, ErrorObject> {
        let mut ids: Vec<String> = request.workspaces.keys().map(|id| id.to_string()).collect();
        ids.sort();
        self.seen.lock().unwrap().push(ids);
        Ok(AssembledContext {
            args: request.args,
            items: Vec::new(),
            tokens: None,
        })
    }
}

/// A context builder gets every workspace of the run, so a trial in a fork can be the context
/// of the next model call.
#[tokio::test]
async fn a_context_builder_sees_every_workspace_of_the_run() {
    let harness = Harness::new();
    let fork = FnTool::new(
        spec(
            json!({"name": "trial", "description": "Forks ws_1.", "input_schema": {"type": "object"}, "effects": ["fs.read"], "idempotent": false}),
        ),
        |call, _progress, _cancel| async move {
            let forked = call.forks.unwrap().fork(&"ws_1".parse().unwrap()).await?;
            Ok(ToolOutput::new(json!({"workspace": forked.id()})))
        },
    );
    let decide = |call: DecideCall| {
        let next = match &call.event {
            ControllerEvent::Start => json!({"type": "tool", "name": "trial", "args": {}}),
            ControllerEvent::Tool { .. } => json!({"type": "model", "name": "coder", "args": {}}),
            _ => json!({"type": "finish", "output": null}),
        };
        Ok(Decision::new(call.state, action(next)))
    };
    let recorder = Arc::new(Recorder::default());
    let engine = harness
        .builder()
        .controller("c", controller(FnController::new(decide)))
        .tool(tool(fork))
        .model_provider("scripted", provider(&[("coder", json!("ok"))]))
        .context_builder("trials", recorder.clone())
        .build()
        .unwrap();
    let config = config(
        json!({"version": 1, "controller": {"kind": "builtin", "name": "c"}, "models": {"coder": {"provider": "scripted"}}, "tools": ["trial"], "policy": {"default": "allow"}, "grants": ["fs.read"], "context": {"builder": "trials"}}),
    );
    let run = engine
        .start(start_params(
            "trials",
            json!({}),
            Some(shout_workspace(&all_grants())),
            config,
        ))
        .await
        .unwrap()
        .run;
    assert_eq!(ended(&engine, &run).await.status, RunStatus::Completed);
    assert_eq!(
        *recorder.seen.lock().unwrap(),
        vec![vec!["ws_1".to_owned(), "ws_2".to_owned()]]
    );
}

// ---------------------------------------------------------------------------------------------
// Patches

const LINES: &str = "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n";
const LINE_TWO: &str = "--- a/a.txt\n+++ b/a.txt\n@@ -1,3 +1,3 @@\n 1\n-2\n+two\n 3\n";

/// A host policy that reads the patch it is asked about through the host API, and may change the
/// file meanwhile, as an editor would.
struct Reviewer {
    engine: OnceLock<Weak<Engine>>,
    workspaces: Arc<MemoryWorkspaces>,
    edit: bool,
    read: Mutex<Vec<String>>,
}

#[async_trait]
impl Policy for Reviewer {
    async fn decide(&self, query: PolicyQuery) -> PolicyDecision {
        let engine = self.engine.get().and_then(Weak::upgrade).unwrap();
        let run = run_id("patched");
        let reference = query.patch_ref.clone().unwrap();
        let read = engine
            .artifact(&run, &reference, None, None)
            .await
            .map(|chunk| chunk.content)
            .unwrap_or_else(|error| format!("error {error}"));
        self.read.lock().unwrap().push(read);
        if self.edit {
            let workspace = self.workspaces.get(&run, &"ws_1".parse().unwrap()).unwrap();
            let edited = LINES.replace("9\n", "nine\n");
            workspace
                .write("a.txt", Some(edited.into_bytes()))
                .await
                .unwrap();
        }
        PolicyDecision {
            decision: PolicyDecisionKind::Allow,
            reason: None,
            deadline_ms: None,
        }
    }
}

/// The support patch tool, recording the base hashes it was given.
struct Bound {
    inner: FnTool,
    given: Arc<Mutex<Vec<Option<BaseHashes>>>>,
}

#[async_trait]
impl Tool for Bound {
    fn spec(&self) -> ToolSpec {
        self.inner.spec()
    }

    fn patch(&self, args: &Map<String, Value>) -> Option<String> {
        self.inner.patch(args)
    }

    async fn invoke(
        &self,
        call: ToolCall,
        progress: ProgressSink,
        cancel: CancelToken,
    ) -> Result<ToolOutput, ErrorObject> {
        self.given.lock().unwrap().push(call.base_hashes.clone());
        self.inner.invoke(call, progress, cancel).await
    }
}

async fn patch_case(edit: bool) -> (Value, String, Vec<String>, Vec<Option<BaseHashes>>) {
    let harness = Harness::new();
    let reviewer = Arc::new(Reviewer {
        engine: OnceLock::new(),
        workspaces: harness.workspaces.clone(),
        edit,
        read: Mutex::default(),
    });
    let given = Arc::default();
    let engine = Arc::new(
        harness
            .builder()
            .controller(
                "c",
                controller(FnController::new(one_tool(
                    "apply_patch",
                    json!({"patch": LINE_TWO}),
                ))),
            )
            .tool(tool(Bound {
                inner: apply_patch_tool(),
                given: Arc::clone(&given),
            }))
            .policy("reviewer", reviewer.clone())
            .build()
            .unwrap(),
    );
    reviewer.engine.set(Arc::downgrade(&engine)).unwrap();
    let config = config(
        json!({"version": 1, "controller": {"kind": "builtin", "name": "c"}, "tools": ["apply_patch"], "policy": {"kind": "host", "name": "reviewer"}, "grants": ["fs.read", "fs.write"]}),
    );
    let workspace = MemoryWorkspaces::spec(&[("a.txt", LINES)], all_grants());
    let run = engine
        .start(start_params("patched", json!({}), Some(workspace), config))
        .await
        .unwrap()
        .run;
    let result = ended(&engine, &run).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    let content = file(&harness, &run, "a.txt").await.unwrap();
    harness.check.assert_clean();
    let read = reviewer.read.lock().unwrap().clone();
    let given = given.lock().unwrap().clone();
    (result.output.unwrap(), content, read, given)
}

/// A host policy can read `patch_ref` while it decides (section 7.8); the patch tool receives the
/// base hashes taken when the call was authorized and applies the patch on that content only: a
/// change to the file between the check and the execution makes it fail with `stale_revision`
/// instead of patching content nobody authorized (section 10.10).
#[tokio::test]
async fn a_patch_is_readable_by_its_policy_and_applies_only_on_the_authorized_content() {
    let (output, content, read, given) = patch_case(false).await;
    assert_eq!(read, vec![LINE_TWO.to_owned()], "the policy read the patch");
    assert!(output.get("value").is_some(), "{output}");
    assert_eq!(content, LINES.replace("2\n", "two\n"));
    let hashes = given[0].clone().expect("the tool got the base hashes");
    assert_eq!(hashes.keys().collect::<Vec<_>>(), vec!["a.txt"]);
    assert_eq!(
        hashes["a.txt"],
        Some(reins_core::hash::digest(LINES.as_bytes()))
    );

    let (output, content, _, _) = patch_case(true).await;
    assert_eq!(output, json!({"code": "stale_revision"}));
    assert_eq!(
        content,
        LINES.replace("9\n", "nine\n"),
        "the edit stays, the patch did not apply over it"
    );
}

// ---------------------------------------------------------------------------------------------
// The agent layer

/// The agent layer binds a role to a provider with a fallback and passes context limits, so
/// every attempt is a call of its own with its own events, as with the engine.
#[tokio::test]
async fn an_agent_binds_roles_with_fallback_and_context_limits() {
    let failing = ScriptedProvider::always(ScriptedResponse::error(
        ErrorObject::new(ErrorCode::ModelFailed, "overloaded").with_retryable(true),
    ));
    let backup = ScriptedProvider::new().respond_value("coder", json!({"answer": 42}));
    let binding: ModelBinding = serde_json::from_value(json!({"provider": "primary", "model": "big", "fallback": [{"provider": "backup", "model": "small"}]})).unwrap();
    let agent = Agent::new(AgentConfig {
        controller: Arc::new(OnePass),
        providers: BTreeMap::from([
            ("primary".to_owned(), Arc::new(failing) as _),
            ("backup".to_owned(), Arc::new(backup) as _),
        ]),
        bindings: BTreeMap::from([("coder".to_owned(), binding)]),
        context_settings: Some(serde_json::from_value(json!({"max_bytes": 100})).unwrap()),
        ..AgentConfig::default()
    })
    .unwrap();
    let config = serde_json::to_value(agent.run_config()).unwrap();
    assert_eq!(
        config["models"]["coder"]["fallback"],
        json!([{"provider": "backup", "model": "small"}])
    );
    assert_eq!(config["context"], json!({"max_bytes": 100}));
    let run = agent.start(AgentTask::new("Answer.")).await.unwrap();
    let result = run.result().await.unwrap();
    assert_eq!(result.output, Some(json!({"answer": 42})));
    let events = all_events(agent.engine(), run.id()).await;
    assert_eq!(count(&events, "model.started"), 2, "{:?}", types(&events));
    assert_eq!(count(&events, "model.failed"), 1);
    assert_eq!(count(&events, "context.assembled"), 2);
}
