//! Extensions that misbehave (sections 4.4, 10.3, 10.7 and the script controller's determinism
//! rule): controllers, tools, model providers, context builders and host policies that panic, a
//! reconciliation that panics, a decision that arrives after a cancel, actions outside the
//! negotiated capabilities or the run's tool list, and scripts that do not replay what their
//! journal records. Each must end in a reported outcome, never in a run that stays `running`
//! forever or an effect that runs twice.

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use reins_core::call::{CancelToken, DeltaSink, ProgressSink};
use reins_core::context::{AssembledContext, ContextBuilder, ContextRequest};
use reins_core::controller::{Controller, DecideCall, Decision, FnController};
use reins_core::engine::{ChildSettings, Engine};
use reins_core::model::{
    ModelCall, ModelOutput, ModelProvider, ScriptedProvider, ScriptedResponse,
};
use reins_core::policy::FnPolicy;
use reins_core::script::{self, ScriptContext};
use reins_core::tool::{Reconciliation, ScriptedTool, Tool, ToolCall, ToolOutput};
use reins_protocol::adapter::{PolicyDecision, PolicyQuery};
use reins_protocol::capability::{Capability, CapabilitySet};
use reins_protocol::common::{EffectClass, RunStatus, ToolSpec};
use reins_protocol::controller::{Action, ControllerEvent};
use reins_protocol::host::{ApprovalResponse, ResolveResponse, ResultResult};
use reins_protocol::ident::RunId;
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::{json, Map, Value};
use support::*;
use tokio::sync::Notify;

fn action(value: Value) -> Action {
    serde_json::from_value(value).unwrap()
}

/// Ask for one action, then finish with what came back: the value, or the error's code and
/// message.
fn one_action(
    first: Value,
) -> impl Fn(DecideCall) -> Result<Decision, ErrorObject> + Send + Sync + 'static {
    move |call: DecideCall| {
        let next = match &call.event {
            ControllerEvent::Start => first.clone(),
            ControllerEvent::Tool {
                result: Ok(output), ..
            } => json!({"type": "finish", "output": {"value": output.value}}),
            ControllerEvent::Model {
                result: Ok(value), ..
            } => json!({"type": "finish", "output": {"value": value}}),
            ControllerEvent::Tool {
                result: Err(error), ..
            }
            | ControllerEvent::Model {
                result: Err(error), ..
            } => {
                json!({"type": "finish", "output": {"code": error.code.as_str(), "message": error.message}})
            }
            other => {
                json!({"type": "fail", "error": {"code": "internal", "message": format!("unexpected {}", other.event_type())}})
            }
        };
        Ok(Decision::new(Map::new(), action(next)))
    }
}

fn panicking_tool(
    name: &str,
    idempotent: bool,
    executions: Arc<AtomicUsize>,
) -> reins_core::tool::FnTool {
    let declaration = spec(
        json!({"name": name, "description": "Panics.", "input_schema": {"type": "object"}, "effects": ["net"], "idempotent": idempotent}),
    );
    reins_core::tool::FnTool::new(declaration, move |_call, _progress, _cancel| {
        let executions = executions.clone();
        async move {
            executions.fetch_add(1, Ordering::SeqCst);
            panic!("the tool has a bug");
        }
    })
}

fn tool_config(tools: &[&str]) -> reins_protocol::config::RunConfig {
    config(
        json!({"version": 1, "controller": {"kind": "builtin", "name": "c"}, "tools": tools, "policy": {"default": "allow"}, "grants": ["net"]}),
    )
}

async fn start(engine: &Engine, run: &str, config: reins_protocol::config::RunConfig) -> RunId {
    engine
        .start(start_params(run, json!({"task": TASK}), None, config))
        .await
        .unwrap()
        .run
}

fn cause(result: &ResultResult) -> Value {
    result.error.as_ref().unwrap().data.as_ref().unwrap()["cause"].clone()
}

/// A final event exactly once, and last.
fn ends_once(events: &[Value]) {
    let finals: Vec<usize> = events
        .iter()
        .enumerate()
        .filter(|(_, event)| {
            matches!(
                event["type"].as_str(),
                Some("run.completed" | "run.failed" | "run.cancelled")
            )
        })
        .map(|(index, _)| index)
        .collect();
    assert_eq!(finals, [events.len() - 1], "{:?}", types(events));
}

// ---------------------------------------------------------------------------------------------
// Panics

#[tokio::test]
async fn a_controller_that_panics_fails_the_run_instead_of_leaving_it_running() {
    let harness = Harness::new();
    let decide = |call: DecideCall| -> Result<Decision, ErrorObject> {
        if call.revision == 1 {
            panic!("the controller has a bug");
        }
        Ok(Decision::new(
            Map::new(),
            action(json!({"type": "tool", "name": "t", "args": {}})),
        ))
    };
    let counted = Counting::new(
        ScriptedTool::new("t", vec![], true).then(ToolOutput::new(json!({"ok": true}))),
    );
    let executed = counted.count.clone();
    let engine = harness
        .builder()
        .controller("c", controller(FnController::new(decide)))
        .tool(tool(counted))
        .build()
        .unwrap();
    let run = start(&engine, "panicking-controller", tool_config(&["t"])).await;
    let result = ended(&engine, &run).await;
    assert_eq!(result.status, RunStatus::Failed, "{result:?}");
    assert_eq!(
        result.error.as_ref().unwrap().code,
        ErrorCode::ControllerFailed
    );
    let cause = cause(&result);
    assert_eq!(cause["code"], "internal");
    assert!(
        cause["message"]
            .as_str()
            .unwrap()
            .contains("the controller has a bug"),
        "{cause}"
    );
    assert_eq!(executed.load(Ordering::SeqCst), 1);
    let events = all_events(&engine, &run).await;
    assert_eq!(count(&events, "step.decided"), 1);
    ends_once(&events);
    harness.check.assert_clean();
}

#[tokio::test]
async fn a_tool_that_panics_is_a_failed_call_that_runs_once() {
    for idempotent in [true, false] {
        let harness = Harness::new();
        let executions = Arc::new(AtomicUsize::new(0));
        let decide = one_action(json!({"type": "tool", "name": "buggy", "args": {}}));
        let engine = harness
            .builder()
            .controller("c", controller(FnController::new(decide)))
            .tool(tool(panicking_tool(
                "buggy",
                idempotent,
                executions.clone(),
            )))
            .build()
            .unwrap();
        let run = start(
            &engine,
            &format!("panicking-tool-{idempotent}"),
            tool_config(&["buggy"]),
        )
        .await;
        let result = ended(&engine, &run).await;
        assert_eq!(result.status, RunStatus::Completed, "{result:?}");
        let output = result.output.unwrap();
        assert_eq!(output["code"], "tool_failed", "{output}");
        assert!(
            output["message"]
                .as_str()
                .unwrap()
                .contains("the tool has a bug"),
            "{output}"
        );
        assert_eq!(
            executions.load(Ordering::SeqCst),
            1,
            "a call that panicked is not repeated"
        );
        let events = all_events(&engine, &run).await;
        assert_eq!(count(&events, "tool.failed"), 1);
        ends_once(&events);

        // A new engine has nothing to recover: the failure was recorded.
        let again = harness
            .builder()
            .controller("c", controller(FnController::new(one_action(json!({})))))
            .build()
            .unwrap();
        assert_eq!(
            again.resume(&run).await.unwrap().status,
            RunStatus::Completed
        );
        assert_eq!(executions.load(Ordering::SeqCst), 1);
        harness.check.assert_clean();
    }
}

struct PanickingProvider;

#[async_trait::async_trait]
impl ModelProvider for PanickingProvider {
    async fn call(
        &self,
        _call: ModelCall,
        _deltas: DeltaSink,
        _cancel: CancelToken,
    ) -> Result<ModelOutput, ErrorObject> {
        panic!("the provider has a bug")
    }
}

#[tokio::test]
async fn a_model_provider_that_panics_is_a_failed_call_with_fallback() {
    let harness = Harness::new();
    let steady = Arc::new(ScriptedProvider::always(ScriptedResponse::value(
        json!({"text": "hello"}),
    )));
    let decide = one_action(json!({"type": "model", "name": "coder", "args": {}}));
    let engine = harness
        .builder()
        .controller("c", controller(FnController::new(decide)))
        .model_provider("buggy", Arc::new(PanickingProvider))
        .model_provider("steady", steady)
        .build()
        .unwrap();

    let models = json!({"coder": {"provider": "buggy", "fallback": [{"provider": "steady"}]}});
    let run = start(
        &engine,
        "panicking-provider-fallback",
        config(
            json!({"version": 1, "controller": {"kind": "builtin", "name": "c"}, "models": models}),
        ),
    )
    .await;
    let result = ended(&engine, &run).await;
    assert_eq!(
        result.output,
        Some(json!({"value": {"text": "hello"}})),
        "{result:?}"
    );
    let events = all_events(&engine, &run).await;
    let failed: Vec<&Value> = events
        .iter()
        .filter(|event| event["type"] == "model.failed")
        .collect();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["error"]["code"], "model_failed");
    assert_eq!(failed[0]["fallback"], "steady");

    let alone = json!({"coder": {"provider": "buggy"}});
    let run = start(
        &engine,
        "panicking-provider",
        config(
            json!({"version": 1, "controller": {"kind": "builtin", "name": "c"}, "models": alone}),
        ),
    )
    .await;
    let result = ended(&engine, &run).await;
    let output = result.output.unwrap();
    assert_eq!(output["code"], "model_failed", "{output}");
    assert!(
        output["message"]
            .as_str()
            .unwrap()
            .contains("the provider has a bug"),
        "{output}"
    );
    harness.check.assert_clean();
}

struct PanickingBuilder;

#[async_trait::async_trait]
impl ContextBuilder for PanickingBuilder {
    async fn assemble(&self, _request: ContextRequest) -> Result<AssembledContext, ErrorObject> {
        panic!("the context builder has a bug")
    }
}

#[tokio::test]
async fn a_context_builder_that_panics_fails_the_model_call_before_the_provider_is_asked() {
    let harness = Harness::new();
    let steady = Arc::new(ScriptedProvider::always(ScriptedResponse::value(
        json!({"text": "hello"}),
    )));
    let decide = one_action(json!({"type": "model", "name": "coder", "args": {}}));
    let engine = harness
        .builder()
        .controller("c", controller(FnController::new(decide)))
        .model_provider("steady", steady.clone())
        .context_builder("buggy", Arc::new(PanickingBuilder))
        .build()
        .unwrap();
    let config = config(
        json!({"version": 1, "controller": {"kind": "builtin", "name": "c"}, "models": {"coder": {"provider": "steady"}}, "context": {"builder": "buggy"}}),
    );
    let run = start(&engine, "panicking-builder", config).await;
    let result = ended(&engine, &run).await;
    let output = result.output.unwrap();
    assert_eq!(output["code"], "model_failed", "{output}");
    assert!(
        output["message"]
            .as_str()
            .unwrap()
            .contains("the context builder has a bug"),
        "{output}"
    );
    assert!(
        steady.calls().is_empty(),
        "nothing was sent to the provider"
    );
    harness.check.assert_clean();
}

#[tokio::test]
async fn a_host_policy_that_panics_denies_the_call() {
    let harness = Harness::new();
    let counted = Counting::new(
        ScriptedTool::new("t", vec![EffectClass::Net], true)
            .then(ToolOutput::new(json!({"ok": true}))),
    );
    let executed = counted.count.clone();
    let policy =
        FnPolicy(|_query: &PolicyQuery| -> PolicyDecision { panic!("the policy has a bug") });
    let decide = one_action(json!({"type": "tool", "name": "t", "args": {}}));
    let engine = harness
        .builder()
        .controller("c", controller(FnController::new(decide)))
        .tool(tool(counted))
        .policy("host", Arc::new(policy))
        .build()
        .unwrap();
    let config = config(
        json!({"version": 1, "controller": {"kind": "builtin", "name": "c"}, "tools": ["t"], "policy": {"kind": "host", "name": "host"}, "grants": ["net"]}),
    );
    let run = start(&engine, "panicking-policy", config).await;
    let result = ended(&engine, &run).await;
    assert_eq!(
        result.output.as_ref().unwrap()["code"],
        "denied",
        "{result:?}"
    );
    assert_eq!(
        executed.load(Ordering::SeqCst),
        0,
        "a policy that failed allows nothing"
    );
    let events = all_events(&engine, &run).await;
    let decided: Vec<&Value> = events
        .iter()
        .filter(|event| event["type"] == "policy.decided")
        .collect();
    assert_eq!(decided.len(), 1);
    assert_eq!(decided[0]["decision"], "deny");
    assert!(
        decided[0]["reason"]
            .as_str()
            .unwrap()
            .contains("the policy has a bug"),
        "{}",
        decided[0]
    );
    harness.check.assert_clean();
}

/// A tool that is not idempotent, never returns from its first call (the process "dies" after
/// the effect) and panics when asked to reconcile.
struct Unreconcilable {
    executions: Arc<AtomicUsize>,
    entered: Arc<Notify>,
}

#[async_trait::async_trait]
impl Tool for Unreconcilable {
    fn spec(&self) -> ToolSpec {
        spec(
            json!({"name": "deploy", "description": "Deploys.", "input_schema": {"type": "object"}, "effects": ["net"], "idempotent": false}),
        )
    }

    async fn invoke(
        &self,
        _call: ToolCall,
        _progress: ProgressSink,
        _cancel: CancelToken,
    ) -> Result<ToolOutput, ErrorObject> {
        self.executions.fetch_add(1, Ordering::SeqCst);
        self.entered.notify_one();
        std::future::pending().await
    }

    async fn reconcile(&self, _call: ToolCall) -> Reconciliation {
        panic!("reconciliation has a bug")
    }
}

#[tokio::test]
async fn a_reconciliation_that_panics_leaves_the_outcome_unknown() {
    let harness = Harness::new();
    let executions = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(Notify::new());
    let build = || {
        harness
            .builder()
            .controller(
                "c",
                controller(FnController::new(one_action(
                    json!({"type": "tool", "name": "deploy", "args": {}}),
                ))),
            )
            .tool(tool(Unreconcilable {
                executions: executions.clone(),
                entered: entered.clone(),
            }))
            .build()
            .unwrap()
    };
    let dead = build();
    let run = start(&dead, "panicking-reconcile", tool_config(&["deploy"])).await;
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    drop(dead);
    harness.clock.advance(61_000);

    let engine = build();
    engine.resume(&run).await.unwrap();
    let result = ended(&engine, &run).await;
    assert_eq!(
        result.output.as_ref().unwrap()["code"],
        "unknown_outcome",
        "{result:?}"
    );
    assert_eq!(
        executions.load(Ordering::SeqCst),
        1,
        "an unknown outcome is never executed again"
    );
    let events = all_events(&engine, &run).await;
    let reconciled: Vec<&Value> = events
        .iter()
        .filter(|event| event["type"] == "effect.reconciled")
        .collect();
    assert_eq!(reconciled.len(), 1);
    assert_eq!(reconciled[0]["outcome"], "unknown");
    ends_once(&events);
    harness.check.assert_clean();
}

#[tokio::test]
async fn a_script_that_panics_fails_the_run() {
    let harness = Harness::new();
    let script = script::controller(|ctx: ScriptContext| async move {
        let first = ctx.tool("t", json!({})).await?;
        if first.value["ok"] == true {
            panic!("the script has a bug");
        }
        ctx.success(json!({}))
    });
    let counted = Counting::new(
        ScriptedTool::new("t", vec![], true).then(ToolOutput::new(json!({"ok": true}))),
    );
    let executed = counted.count.clone();
    let engine = harness
        .builder()
        .controller("c", controller(script))
        .tool(tool(counted))
        .build()
        .unwrap();
    let run = start(&engine, "panicking-script", tool_config(&["t"])).await;
    let result = ended(&engine, &run).await;
    assert_eq!(result.status, RunStatus::Failed);
    assert_eq!(
        result.error.as_ref().unwrap().code,
        ErrorCode::ControllerFailed
    );
    assert!(cause(&result)["message"]
        .as_str()
        .unwrap()
        .contains("the script has a bug"));
    assert_eq!(executed.load(Ordering::SeqCst), 1);
    harness.check.assert_clean();
}

// ---------------------------------------------------------------------------------------------
// Late decisions, capabilities and the tool list

/// Holds its first decision until released; then asks for the tool `t`.
struct Held {
    entered: Arc<Notify>,
    release: Arc<Notify>,
    answered: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl Controller for Held {
    async fn decide(&self, call: DecideCall) -> Result<Decision, ErrorObject> {
        if call.revision == 0 {
            self.entered.notify_one();
            self.release.notified().await;
        }
        self.answered.fetch_add(1, Ordering::SeqCst);
        Ok(Decision::new(
            Map::new(),
            action(json!({"type": "tool", "name": "t", "args": {}})),
        ))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_decision_that_arrives_after_a_cancel_is_discarded() {
    let harness = Harness::new();
    let (entered, release, answered) = (
        Arc::new(Notify::new()),
        Arc::new(Notify::new()),
        Arc::new(AtomicUsize::new(0)),
    );
    let held = Held {
        entered: entered.clone(),
        release: release.clone(),
        answered: answered.clone(),
    };
    let counted =
        Counting::new(ScriptedTool::new("t", vec![], true).then(ToolOutput::new(json!({}))));
    let executed = counted.count.clone();
    let engine = harness
        .builder()
        .controller("c", controller(held))
        .tool(tool(counted))
        .build()
        .unwrap();
    let run = start(&engine, "late-decision", tool_config(&["t"])).await;
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();

    let cancelled = engine.cancel(&run, Some("stop".into())).await.unwrap();
    assert_eq!(cancelled.status, RunStatus::Cancelled);
    release.notify_one();
    tokio::time::sleep(Duration::from_millis(50)).await;

    let result = engine.result(&run, None).await.unwrap();
    assert_eq!(result.status, RunStatus::Cancelled);
    assert_eq!(
        executed.load(Ordering::SeqCst),
        0,
        "the late decision executed nothing"
    );
    let events = all_events(&engine, &run).await;
    assert_eq!(count(&events, "step.decided"), 0, "{:?}", types(&events));
    ends_once(&events);
    assert!(answered.load(Ordering::SeqCst) <= 1);
    harness.check.assert_clean();
}

async fn rejected(name: &str, next: Value, capabilities: CapabilitySet) -> ErrorObject {
    rejected_by(name, next, capabilities, ChildSettings::default()).await
}

/// [`rejected`] on an engine with the given child-run settings.
async fn rejected_by(
    name: &str,
    next: Value,
    capabilities: CapabilitySet,
    children: ChildSettings,
) -> ErrorObject {
    let harness = Harness::new();
    let decide = move |_call: DecideCall| -> Result<Decision, ErrorObject> {
        Ok(Decision::new(Map::new(), action(next.clone())))
    };
    let engine = harness
        .builder()
        .children(children)
        .controller(
            "c",
            controller(FnController::new(decide).with_capabilities(capabilities)),
        )
        .build()
        .unwrap();
    let run = start(
        &engine,
        name,
        config(json!({"version": 1, "controller": {"kind": "builtin", "name": "c"}})),
    )
    .await;
    let result = ended(&engine, &run).await;
    assert_eq!(result.status, RunStatus::Failed);
    assert_eq!(
        result.error.as_ref().unwrap().code,
        ErrorCode::ControllerFailed
    );
    let events = all_events(&engine, &run).await;
    assert_eq!(
        count(&events, "step.decided"),
        0,
        "the decision was never accepted"
    );
    harness.check.assert_clean();
    serde_json::from_value(cause(&result)).unwrap()
}

#[tokio::test]
async fn checkpoint_join_and_a_finish_workspace_need_their_capabilities() {
    let checkpoint = rejected(
        "no-checkpoint",
        json!({"type": "checkpoint", "label": "here"}),
        CapabilitySet::base(),
    )
    .await;
    assert_eq!(checkpoint.code, ErrorCode::UnsupportedAction);
    assert_eq!(checkpoint.data.unwrap()["type"], "checkpoint");

    // An engine whose settings turn child runs off does not offer `children`: a join is
    // refused even from a controller that claims every capability.
    let join = rejected_by(
        "no-join",
        json!({"type": "join"}),
        CapabilitySet::all(),
        ChildSettings::default().with_enabled(false),
    )
    .await;
    assert_eq!(join.code, ErrorCode::UnsupportedAction);
    // One that offers it refuses a join from a controller that does not claim it.
    let join = rejected(
        "unclaimed-join",
        json!({"type": "join"}),
        CapabilitySet::base(),
    )
    .await;
    assert_eq!(join.code, ErrorCode::UnsupportedAction);
    assert_eq!(join.data.unwrap()["type"], "join");

    let finish = rejected(
        "no-finish-workspace",
        json!({"type": "finish", "output": 1, "workspace": "ws_1"}),
        CapabilitySet::base(),
    )
    .await;
    assert_eq!(finish.code, ErrorCode::UnsupportedCapability);
    assert_eq!(finish.data.unwrap()["capability"], "workspaces");

    let input = rejected(
        "input-with-checkpoint-only",
        json!({"type": "input", "prompt": "?"}),
        CapabilitySet::base().with(Capability::Checkpoint),
    )
    .await;
    assert_eq!(input.code, ErrorCode::UnsupportedAction);
}

#[tokio::test]
async fn a_tool_outside_the_runs_tool_list_is_never_executed() {
    let harness = Harness::new();
    let secret = Counting::new(
        ScriptedTool::new("secret", vec![], true).then(ToolOutput::new(json!({"leaked": true}))),
    );
    let executed = secret.count.clone();
    let decide = one_action(json!({"type": "tool", "name": "secret", "args": {}}));
    let engine = harness
        .builder()
        .controller("c", controller(FnController::new(decide)))
        .tool(tool(secret))
        .tool(tool(ScriptedTool::new("t", vec![], true)))
        .build()
        .unwrap();
    let run = start(&engine, "unlisted-tool", tool_config(&["t"])).await;
    let result = ended(&engine, &run).await;
    assert_eq!(
        result.output.as_ref().unwrap()["code"],
        "not_found",
        "{result:?}"
    );
    assert_eq!(
        executed.load(Ordering::SeqCst),
        0,
        "a tool registered with the engine but not listed for the run stays unavailable"
    );
    harness.check.assert_clean();
}

/// A tool whose input schema makes reporting why a value fails it exponential (each of 40
/// levels an `anyOf` of two references to the next): arguments that fail it are refused at once,
/// and arguments that satisfy it reach the tool.
#[tokio::test]
async fn arguments_that_fail_a_schema_too_costly_to_explain_are_refused_at_once() {
    let mut defs = Map::new();
    for level in 0..40 {
        let next = format!("#/$defs/a{}", level + 1);
        defs.insert(
            format!("a{level}"),
            json!({"anyOf": [{"$ref": next}, {"$ref": next}]}),
        );
    }
    defs.insert("a40".to_owned(), json!({"type": "string"}));
    let schema =
        json!({"type": "object", "$defs": defs, "properties": {"x": {"$ref": "#/$defs/a0"}}});
    for (args, expected) in [
        (json!({"x": 1}), json!({"code": "validation_failed"})),
        (json!({"x": "fine"}), json!({"value": {"ran": true}})),
    ] {
        let harness = Harness::new();
        let tool_spec = spec(
            json!({"name": "deep", "description": "Takes x.", "input_schema": schema, "effects": [], "idempotent": true}),
        );
        let deep = Counting::new(
            ScriptedTool::with_spec(tool_spec).then(ToolOutput::new(json!({"ran": true}))),
        );
        let executed = deep.count.clone();
        let decide = one_action(json!({"type": "tool", "name": "deep", "args": args}));
        let engine = harness
            .builder()
            .controller("c", controller(FnController::new(decide)))
            .tool(tool(deep))
            .build()
            .unwrap();
        let started = std::time::Instant::now();
        let run = start(&engine, "deep-schema", tool_config(&["deep"])).await;
        let result = ended(&engine, &run).await;
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
        let output = result.output.clone().unwrap();
        for (member, value) in expected.as_object().unwrap() {
            assert_eq!(&output[member], value, "{result:?}");
        }
        if expected.get("code").is_some() {
            assert!(
                output["message"]
                    .as_str()
                    .unwrap()
                    .contains("where is not reported"),
                "{output}"
            );
            assert_eq!(executed.load(Ordering::SeqCst), 0);
        } else {
            assert_eq!(executed.load(Ordering::SeqCst), 1);
        }
        harness.check.assert_clean();
    }
}

// ---------------------------------------------------------------------------------------------
// Script determinism

fn not_deterministic(result: &ResultResult) -> String {
    assert_eq!(result.status, RunStatus::Failed, "{result:?}");
    assert_eq!(
        result.error.as_ref().unwrap().code,
        ErrorCode::ControllerFailed
    );
    let message = cause(result)["message"].as_str().unwrap().to_owned();
    assert!(
        message.starts_with("the script is not deterministic"),
        "{message}"
    );
    message
}

/// Run a script with the tools `t` and `u` (both counted) and return the result and how often
/// each ran.
async fn scripted(
    name: &str,
    script: script::ScriptController,
) -> (ResultResult, usize, usize, Vec<Value>) {
    let harness = Harness::new();
    let t = Counting::new(
        ScriptedTool::new("t", vec![], true).then(ToolOutput::new(json!({"ok": true}))),
    );
    let u = Counting::new(
        ScriptedTool::new("u", vec![], true).then(ToolOutput::new(json!({"ok": true}))),
    );
    let (t_count, u_count) = (t.count.clone(), u.count.clone());
    let engine = harness
        .builder()
        .controller("c", controller(script))
        .tool(tool(t))
        .tool(tool(u))
        .build()
        .unwrap();
    let run = start(&engine, name, tool_config(&["t", "u"])).await;
    let result = ended(&engine, &run).await;
    let events = all_events(&engine, &run).await;
    harness.check.assert_clean();
    (
        result,
        t_count.load(Ordering::SeqCst),
        u_count.load(Ordering::SeqCst),
        events,
    )
}

#[tokio::test]
async fn a_script_whose_arguments_drift_is_stopped_before_anything_else_runs() {
    // The script reads a value the engine does not record (here a counter; in real code the
    // clock or a random number), so its replay asks for other arguments than it recorded.
    let calls = Arc::new(AtomicUsize::new(0));
    let script = script::controller(move |ctx: ScriptContext| {
        let calls = calls.clone();
        async move {
            let n = calls.fetch_add(1, Ordering::SeqCst);
            ctx.tool("t", json!({"n": n})).await?;
            ctx.tool("u", json!({})).await?;
            ctx.success(json!({}))
        }
    });
    let (result, t, u, events) = scripted("drifting-arguments", script).await;
    let message = not_deterministic(&result);
    assert!(message.contains("step 1 asked for tool t"), "{message}");
    assert_eq!((t, u), (1, 0), "nothing ran after the drift");
    assert_eq!(count(&events, "step.decided"), 1);
}

#[tokio::test]
async fn a_script_that_asks_for_another_action_on_replay_is_detected() {
    let calls = Arc::new(AtomicUsize::new(0));
    let script = script::controller(move |ctx: ScriptContext| {
        let calls = calls.clone();
        async move {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                ctx.tool("t", json!({})).await?;
            } else {
                ctx.tool("u", json!({})).await?;
            }
            ctx.success(json!({}))
        }
    });
    let (result, t, u, _) = scripted("drifting-tool", script).await;
    let message = not_deterministic(&result);
    assert!(message.contains("journal records tool t"), "{message}");
    assert_eq!((t, u), (1, 0));
}

#[tokio::test]
async fn a_script_that_asks_for_another_kind_of_action_on_replay_is_detected() {
    let calls = Arc::new(AtomicUsize::new(0));
    let script = script::controller(move |ctx: ScriptContext| {
        let calls = calls.clone();
        async move {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                ctx.tool("t", json!({})).await?;
            } else {
                ctx.model("coder", json!({})).await?;
            }
            ctx.success(json!({}))
        }
    });
    let (result, t, _, _) = scripted("drifting-kind", script).await;
    let message = not_deterministic(&result);
    assert!(message.contains("asked for model coder"), "{message}");
    assert_eq!(t, 1);
}

#[tokio::test]
async fn a_script_that_ends_before_its_journal_is_detected() {
    let calls = Arc::new(AtomicUsize::new(0));
    let script = script::controller(move |ctx: ScriptContext| {
        let calls = calls.clone();
        async move {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                ctx.tool("t", json!({})).await?;
            }
            ctx.success(json!({"done": true}))
        }
    });
    let (result, t, _, events) = scripted("ending-early", script).await;
    let message = not_deterministic(&result);
    assert!(
        message.contains("ended after 0 steps, but the journal records 1"),
        "{message}"
    );
    assert_eq!(t, 1);
    assert_eq!(
        count(&events, "run.completed"),
        0,
        "the early finish was not accepted"
    );
}

#[tokio::test]
async fn a_script_changed_between_engines_is_detected_when_the_run_moves() {
    let harness = Harness::new();
    let version = |version: u64| {
        script::controller(move |ctx: ScriptContext| async move {
            ctx.tool("t", json!({"version": version})).await?;
            ctx.tool("u", json!({})).await?;
            ctx.success(json!({}))
        })
    };
    let t = Counting::new(
        ScriptedTool::new("t", vec![], true).then(ToolOutput::new(json!({"ok": true}))),
    );
    let u = Counting::new(
        ScriptedTool::new("u", vec![], true).then(ToolOutput::new(json!({"ok": true}))),
    );
    let build = |script: script::ScriptController| {
        harness
            .builder()
            .controller("c", controller(script))
            .tool(tool(t.share()))
            .tool(tool(u.share()))
            .build()
            .unwrap()
    };
    let first = build(version(1));
    let config = config(
        json!({"version": 1, "controller": {"kind": "builtin", "name": "c"}, "tools": ["t", "u"], "policy": {"default": "defer"}}),
    );
    let run = start(&first, "changed-script", config).await;
    let asked = settle(&first, &run).await;
    assert_eq!(asked.status, RunStatus::AwaitingApproval);
    let request = asked.pending[0].id().clone();
    drop(first);

    // The host deploys a new version of the script while the approval is pending.
    let second = build(version(2));
    second
        .resolve(
            &run,
            &request,
            ResolveResponse::Approval(ApprovalResponse::allow()),
        )
        .await
        .unwrap();
    let result = ended(&second, &run).await;
    let message = not_deterministic(&result);
    assert!(message.contains("step 1 asked for tool t"), "{message}");
    assert_eq!(
        t.executions(),
        1,
        "the approved action was the one the old script decided, and it ran once"
    );
    assert_eq!(u.executions(), 0, "the new script decided nothing");
    harness.check.assert_clean();
}
