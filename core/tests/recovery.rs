//! Recovery (section 10.3): a store that fails or crashes at every persistence boundary in turn,
//! a fresh engine that resumes the run, and the reconciliation of interrupted effects.

mod support;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reins_core::controller::{DecideCall, Decision, FnController};
use reins_core::engine::Engine;
use reins_core::model::ScriptedProvider;
use reins_core::store::{MemoryStore, Store};
use reins_core::testing::{Fault, FaultyStore};
use reins_core::tool::{Reconciliation, ScriptedTool, Tool, ToolCall, ToolOutput};
use reins_core::wire::MessageKind;
use reins_protocol::capability::{Capability, CapabilitySet};
use reins_protocol::common::{EffectClass, RunStatus};
use reins_protocol::controller::{Action, ControllerEvent};
use reins_protocol::host::{ResultResult, StartParams};
use reins_protocol::ident::RunId;
use reins_protocol::ErrorObject;
use serde_json::{json, Map, Value};
use support::*;

const PATCHED: &str =
    "def shout(text):\n    if not text:\n        return \"\"\n    return text.upper() + \"!\"\n";
/// More than the engine's lease (60 s): the crashed owner's lease has expired.
const AFTER_LEASE_MS: u64 = 61_000;

fn action(value: Value) -> Action {
    serde_json::from_value(value).unwrap()
}

/// Model, patch, check, finish.
fn decide(call: DecideCall) -> Result<Decision, ErrorObject> {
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
            result: Ok(output), ..
        } => json!({"type": "finish", "output": {"checked": output.value["passed"]}}),
        ControllerEvent::Tool {
            result: Err(error), ..
        }
        | ControllerEvent::Model {
            result: Err(error), ..
        } => {
            json!({"type": "fail", "error": {"code": "blocked", "message": "an action failed", "data": {"cause": error.to_value()}}})
        }
        other => {
            json!({"type": "fail", "error": {"code": "internal", "message": format!("unexpected {}", other.event_type())}})
        }
    };
    Ok(Decision::new(Map::new(), action(next)))
}

/// How often [`Reconciling`] answered `applied` and `not_applied` (only the sweep uses it).
static APPLIED: AtomicUsize = AtomicUsize::new(0);
static NOT_APPLIED: AtomicUsize = AtomicUsize::new(0);
/// How many decide requests the sweep sent again after a recovery.
static RESENT: AtomicUsize = AtomicUsize::new(0);

/// The patch tool with reconciliation: it inspects the workspace to tell whether the patch is
/// there.
struct Reconciling(reins_core::tool::FnTool);

#[async_trait::async_trait]
impl Tool for Reconciling {
    fn spec(&self) -> reins_protocol::common::ToolSpec {
        self.0.spec()
    }

    fn patch(&self, args: &Map<String, Value>) -> Option<String> {
        self.0.patch(args)
    }

    async fn invoke(
        &self,
        call: ToolCall,
        progress: reins_core::call::ProgressSink,
        cancel: reins_core::call::CancelToken,
    ) -> Result<ToolOutput, ErrorObject> {
        self.0.invoke(call, progress, cancel).await
    }

    async fn reconcile(&self, call: ToolCall) -> Reconciliation {
        let Some(workspace) = call.workspace else {
            return Reconciliation::Unknown;
        };
        let content = workspace
            .read("shout.py")
            .await
            .ok()
            .flatten()
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
        match content.as_deref() {
            Some(PATCHED) => match workspace.revision().await {
                Ok(revision) => {
                    APPLIED.fetch_add(1, Ordering::SeqCst);
                    Reconciliation::Applied(ToolOutput::new(json!({"revision": revision})))
                }
                Err(_) => Reconciliation::Unknown,
            },
            Some(SHOUT) => {
                NOT_APPLIED.fetch_add(1, Ordering::SeqCst);
                Reconciliation::NotApplied
            }
            _ => Reconciliation::Unknown,
        }
    }
}

/// Every decide request sent, by request ID, besides the schema check of the harness.
struct Requests {
    check: Arc<reins_core::wire::SchemaCheck>,
    sent: Mutex<BTreeMap<String, Vec<Value>>>,
}

impl reins_core::wire::Tap for Requests {
    fn message(&self, kind: MessageKind, message: &Value) {
        self.check.message(kind, message);
        if kind == MessageKind::DecideRequest {
            self.sent
                .lock()
                .unwrap()
                .entry(message["id"].as_str().unwrap().to_owned())
                .or_default()
                .push(message.clone());
        }
    }
}

impl Requests {
    /// A request sent again after a recovery has the same content (section 10.3).
    fn assert_resent_unchanged(&self, case: &str) {
        for (id, sent) in self.sent.lock().unwrap().iter() {
            RESENT.fetch_add(sent.len() - 1, Ordering::SeqCst);
            assert!(
                sent.iter().all(|request| request == &sent[0]),
                "{case}: request {id} changed when sent again: {sent:#?}"
            );
        }
    }
}

/// The effects of a run, shared by every engine of one test as one deployment's code would be.
struct Fixtures {
    provider: Arc<ScriptedProvider>,
    patch: Counting,
    check: Arc<ScriptedTool>,
    requests: Arc<Requests>,
}

impl Fixtures {
    fn new() -> Self {
        let check = ScriptedTool::new("check", vec![EffectClass::FsRead, EffectClass::Exec], true)
            .then(ToolOutput::new(json!({"passed": true})).with_evidence(
                "tests".parse().unwrap(),
                true,
                Some("2 of 2 tests passed"),
            ));
        Self {
            provider: provider(&[("coder", json!({"patch": SECOND_PATCH}))]),
            patch: Counting::new(Reconciling(apply_patch_tool())),
            check: Arc::new(check),
            requests: Arc::new(Requests {
                check: Arc::new(reins_core::wire::SchemaCheck::new()),
                sent: Mutex::default(),
            }),
        }
    }

    fn engine(&self, harness: &Harness, store: Arc<dyn Store>) -> Engine {
        harness
            .builder()
            .store(store)
            .tap(self.requests.clone())
            .controller(
                "loop",
                controller(
                    FnController::new(decide)
                        .with_capabilities(CapabilitySet::base().with(Capability::Budget)),
                ),
            )
            .model_provider("scripted", self.provider.clone())
            .tool(tool(self.patch.share()))
            .tool(self.check.clone())
            .build()
            .unwrap()
    }
}

fn params() -> StartParams {
    let config = config(json!({
        "version": 1,
        "controller": {"kind": "builtin", "name": "loop"},
        "models": {"coder": {"provider": "scripted"}},
        "tools": ["apply_patch", "check"],
        "policy": {"default": "allow"},
        "verify": {"require": ["tests"]},
        "grants": ["fs.read", "fs.write", "exec"],
        "budget": {"max_steps": 50, "max_elapsed_ms": 3_600_000}
    }));
    start_params(
        "faulty",
        json!({"task": TASK}),
        Some(shout_workspace(&all_grants())),
        config,
    )
}

/// What must not depend on crashes: everything but call IDs, sequence numbers and elapsed time.
fn essence(result: &ResultResult) -> Value {
    let mut evidence = serde_json::to_value(&result.evidence).unwrap();
    for item in evidence.as_array_mut().unwrap() {
        let item = item.as_object_mut().unwrap();
        item.remove("call");
        item.remove("seq");
    }
    json!({
        "status": result.status,
        "output": result.output,
        "diffs": result.diffs,
        "evidence": evidence,
        "error": result.error,
        "steps": result.usage.steps,
        "tokens": [result.usage.input_tokens, result.usage.output_tokens],
        "pending": result.pending.len(),
    })
}

async fn completed(engine: &Engine, run: &RunId) -> Vec<Value> {
    wait_for_events(engine, run, |events| {
        events
            .last()
            .is_some_and(|event| event["type"] == "run.completed" || event["type"] == "run.failed")
    })
    .await
}

/// Wait until the scripted tool crashed after its effect.
async fn crashed(tool: &ScriptedTool) {
    tokio::time::timeout(Duration::from_secs(5), tool.crashed().notified())
        .await
        .expect("the tool never ran");
}

fn contiguous(events: &[Value]) {
    for (index, event) in events.iter().enumerate() {
        assert_eq!(event["seq"], json!(index as u64 + 1), "{events:#?}");
    }
}

#[tokio::test]
async fn a_fresh_engine_finishes_the_run_after_a_fault_at_every_persistence_boundary() {
    // The run without faults, counting its writes.
    let harness = Harness::new();
    let fixtures = Fixtures::new();
    let counting = Arc::new(FaultyStore::counting(Arc::new(harness.store.clone())));
    let engine = fixtures.engine(&harness, counting.clone());
    let run = engine.start(params()).await.unwrap().run;
    completed(&engine, &run).await;
    let baseline = engine.result(&run, None).await.unwrap();
    assert_eq!(baseline.status, RunStatus::Completed, "{baseline:?}");
    let boundaries = counting.writes();
    assert!(
        boundaries >= 6,
        "create, then a commit per step: {boundaries}"
    );
    assert_eq!(fixtures.patch.executions(), 1);

    for boundary in 1..=boundaries {
        for fault in [Fault::Fail, Fault::Crash] {
            let case = format!("{fault:?} at write {boundary} of {boundaries}");
            let harness = Harness::new();
            let fixtures = Fixtures::new();
            let faulty = Arc::new(FaultyStore::new(
                Arc::new(harness.store.clone()),
                boundary,
                fault,
            ));
            let first = fixtures.engine(&harness, faulty.clone());
            let started = first.start(params()).await;
            assert_eq!(
                started.is_err(),
                boundary == 1,
                "{case}: start fails exactly when its own write does"
            );
            for _ in 0..400 {
                if faulty.tripped() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            assert!(faulty.tripped(), "{case}: the fault never happened");
            // The process dies.
            drop(first);

            let second = fixtures.engine(&harness, Arc::new(harness.store.clone()));
            let run = run_id("faulty");
            let stored = harness.store.load(&run).await.unwrap();
            match stored {
                None => {
                    // Nothing was persisted: the host's retry of `start` is the recovery.
                    assert_eq!((boundary, fault), (1, Fault::Fail), "{case}");
                    second.start(params()).await.unwrap();
                }
                Some(stored) => {
                    let status = stored.record["status"].as_str().unwrap().to_owned();
                    if status == "running" {
                        // The dead owner's lease still holds.
                        let owned = second.resume(&run).await.unwrap_err();
                        assert_eq!(code(&owned), "conflict", "{case}");
                    }
                    harness.clock.advance(AFTER_LEASE_MS);
                    second.resume(&run).await.unwrap();
                }
            }
            let events = completed(&second, &run).await;
            let result = second.result(&run, None).await.unwrap();
            assert_eq!(essence(&result), essence(&baseline), "{case}");
            assert_eq!(
                fixtures.patch.executions(),
                1,
                "{case}: the patch, which is not idempotent, ran exactly once"
            );
            assert_eq!(
                file(&harness, &run, "shout.py").await.as_deref(),
                Some(PATCHED),
                "{case}"
            );
            contiguous(&events);
            assert_eq!(count(&events, "run.completed"), 1, "{case}");
            assert_eq!(count(&events, "run.started"), 1, "{case}");
            fixtures.requests.assert_resent_unchanged(&case);
            fixtures.requests.check.assert_clean();
        }
    }
    // Both outcomes of reconciliation were exercised: a fault between the started mark and the
    // effect (not applied, so the engine executes it) and one between the effect and its result
    // (applied, so the engine records the result without executing again).
    assert!(APPLIED.load(Ordering::SeqCst) >= 1 && NOT_APPLIED.load(Ordering::SeqCst) >= 1);
    assert!(
        RESENT.load(Ordering::SeqCst) >= 1,
        "some faults fell between a decide request and its decision"
    );
    println!(
        "{boundaries} persistence boundaries, each failed and crashed; {} decide requests sent again unchanged",
        RESENT.load(Ordering::SeqCst)
    );
}

/// A run whose non-idempotent tool did its effect and then the process died.
async fn crash_during(
    tool_under_test: ScriptedTool,
) -> (Harness, Arc<ScriptedTool>, Engine, RunId) {
    let harness = Harness::new();
    let deploy = Arc::new(tool_under_test);
    let decide = |call: DecideCall| -> Result<Decision, ErrorObject> {
        let next = match &call.event {
            ControllerEvent::Start => {
                json!({"type": "tool", "name": "deploy", "args": {"target": "staging"}})
            }
            ControllerEvent::Tool {
                result: Ok(output), ..
            } => json!({"type": "finish", "output": output.value}),
            ControllerEvent::Tool {
                result: Err(error), ..
            } => {
                json!({"type": "fail", "error": {"code": "blocked", "message": "deploy failed", "data": {"cause": error.to_value()}}})
            }
            other => {
                json!({"type": "fail", "error": {"code": "internal", "message": format!("unexpected {}", other.event_type())}})
            }
        };
        Ok(Decision::new(Map::new(), action(next)))
    };
    let build = |harness: &Harness| {
        harness
            .builder()
            .controller("deploy", controller(FnController::new(decide)))
            .tool(deploy.clone())
            .build()
            .unwrap()
    };
    let config = config(json!({
        "version": 1,
        "controller": {"kind": "builtin", "name": "deploy"},
        "tools": ["deploy"],
        "policy": {"default": "allow"},
        "grants": ["net"]
    }));
    let first = build(&harness);
    let run = first
        .start(start_params("deploy", json!({}), None, config))
        .await
        .unwrap()
        .run;
    crashed(&deploy).await;
    drop(first);
    harness.clock.advance(AFTER_LEASE_MS);
    let second = build(&harness);
    second.resume(&run).await.unwrap();
    (harness, deploy, second, run)
}

#[tokio::test]
async fn an_effect_that_happened_before_the_crash_is_reconciled_as_applied() {
    let deploy = ScriptedTool::new("deploy", vec![EffectClass::Net], false)
        .then(ToolOutput::new(json!({"deployed": "v2"})))
        .crash_after_effect(1);
    let (harness, deploy, engine, run) = crash_during(deploy).await;
    let result = ended(&engine, &run).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(result.output, Some(json!({"deployed": "v2"})));
    assert_eq!(deploy.total_executions(), 1, "never executed twice");
    assert_eq!(deploy.reconciled().len(), 1);
    let events = all_events(&engine, &run).await;
    assert_eq!(
        count(&events, "tool.started"),
        1,
        "no second execution, so no second start"
    );
    assert_eq!(count(&events, "run.resumed"), 1);
    harness.check.assert_clean();
}

#[tokio::test]
async fn an_effect_whose_outcome_cannot_be_determined_reaches_the_controller_as_unknown_outcome() {
    let deploy = ScriptedTool::new("deploy", vec![EffectClass::Net], false)
        .then(ToolOutput::new(json!({"deployed": "v2"})))
        .crash_after_effect(1)
        .reconcile_unknown();
    let (harness, deploy, engine, run) = crash_during(deploy).await;
    let result = ended(&engine, &run).await;
    assert_eq!(result.status, RunStatus::Failed);
    assert_eq!(
        result.error.unwrap().data.unwrap()["cause"]["code"],
        "unknown_outcome"
    );
    assert_eq!(deploy.total_executions(), 1);
    let events = all_events(&engine, &run).await;
    let failed = events
        .iter()
        .find(|event| event["type"] == "tool.failed")
        .unwrap();
    assert_eq!(failed["error"]["code"], "unknown_outcome");
    harness.check.assert_clean();
}

#[tokio::test]
async fn an_idempotent_tool_is_executed_again() {
    let deploy = ScriptedTool::new("deploy", vec![EffectClass::Net], true)
        .then(ToolOutput::new(json!({"deployed": "v2"})))
        .crash_after_effect(1);
    let (harness, deploy, engine, run) = crash_during(deploy).await;
    let result = ended(&engine, &run).await;
    assert_eq!(result.status, RunStatus::Completed);
    assert_eq!(
        deploy.executions("deploy/0"),
        2,
        "re-executed under the same effect ID"
    );
    assert!(
        deploy.reconciled().is_empty(),
        "idempotent tools are not reconciled"
    );
    let events = all_events(&engine, &run).await;
    let started: Vec<&Value> = events
        .iter()
        .filter(|event| event["type"] == "tool.started")
        .collect();
    assert_eq!(started.len(), 2);
    assert_eq!(started[0]["effect"], started[1]["effect"]);
    assert_ne!(
        started[0]["call"], started[1]["call"],
        "each attempt is a new call"
    );
    harness.check.assert_clean();
}

#[tokio::test]
async fn recover_all_resumes_the_runs_nobody_owns() {
    let harness = Harness::new();
    let deploy = Arc::new(
        ScriptedTool::new("deploy", vec![EffectClass::Net], false)
            .then(ToolOutput::new(json!({"deployed": "v2"})))
            .crash_after_effect(1),
    );
    let build = |harness: &Harness, store: MemoryStore| {
        harness
            .builder()
            .store(Arc::new(store))
            .controller(
                "deploy",
                controller(FnController::new(|call: DecideCall| {
                    let next = match &call.event {
                        ControllerEvent::Start => {
                            json!({"type": "tool", "name": "deploy", "args": {}})
                        }
                        _ => json!({"type": "finish", "output": {"done": true}}),
                    };
                    Ok(Decision::new(Map::new(), action(next)))
                })),
            )
            .tool(deploy.clone())
            .build()
            .unwrap()
    };
    let config = config(
        json!({"version": 1, "controller": {"kind": "builtin", "name": "deploy"}, "tools": ["deploy"], "policy": {"default": "allow"}, "grants": ["net"]}),
    );
    let first = build(&harness, harness.store.clone());
    let run = first
        .start(start_params("orphan", json!({}), None, config))
        .await
        .unwrap()
        .run;
    crashed(&deploy).await;
    drop(first);

    let second = build(&harness, harness.store.clone());
    assert!(
        second.recover_all().await.unwrap().is_empty(),
        "the lease has not expired yet"
    );
    harness.clock.advance(AFTER_LEASE_MS);
    assert_eq!(second.recover_all().await.unwrap(), vec![run.clone()]);
    let result = ended(&second, &run).await;
    assert_eq!(result.status, RunStatus::Completed);
    assert_eq!(deploy.total_executions(), 1);
}

// ---------------------------------------------------------------------------------------------
// Reconciliation during the call (section 10.3, revision 1.4): a tool that is not idempotent and
// reports `unknown_outcome` (its process exited, its lease expired) is reconciled at once.

/// A tool whose call always loses its process: `invoke` reports `unknown_outcome`, `reconcile`
/// answers what the test chose.
struct LostProcess {
    idempotent: bool,
    answer: fn() -> Reconciliation,
    executions: Arc<AtomicUsize>,
    reconciled: Arc<AtomicUsize>,
}

impl LostProcess {
    fn new(idempotent: bool, answer: fn() -> Reconciliation) -> Self {
        Self {
            idempotent,
            answer,
            executions: Arc::default(),
            reconciled: Arc::default(),
        }
    }
}

const LOST: &str = "the worker serving the call exited";

#[async_trait::async_trait]
impl Tool for LostProcess {
    fn spec(&self) -> reins_protocol::common::ToolSpec {
        spec(json!({
            "name": "deploy",
            "description": "Deploys; its worker exits during the call.",
            "input_schema": {"type": "object"},
            "effects": ["net"],
            "idempotent": self.idempotent
        }))
    }

    async fn invoke(
        &self,
        _call: ToolCall,
        _progress: reins_core::call::ProgressSink,
        _cancel: reins_core::call::CancelToken,
    ) -> Result<ToolOutput, ErrorObject> {
        self.executions.fetch_add(1, Ordering::SeqCst);
        Err(
            ErrorObject::new(reins_protocol::ErrorCode::UnknownOutcome, LOST)
                .with_data("exit_code", 137),
        )
    }

    async fn reconcile(&self, _call: ToolCall) -> Reconciliation {
        self.reconciled.fetch_add(1, Ordering::SeqCst);
        (self.answer)()
    }
}

/// Deploy once, then finish with what came back: `{"value": …}` or `{"error": …}`.
fn deploy_once(call: DecideCall) -> Result<Decision, ErrorObject> {
    let next = match &call.event {
        ControllerEvent::Start => json!({"type": "tool", "name": "deploy", "args": {}}),
        ControllerEvent::Tool {
            result: Ok(output), ..
        } => json!({"type": "finish", "output": {"value": output.value}}),
        ControllerEvent::Tool {
            result: Err(error), ..
        } => json!({"type": "finish", "output": {"error": error.to_value()}}),
        other => {
            json!({"type": "fail", "error": {"code": "internal", "message": format!("unexpected {}", other.event_type())}})
        }
    };
    Ok(Decision::new(Map::new(), action(next)))
}

/// Run `deploy_once` with `tool`; the result and the events.
async fn lose_process(
    harness: &Harness,
    tool: LostProcess,
    run: &str,
) -> (ResultResult, Vec<Value>) {
    let engine = harness
        .builder()
        .controller("deploy", controller(FnController::new(deploy_once)))
        .tool(Arc::new(tool))
        .build()
        .unwrap();
    let config = config(json!({
        "version": 1,
        "controller": {"kind": "builtin", "name": "deploy"},
        "tools": ["deploy"],
        "policy": {"default": "allow"},
        "grants": ["net"]
    }));
    let run = engine
        .start(start_params(run, json!({}), None, config))
        .await
        .unwrap()
        .run;
    let result = ended(&engine, &run).await;
    let events = all_events(&engine, &run).await;
    contiguous(&events);
    (result, events)
}

fn reconciled_outcomes(events: &[Value]) -> Vec<Value> {
    events
        .iter()
        .filter(|event| event["type"] == "effect.reconciled")
        .map(|event| event["outcome"].clone())
        .collect()
}

fn failure(result: &ResultResult) -> ErrorObject {
    serde_json::from_value(result.output.as_ref().unwrap()["error"].clone()).unwrap()
}

#[tokio::test]
async fn a_tool_that_loses_its_process_is_reconciled_at_once() {
    let harness = Harness::new();
    let tool = LostProcess::new(false, || {
        Reconciliation::Applied(ToolOutput::new(json!({"deployed": true})))
    });
    let (executions, reconciled) = (tool.executions.clone(), tool.reconciled.clone());
    let (result, events) = lose_process(&harness, tool, "lost-applied").await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(
        result.output,
        Some(json!({"value": {"deployed": true}})),
        "{:?}",
        types(&events)
    );
    assert_eq!(reconciled_outcomes(&events), [json!("applied")]);
    let at = |kind: &str| types(&events).iter().position(|seen| seen == kind);
    assert!(at("effect.reconciled") < at("tool.completed"));
    assert_eq!(count(&events, "tool.failed"), 0);
    assert_eq!(executions.load(Ordering::SeqCst), 1);
    assert_eq!(reconciled.load(Ordering::SeqCst), 1);
    harness.check.assert_clean();
}

#[tokio::test]
async fn unknown_during_the_call_keeps_the_tools_message_as_cause() {
    let harness = Harness::new();
    let tool = LostProcess::new(false, || Reconciliation::Unknown);
    let reconciled = tool.reconciled.clone();
    let (result, events) = lose_process(&harness, tool, "lost-unknown").await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(reconciled_outcomes(&events), [json!("unknown")]);
    assert_eq!(reconciled.load(Ordering::SeqCst), 1);
    let error = failure(&result);
    assert_eq!(error.code, reins_protocol::ErrorCode::UnknownOutcome);
    assert_eq!(error.message, LOST);
    let started = events
        .iter()
        .find(|event| event["type"] == "tool.started")
        .unwrap();
    assert_eq!(error.data_member("effect"), Some(&started["effect"]));
    let cause = error.cause().expect("the tool's error is the cause");
    assert_eq!(cause.code, reins_protocol::ErrorCode::UnknownOutcome);
    assert_eq!(cause.message, LOST);
    assert_eq!(cause.data_member("exit_code"), Some(&json!(137)));
    harness.check.assert_clean();
}

#[tokio::test]
async fn not_applied_during_the_call_fails_retryably_without_executing_again() {
    let harness = Harness::new();
    let tool = LostProcess::new(false, || Reconciliation::NotApplied);
    let (executions, reconciled) = (tool.executions.clone(), tool.reconciled.clone());
    let (result, events) = lose_process(&harness, tool, "lost-not-applied").await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(reconciled_outcomes(&events), [json!("not_applied")]);
    let error = failure(&result);
    assert_eq!(error.code, reins_protocol::ErrorCode::ToolFailed);
    assert_eq!(error.retryable, Some(true));
    assert_eq!(error.cause().unwrap().message, LOST);
    assert_eq!(count(&events, "tool.started"), 1);
    assert_eq!(executions.load(Ordering::SeqCst), 1);
    assert_eq!(reconciled.load(Ordering::SeqCst), 1);
    harness.check.assert_clean();
}

#[tokio::test]
async fn an_idempotent_tool_reporting_unknown_is_not_reconciled() {
    let harness = Harness::new();
    let tool = LostProcess::new(true, || Reconciliation::NotApplied);
    let (executions, reconciled) = (tool.executions.clone(), tool.reconciled.clone());
    let (result, events) = lose_process(&harness, tool, "lost-idempotent").await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert!(reconciled_outcomes(&events).is_empty());
    assert_eq!(count(&events, "tool.failed"), 1);
    assert_eq!(executions.load(Ordering::SeqCst), 1);
    assert_eq!(reconciled.load(Ordering::SeqCst), 0);
    harness.check.assert_clean();
}

#[tokio::test]
async fn an_output_found_by_reconciliation_is_checked_like_a_returned_one() {
    let harness = Harness::new();
    let tool = LostProcess::new(false, || {
        let mut value = json!(1);
        for _ in 0..=reins_protocol::depth::MAX_VALUE_DEPTH {
            value = json!([value]);
        }
        Reconciliation::Applied(ToolOutput::new(value))
    });
    let (result, events) = lose_process(&harness, tool, "lost-deep").await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(reconciled_outcomes(&events), [json!("applied")]);
    let error = failure(&result);
    assert_eq!(error.code, reins_protocol::ErrorCode::ValidationFailed);
    assert_eq!(error.data_member("reason"), Some(&json!("too_deep")));
    harness.check.assert_clean();
}

/// A tool whose call takes `spends` milliseconds of the engine's clock before its process is
/// lost; it records the `deadline_ms` of the call and of the reconciliation.
struct SlowLoss {
    clock: Arc<reins_core::time::ManualClock>,
    spends: u64,
    deadlines: Arc<Mutex<Vec<u64>>>,
}

#[async_trait::async_trait]
impl Tool for SlowLoss {
    fn spec(&self) -> reins_protocol::common::ToolSpec {
        spec(json!({
            "name": "deploy",
            "description": "Deploys slowly; its worker exits during the call.",
            "input_schema": {"type": "object"},
            "effects": ["net"],
            "idempotent": false
        }))
    }

    async fn invoke(
        &self,
        call: ToolCall,
        _progress: reins_core::call::ProgressSink,
        _cancel: reins_core::call::CancelToken,
    ) -> Result<ToolOutput, ErrorObject> {
        self.deadlines.lock().unwrap().push(call.deadline_ms);
        self.clock.advance(self.spends);
        Err(ErrorObject::new(
            reins_protocol::ErrorCode::UnknownOutcome,
            LOST,
        ))
    }

    async fn reconcile(&self, call: ToolCall) -> Reconciliation {
        self.deadlines.lock().unwrap().push(call.deadline_ms);
        Reconciliation::Unknown
    }
}

#[tokio::test]
async fn a_reconciliation_during_the_call_gets_what_is_left_of_its_deadline() {
    let harness = Harness::new();
    let deadlines = Arc::new(Mutex::new(Vec::new()));
    let engine = harness
        .builder()
        .controller("deploy", controller(FnController::new(deploy_once)))
        .tool(Arc::new(SlowLoss {
            clock: harness.clock.clone(),
            spends: 20_000,
            deadlines: deadlines.clone(),
        }))
        .build()
        .unwrap();
    let config = config(json!({
        "version": 1,
        "controller": {"kind": "builtin", "name": "deploy"},
        "tools": ["deploy"],
        "policy": {"default": "allow"},
        "grants": ["net"],
        "deadlines": {"tool_ms": 60_000}
    }));
    let run = engine
        .start(start_params("lost-slowly", json!({}), None, config))
        .await
        .unwrap()
        .run;
    let result = ended(&engine, &run).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(*deadlines.lock().unwrap(), [60_000, 40_000]);
    harness.check.assert_clean();
}

/// A tool that is not idempotent whose worker is lost during the call, and whose reconciliation
/// waits until the engine stops waiting: it records why it was told to stop.
struct WaitingReconcile {
    entered: Arc<tokio::sync::Notify>,
    reasons: Arc<Mutex<Vec<Option<reins_core::call::StopReason>>>>,
}

#[async_trait::async_trait]
impl Tool for WaitingReconcile {
    fn spec(&self) -> reins_protocol::common::ToolSpec {
        spec(json!({
            "name": "deploy",
            "description": "Deploys; its worker exits during the call.",
            "input_schema": {"type": "object"},
            "effects": ["net"],
            "idempotent": false
        }))
    }

    async fn invoke(
        &self,
        _call: ToolCall,
        _progress: reins_core::call::ProgressSink,
        _cancel: reins_core::call::CancelToken,
    ) -> Result<ToolOutput, ErrorObject> {
        Err(ErrorObject::new(
            reins_protocol::ErrorCode::UnknownOutcome,
            LOST,
        ))
    }

    fn restricts_errors(&self) -> bool {
        true
    }

    async fn reconcile_within(
        &self,
        _call: ToolCall,
        cancel: reins_core::call::CancelToken,
    ) -> Reconciliation {
        self.entered.notify_one();
        cancel.cancelled().await;
        self.reasons.lock().unwrap().push(cancel.reason());
        Reconciliation::Unknown
    }
}

#[tokio::test]
async fn a_reconciliation_is_told_why_the_engine_stopped_waiting() {
    // A tool that hands a reconciliation to another party (a restored lease that a worker
    // answers) must tell it whether its deadline passed or its run was cancelled (H4).
    use reins_core::call::StopReason;
    for (name, expected) in [
        ("deadline", StopReason::DeadlineExceeded),
        ("cancel", StopReason::Cancelled),
    ] {
        let harness = Harness::new();
        let entered = Arc::new(tokio::sync::Notify::new());
        let reasons = Arc::new(Mutex::new(Vec::new()));
        let engine = harness
            .builder()
            .controller("deploy", controller(FnController::new(deploy_once)))
            .tool(Arc::new(WaitingReconcile {
                entered: entered.clone(),
                reasons: reasons.clone(),
            }))
            .build()
            .unwrap();
        let config = config(json!({
            "version": 1,
            "controller": {"kind": "builtin", "name": "deploy"},
            "tools": ["deploy"],
            "policy": {"default": "allow"},
            "grants": ["net"],
            "deadlines": {"tool_ms": 60_000}
        }));
        let run = engine
            .start(start_params(name, json!({}), None, config))
            .await
            .unwrap()
            .run;
        tokio::time::timeout(std::time::Duration::from_secs(10), entered.notified())
            .await
            .expect("the engine asks the tool to reconcile with a token");
        if name == "deadline" {
            harness.clock.advance(60_000);
        } else {
            engine.cancel(&run, Some("enough".into())).await.unwrap();
        }
        let result = ended(&engine, &run).await;
        assert!(result.status.is_final(), "{name}: {result:?}");
        // The reconciliation's task observes its token once it is told to stop; it may also be
        // aborted right after, so wait a little for the record.
        for _ in 0..200 {
            if !reasons.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(*reasons.lock().unwrap(), [Some(expected)], "{name}");
        harness.check.assert_clean();
    }
}
