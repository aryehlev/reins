//! Cancellation and late results (10.7), budgets (10.8), signals (10.6), the verification gate
//! (10.9), capability gating (3.3) and model fallback (10.2).

mod support;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reins_core::call::{CancelToken, DeltaSink};
use reins_core::controller::{DecideCall, Decision, FnController};
use reins_core::engine::{ChildSettings, Engine, Notification, Subscription};
use reins_core::model::{
    ModelCall, ModelOutput, ModelProvider, ScriptedProvider, ScriptedResponse,
};
use reins_core::tool::{FnTool, ScriptedTool, ToolOutput};
use reins_protocol::capability::{Capability, CapabilitySet};
use reins_protocol::common::{EffectClass, ModelUsage, RunStatus};
use reins_protocol::controller::{Action, ControllerEvent};
use reins_protocol::host::{ApprovalResponse, PendingRequest, ResolveResponse};
use reins_protocol::ident::RunId;
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::{json, Map, Value};
use support::*;
use tokio::sync::Notify;

fn action(value: Value) -> Action {
    serde_json::from_value(value).unwrap()
}

fn fail_with(error: &ErrorObject) -> Value {
    json!({"type": "fail", "error": {"code": "blocked", "message": "an action failed", "data": {"cause": error.to_value()}}})
}

/// Ask the model again and again; give up on the first error.
fn ask_forever(call: DecideCall) -> Result<Decision, ErrorObject> {
    let next = match &call.event {
        ControllerEvent::Model {
            result: Err(error), ..
        } => fail_with(error),
        _ => json!({"type": "model", "name": "coder", "args": {"prompt": "again"}}),
    };
    Ok(Decision::new(call.state.clone(), action(next)))
}

/// Ask the model once and finish with its value.
fn ask_once(call: DecideCall) -> Result<Decision, ErrorObject> {
    let next = match &call.event {
        ControllerEvent::Start => json!({"type": "model", "name": "coder", "args": {}}),
        ControllerEvent::Model {
            result: Ok(value), ..
        } => json!({"type": "finish", "output": value}),
        ControllerEvent::Model {
            result: Err(error), ..
        }
        | ControllerEvent::Tool {
            result: Err(error), ..
        } => fail_with(error),
        other => {
            json!({"type": "fail", "error": {"code": "internal", "message": format!("unexpected {}", other.event_type())}})
        }
    };
    Ok(Decision::new(call.state.clone(), action(next)))
}

fn model_config(models: Value, extra: Value) -> reins_protocol::config::RunConfig {
    let mut value =
        json!({"version": 1, "controller": {"kind": "builtin", "name": "c"}, "models": models});
    for (key, member) in extra.as_object().unwrap() {
        value[key] = member.clone();
    }
    config(value)
}

async fn start(engine: &Engine, run: &str, config: reins_protocol::config::RunConfig) -> RunId {
    engine
        .start(start_params(run, json!({"task": TASK}), None, config))
        .await
        .unwrap()
        .run
}

/// A provider the test releases by hand: it waits for `open`, sends its deltas, then waits for
/// `finish` and answers. The DeltaSink of its last call is kept, to send late deltas through.
#[derive(Default)]
struct Gated {
    open: Notify,
    finish: Notify,
    deltas: Vec<Value>,
    sink: Mutex<Option<DeltaSink>>,
    token: Mutex<Option<CancelToken>>,
    answered: AtomicBool,
}

#[async_trait::async_trait]
impl ModelProvider for Gated {
    async fn call(
        &self,
        _call: ModelCall,
        deltas: DeltaSink,
        cancel: CancelToken,
    ) -> Result<ModelOutput, ErrorObject> {
        *self.token.lock().unwrap() = Some(cancel);
        *self.sink.lock().unwrap() = Some(deltas.clone());
        self.open.notified().await;
        for delta in &self.deltas {
            deltas.send(delta.clone());
        }
        // Deliberately ignores cancellation: whatever it returns after the call was closed must
        // not change the run.
        self.finish.notified().await;
        self.answered.store(true, Ordering::SeqCst);
        Ok(ModelOutput::new(json!({"text": "late"})))
    }
}

/// The next notification, within a real-time limit.
async fn next(subscription: &mut Subscription) -> Option<Value> {
    match tokio::time::timeout(Duration::from_secs(5), subscription.next())
        .await
        .expect("no notification arrived")
    {
        Some(Notification::Event(event)) => Some(serde_json::to_value(&*event).unwrap()),
        Some(Notification::End) | None => None,
    }
}

// ---------------------------------------------------------------------------------------------
// Cancellation and late results

#[tokio::test]
async fn cancel_during_a_model_stream_closes_the_call_and_discards_what_comes_later() {
    let harness = Harness::new();
    let gated = Arc::new(Gated {
        deltas: vec![json!({"text": "Hel"}), json!({"text": "lo"})],
        ..Gated::default()
    });
    let engine = harness
        .builder()
        .controller("c", controller(FnController::new(ask_once)))
        .model_provider("gated", gated.clone())
        .build()
        .unwrap();
    let run = start(
        &engine,
        "cancel-model",
        model_config(json!({"coder": {"provider": "gated"}}), json!({})),
    )
    .await;
    let mut subscription = engine.subscribe(&run, 0).await.unwrap();
    let mut seen = Vec::new();
    while seen
        .last()
        .is_none_or(|event: &Value| event["type"] != "model.started")
    {
        seen.push(next(&mut subscription).await.unwrap());
    }

    // The model streams; the host sees the deltas as ephemeral events.
    gated.open.notify_one();
    let delta = next(&mut subscription).await.unwrap();
    assert_eq!(delta["type"], "model.delta");
    assert_eq!(delta["ephemeral"], true);
    assert_eq!(
        delta["seq"],
        seen.last().unwrap()["seq"],
        "an ephemeral event carries the last durable seq"
    );

    let cancelled = engine
        .cancel(&run, Some("the user changed their mind".into()))
        .await
        .unwrap();
    assert_eq!(cancelled.status, RunStatus::Cancelled);
    assert!(
        gated.token.lock().unwrap().as_ref().unwrap().is_cancelled(),
        "the call in flight was told to stop"
    );

    // The provider answers after all, and streams more: nothing of it reaches the run.
    let late_sink = gated.sink.lock().unwrap().clone().unwrap();
    assert!(
        !late_sink.send(json!({"text": "late delta"})),
        "a delta after the close is discarded"
    );
    gated.finish.notify_one();
    tokio::time::sleep(Duration::from_millis(30)).await;
    let events = all_events(&engine, &run).await;
    assert_eq!(events.last().unwrap()["type"], "run.cancelled");
    assert_eq!(
        events.last().unwrap()["reason"],
        "the user changed their mind"
    );
    assert_eq!(count(&events, "model.completed"), 0);
    assert_eq!(
        engine.result(&run, None).await.unwrap().status,
        RunStatus::Cancelled
    );

    // The subscription delivers the rest of the log and then ends.
    let mut rest = Vec::new();
    while let Some(event) = next(&mut subscription).await {
        rest.push(event);
    }
    assert!(rest.iter().all(|event| event["type"] != "model.completed"
        && event["delta"] != json!({"text": "late delta"})));
    assert_eq!(rest.last().unwrap()["type"], "run.cancelled");
    // Cancelling again is idempotent.
    assert_eq!(
        engine.cancel(&run, None).await.unwrap().status,
        RunStatus::Cancelled
    );
    harness.check.assert_clean();
}

#[tokio::test]
async fn cancel_during_a_tool_call() {
    let harness = Harness::new();
    let token: Arc<Mutex<Option<CancelToken>>> = Arc::default();
    let started = Arc::new(Notify::new());
    let slow = {
        let token = token.clone();
        let started = started.clone();
        FnTool::new(
            spec(
                json!({"name": "slow", "description": "Never finishes.", "input_schema": {"type": "object"}, "effects": ["fs.read"], "idempotent": true}),
            ),
            move |_call, _progress, cancel| {
                let token = token.clone();
                let started = started.clone();
                async move {
                    *token.lock().unwrap() = Some(cancel);
                    started.notify_one();
                    // Never answers on its own.
                    std::future::pending::<()>().await;
                    Ok(ToolOutput::new(json!({})))
                }
            },
        )
    };
    let decide = |call: DecideCall| -> Result<Decision, ErrorObject> {
        let next = match &call.event {
            ControllerEvent::Start => json!({"type": "tool", "name": "slow", "args": {}}),
            _ => json!({"type": "finish", "output": {"unexpected": true}}),
        };
        Ok(Decision::new(Map::new(), action(next)))
    };
    let engine = harness
        .builder()
        .controller("c", controller(FnController::new(decide)))
        .tool(tool(slow))
        .build()
        .unwrap();
    let config = config(
        json!({"version": 1, "controller": {"kind": "builtin", "name": "c"}, "tools": ["slow"], "policy": {"default": "allow"}, "grants": ["fs.read"]}),
    );
    let run = engine
        .start(start_params(
            "cancel-tool",
            json!({}),
            Some(shout_workspace(&all_grants())),
            config,
        ))
        .await
        .unwrap()
        .run;
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .unwrap();

    engine.cancel(&run, None).await.unwrap();
    assert!(token.lock().unwrap().as_ref().unwrap().is_cancelled());
    let result = engine.result(&run, None).await.unwrap();
    assert_eq!(result.status, RunStatus::Cancelled);
    assert!(result.output.is_none());
    let events = all_events(&engine, &run).await;
    assert_eq!(
        types(&events)[events.len() - 2..],
        ["tool.started", "run.cancelled"]
    );
    harness.check.assert_clean();
}

#[tokio::test]
async fn a_cancelled_run_that_is_not_active_here_is_cancelled_in_the_store() {
    let harness = Harness::new();
    let patch = Counting::new(apply_patch_tool());
    let decide = |call: DecideCall| -> Result<Decision, ErrorObject> {
        let next = match &call.event {
            ControllerEvent::Start => {
                json!({"type": "tool", "name": "apply_patch", "args": {"patch": SECOND_PATCH}})
            }
            _ => json!({"type": "finish", "output": {}}),
        };
        Ok(Decision::new(Map::new(), action(next)))
    };
    let build = || {
        harness
            .builder()
            .controller("c", controller(FnController::new(decide)))
            .tool(tool(patch.share()))
            .build()
            .unwrap()
    };
    let config = config(
        json!({"version": 1, "controller": {"kind": "builtin", "name": "c"}, "tools": ["apply_patch"], "policy": {"default": "defer"}, "grants": ["fs.read", "fs.write"]}),
    );
    let first = build();
    let run = first
        .start(start_params(
            "cancel-stored",
            json!({}),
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
    assert_eq!(
        second
            .cancel(&run, Some("abandoned".into()))
            .await
            .unwrap()
            .status,
        RunStatus::Cancelled
    );
    let events = all_events(&second, &run).await;
    assert_eq!(
        types(&events)[events.len() - 2..],
        ["approval.invalidated", "run.cancelled"]
    );
    let PendingRequest::Approval(approval) = &waiting.pending[0] else {
        panic!()
    };
    let refused = second
        .resolve(
            &run,
            &approval.id,
            ResolveResponse::Approval(ApprovalResponse::allow()),
        )
        .await
        .unwrap_err();
    assert_eq!(code(&refused), "request_not_pending");
    assert_eq!(patch.executions(), 0);
    harness.check.assert_clean();
}

#[tokio::test]
async fn a_reply_after_the_deadline_is_discarded() {
    let harness = Harness::new();
    let gated = Arc::new(Gated::default());
    let engine = harness
        .builder()
        .controller("c", controller(FnController::new(ask_once)))
        .model_provider("gated", gated.clone())
        .build()
        .unwrap();
    let config = model_config(
        json!({"coder": {"provider": "gated"}}),
        json!({"deadlines": {"model_ms": 1000}}),
    );
    let run = start(&engine, "late", config).await;
    wait_for_events(&engine, &run, |events| count(events, "model.started") == 1).await;
    harness.clock.advance(1000);
    let result = ended(&engine, &run).await;
    assert_eq!(result.status, RunStatus::Failed);
    assert_eq!(
        result.error.as_ref().unwrap().data.as_ref().unwrap()["cause"]["code"],
        "deadline_exceeded"
    );
    let before = all_events(&engine, &run).await;

    gated.open.notify_one();
    gated.finish.notify_one();
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(
        all_events(&engine, &run).await,
        before,
        "the late reply changed nothing"
    );
    let failed = before
        .iter()
        .find(|event| event["type"] == "model.failed")
        .unwrap();
    assert_eq!(failed["error"]["code"], "deadline_exceeded");
    harness.check.assert_clean();
}

// ---------------------------------------------------------------------------------------------
// Budgets

fn usage(input: u64, output: u64, cost: f64) -> ModelUsage {
    ModelUsage {
        input_tokens: input,
        output_tokens: output,
        cost_usd: Some(cost),
        ..ModelUsage::default()
    }
}

/// Run `ask_forever` under `budget` and return the events.
async fn exhaust(
    name: &str,
    budget: Value,
    capabilities: CapabilitySet,
    seen: Arc<Mutex<Vec<DecideCall>>>,
) -> (Vec<Value>, reins_protocol::host::ResultResult) {
    let harness = Harness::new();
    let provider = ScriptedProvider::always(ScriptedResponse::with_usage(
        json!({"text": "again"}),
        usage(100, 50, 0.01),
    ));
    let recorder = move |call: DecideCall| {
        seen.lock().unwrap().push(call.clone());
        ask_forever(call)
    };
    let engine = harness
        .builder()
        .controller(
            "c",
            controller(FnController::new(recorder).with_capabilities(capabilities)),
        )
        .model_provider("scripted", Arc::new(provider))
        .build()
        .unwrap();
    let run = start(
        &engine,
        name,
        model_config(
            json!({"coder": {"provider": "scripted"}}),
            json!({"budget": budget}),
        ),
    )
    .await;
    let result = ended(&engine, &run).await;
    let events = all_events(&engine, &run).await;
    harness.check.assert_clean();
    (events, result)
}

fn assert_exceeded(
    events: &[Value],
    result: &reins_protocol::host::ResultResult,
    limit: &str,
) -> Value {
    assert_eq!(result.status, RunStatus::Failed);
    let error = result.error.as_ref().unwrap();
    assert_eq!(error.code, ErrorCode::BudgetExceeded);
    assert_eq!(error.data.as_ref().unwrap()["limit"], limit);
    assert_eq!(
        types(events)[events.len() - 2..],
        ["budget.exceeded", "run.failed"],
        "budget.exceeded directly precedes run.failed"
    );
    events[events.len() - 2].clone()
}

#[tokio::test]
async fn max_steps_stops_before_the_next_decide_request() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (events, result) = exhaust(
        "steps",
        json!({"max_steps": 3}),
        CapabilitySet::base().with(Capability::Budget),
        seen.clone(),
    )
    .await;
    let exceeded = assert_exceeded(&events, &result, "max_steps");
    assert_eq!(
        (exceeded["max"].as_f64(), exceeded["used"].as_f64()),
        (Some(3.0), Some(3.0))
    );
    assert_eq!(result.usage.steps, 3);
    assert_eq!(
        count(&events, "model.completed"),
        3,
        "the third model call finished before the limit applied"
    );
    let remaining: Vec<Option<u64>> = seen
        .lock()
        .unwrap()
        .iter()
        .map(|call| call.budget.as_ref().unwrap().steps)
        .collect();
    assert_eq!(
        remaining,
        [Some(3), Some(2), Some(1)],
        "with `budget`, every request says what is left"
    );
}

#[tokio::test]
async fn a_controller_without_the_budget_capability_does_not_see_the_budget() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (events, result) = exhaust(
        "no-budget",
        json!({"max_steps": 2}),
        CapabilitySet::base(),
        seen.clone(),
    )
    .await;
    assert_exceeded(&events, &result, "max_steps");
    assert!(seen
        .lock()
        .unwrap()
        .iter()
        .all(|call| call.budget.is_none()));
}

#[tokio::test]
async fn max_tokens_is_checked_after_each_model_call() {
    let (events, result) = exhaust(
        "tokens",
        json!({"max_tokens": 400}),
        CapabilitySet::base(),
        Arc::default(),
    )
    .await;
    let exceeded = assert_exceeded(&events, &result, "max_tokens");
    assert_eq!(
        (exceeded["max"].as_f64(), exceeded["used"].as_f64()),
        (Some(400.0), Some(450.0))
    );
    assert_eq!(count(&events, "model.completed"), 3);
    assert_eq!(
        (result.usage.input_tokens, result.usage.output_tokens),
        (300, 150)
    );
}

#[tokio::test]
async fn max_cost_usd_is_checked_after_each_model_call() {
    let (events, result) = exhaust(
        "cost",
        json!({"max_cost_usd": 0.025}),
        CapabilitySet::base(),
        Arc::default(),
    )
    .await;
    assert_exceeded(&events, &result, "max_cost_usd");
    assert_eq!(count(&events, "model.completed"), 3);
    assert!((result.usage.cost_usd - 0.03).abs() < 1e-9);
}

#[tokio::test]
async fn max_elapsed_ms_cancels_the_work_in_flight() {
    let harness = Harness::new();
    let provider = ScriptedProvider::new().respond("coder", ScriptedResponse::hang(Vec::new()));
    let engine = harness
        .builder()
        .controller("c", controller(FnController::new(ask_once)))
        .model_provider("scripted", Arc::new(provider))
        .build()
        .unwrap();
    let run = start(
        &engine,
        "elapsed",
        model_config(
            json!({"coder": {"provider": "scripted"}}),
            json!({"budget": {"max_elapsed_ms": 5000}}),
        ),
    )
    .await;
    wait_for_events(&engine, &run, |events| count(events, "model.started") == 1).await;
    harness.clock.advance(4999);
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(
        engine.result(&run, None).await.unwrap().status,
        RunStatus::Running
    );
    harness.clock.advance(1);
    let result = ended(&engine, &run).await;
    let events = all_events(&engine, &run).await;
    let exceeded = assert_exceeded(&events, &result, "max_elapsed_ms");
    assert_eq!(exceeded["used"].as_f64(), Some(5000.0));
    assert_eq!(count(&events, "model.completed"), 0);
    assert_eq!(result.usage.elapsed_ms, 5000);
    harness.check.assert_clean();
}

#[tokio::test]
async fn time_spent_waiting_for_an_approval_does_not_count() {
    let harness = Harness::new();
    let check = ScriptedTool::new("check", vec![EffectClass::FsRead], true)
        .then(ToolOutput::new(json!({"passed": true})));
    let decide = |call: DecideCall| -> Result<Decision, ErrorObject> {
        let next = match &call.event {
            ControllerEvent::Start => json!({"type": "tool", "name": "check", "args": {}}),
            _ => json!({"type": "finish", "output": {"done": true}}),
        };
        Ok(Decision::new(Map::new(), action(next)))
    };
    let engine = harness
        .builder()
        .controller("c", controller(FnController::new(decide)))
        .tool(tool(check))
        .build()
        .unwrap();
    let config = config(json!({
        "version": 1, "controller": {"kind": "builtin", "name": "c"}, "tools": ["check"],
        "policy": {"default": "defer"}, "grants": ["fs.read"], "budget": {"max_elapsed_ms": 1000}
    }));
    let run = engine
        .start(start_params(
            "waiting",
            json!({}),
            Some(shout_workspace(&all_grants())),
            config,
        ))
        .await
        .unwrap()
        .run;
    let waiting = settle(&engine, &run).await;
    assert_eq!(waiting.status, RunStatus::AwaitingApproval);
    harness.clock.advance(3_600_000);
    engine
        .resolve(
            &run,
            waiting.pending[0].id(),
            ResolveResponse::Approval(ApprovalResponse::allow()),
        )
        .await
        .unwrap();
    let result = ended(&engine, &run).await;
    assert_eq!(
        result.status,
        RunStatus::Completed,
        "an hour of waiting is not active time"
    );
    assert_eq!(result.usage.elapsed_ms, 0);
    harness.check.assert_clean();
}

// ---------------------------------------------------------------------------------------------
// Signals

fn signal_capabilities() -> CapabilitySet {
    CapabilitySet::base().with(Capability::Signal)
}

#[tokio::test]
async fn signals_are_delivered_at_the_next_step_boundary() {
    let harness = Harness::new();
    let gate = Arc::new(Notify::new());
    let entered = Arc::new(Notify::new());
    let wait = {
        let gate = gate.clone();
        let entered = entered.clone();
        FnTool::new(
            spec(
                json!({"name": "wait", "description": "Waits for the test.", "input_schema": {"type": "object"}, "effects": [], "idempotent": true}),
            ),
            move |_call, _progress, _cancel| {
                let gate = gate.clone();
                let entered = entered.clone();
                async move {
                    entered.notify_one();
                    gate.notified().await;
                    Ok(ToolOutput::new(json!({})))
                }
            },
        )
    };
    let seen: Arc<Mutex<Vec<DecideCall>>> = Arc::default();
    let recorder = {
        let seen = seen.clone();
        move |call: DecideCall| -> Result<Decision, ErrorObject> {
            seen.lock().unwrap().push(call.clone());
            let next = match &call.event {
                ControllerEvent::Start => json!({"type": "tool", "name": "wait", "args": {}}),
                _ => {
                    let inputs: Vec<Value> = call
                        .signals
                        .iter()
                        .flatten()
                        .map(|signal| signal.input.clone())
                        .collect();
                    json!({"type": "finish", "output": {"signals": inputs}})
                }
            };
            Ok(Decision::new(Map::new(), action(next)))
        }
    };
    let engine = harness
        .builder()
        .controller(
            "c",
            controller(FnController::new(recorder).with_capabilities(signal_capabilities())),
        )
        .tool(tool(wait))
        .build()
        .unwrap();
    let config = config(
        json!({"version": 1, "controller": {"kind": "builtin", "name": "c"}, "tools": ["wait"], "policy": {"default": "allow"}}),
    );
    let run = engine
        .start(start_params("signals", json!({}), None, config))
        .await
        .unwrap()
        .run;
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();

    // Two signals while the tool runs: they do not interrupt it.
    let first = engine
        .signal(&run, json!({"note": "use tabs"}))
        .await
        .unwrap();
    let second = engine
        .signal(&run, json!({"note": "and spaces"}))
        .await
        .unwrap();
    assert_eq!(
        (first.signal.as_str(), second.signal.as_str()),
        ("sig_1", "sig_2")
    );
    assert_eq!(second.seq, first.seq + 1);
    gate.notify_one();

    let result = ended(&engine, &run).await;
    assert_eq!(
        result.output,
        Some(json!({"signals": [{"note": "use tabs"}, {"note": "and spaces"}]}))
    );
    let calls = seen.lock().unwrap().clone();
    assert!(
        calls[0].signals.is_none(),
        "no signal had been accepted before the first request"
    );
    let delivered: Vec<String> = calls[1]
        .signals
        .iter()
        .flatten()
        .map(|signal| signal.id.to_string())
        .collect();
    assert_eq!(delivered, ["sig_1", "sig_2"], "oldest first");

    let events = all_events(&engine, &run).await;
    let kinds = types(&events);
    let decided = kinds
        .iter()
        .rposition(|kind| kind == "step.decided")
        .unwrap();
    assert_eq!(
        kinds[decided + 1..decided + 3],
        ["signal.delivered", "signal.delivered"],
        "delivered with the decision"
    );
    assert_eq!(events[decided + 1]["revision"], events[decided]["revision"]);
    assert!(
        events
            .iter()
            .filter(|event| event["type"] == "signal.accepted")
            .all(|event| event.get("input").is_none()),
        "events never carry signal content"
    );

    let ended_run = engine.signal(&run, json!("too late")).await.unwrap_err();
    assert_eq!(code(&ended_run), "conflict");
    harness.check.assert_clean();
}

#[tokio::test]
async fn a_signal_needs_the_capability() {
    let harness = Harness::new();
    let provider = ScriptedProvider::new().respond("coder", ScriptedResponse::hang(Vec::new()));
    let engine = harness
        .builder()
        .controller("c", controller(FnController::new(ask_once)))
        .model_provider("scripted", Arc::new(provider))
        .build()
        .unwrap();
    let run = start(
        &engine,
        "no-signal",
        model_config(json!({"coder": {"provider": "scripted"}}), json!({})),
    )
    .await;
    let refused = engine.signal(&run, json!("hello")).await.unwrap_err();
    assert_eq!(code(&refused), "unsupported_capability");
    assert_eq!(
        refused.object().data.as_ref().unwrap()["capability"],
        "signal"
    );
    engine.cancel(&run, None).await.unwrap();
}

// ---------------------------------------------------------------------------------------------
// The verification gate

/// Check, then patch, then finish: the evidence is for the revision before the patch.
fn check_then_patch(call: DecideCall) -> Result<Decision, ErrorObject> {
    let mut state = call.state.clone();
    let checks = state.get("checks").and_then(Value::as_u64).unwrap_or(0);
    let next = match &call.event {
        ControllerEvent::Start => {
            state.insert("checks".into(), json!(1));
            json!({"type": "tool", "name": "check", "args": {}})
        }
        ControllerEvent::Tool {
            name,
            result: Ok(_),
        } if name.as_str() == "check" && checks == 1 => {
            json!({"type": "tool", "name": "apply_patch", "args": {"patch": SECOND_PATCH}})
        }
        ControllerEvent::Tool {
            name,
            result: Ok(_),
        } if name.as_str() == "apply_patch" => json!({"type": "finish", "output": {"done": true}}),
        // With `verify`: the gate's answer arrives as an event; check the candidate and retry.
        ControllerEvent::Finish { error } => {
            assert_eq!(error.code, ErrorCode::VerificationFailed);
            state.insert(
                "missing".into(),
                error.data.as_ref().unwrap()["missing"].clone(),
            );
            state.insert("checks".into(), json!(2));
            json!({"type": "tool", "name": "check", "args": {}})
        }
        ControllerEvent::Tool {
            name,
            result: Ok(_),
        } if name.as_str() == "check" => json!({"type": "finish", "output": {"done": true}}),
        other => {
            json!({"type": "fail", "error": {"code": "internal", "message": format!("unexpected {}", other.event_type())}})
        }
    };
    Ok(Decision::new(state, action(next)))
}

async fn gated_run(name: &str, capabilities: CapabilitySet) -> (Harness, Engine, RunId) {
    let harness = Harness::new();
    let check = ScriptedTool::new("check", vec![EffectClass::FsRead, EffectClass::Exec], true)
        .then(ToolOutput::new(json!({"passed": true})).with_evidence(
            "tests".parse().unwrap(),
            true,
            Some("before the patch"),
        ))
        .then(ToolOutput::new(json!({"passed": true})).with_evidence(
            "tests".parse().unwrap(),
            true,
            Some("after the patch"),
        ));
    let engine = harness
        .builder()
        .controller(
            "c",
            controller(FnController::new(check_then_patch).with_capabilities(capabilities)),
        )
        .tool(tool(check))
        .tool(tool(apply_patch_tool()))
        .build()
        .unwrap();
    let config = config(json!({
        "version": 1, "controller": {"kind": "builtin", "name": "c"}, "tools": ["check", "apply_patch"],
        "policy": {"default": "allow"}, "grants": ["fs.read", "fs.write", "exec"], "verify": {"require": ["tests"]}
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
    (harness, engine, run)
}

#[tokio::test]
async fn evidence_for_another_revision_does_not_pass_the_gate() {
    let (harness, engine, run) = gated_run("gate", CapabilitySet::base()).await;
    let result = ended(&engine, &run).await;
    assert_eq!(result.status, RunStatus::Failed);
    let error = result.error.unwrap();
    assert_eq!(error.code, ErrorCode::VerificationFailed);
    assert_eq!(error.data.unwrap()["missing"], json!(["tests"]));
    // The partial result: the candidate's diff, and no evidence (the only item is for the
    // revision before the patch).
    assert_eq!(result.diffs[0].revision, shout_revision(SECOND_PATCHED));
    assert!(result.evidence.is_empty());
    let events = all_events(&engine, &run).await;
    assert_eq!(
        events
            .iter()
            .find(|event| event["type"] == "evidence.recorded")
            .unwrap()["evidence"]["revision"],
        shout_revision(SHOUT).as_str()
    );
    harness.check.assert_clean();
}

#[tokio::test]
async fn with_verify_the_controller_hears_about_the_rejection_and_can_check_the_candidate() {
    let (harness, engine, run) = gated_run(
        "gate-verify",
        CapabilitySet::base().with(Capability::Verify),
    )
    .await;
    let result = ended(&engine, &run).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(
        result.evidence.len(),
        1,
        "only the evidence for the candidate revision"
    );
    assert_eq!(
        result.evidence[0].revision.as_ref().unwrap(),
        &shout_revision(SECOND_PATCHED)
    );
    assert_eq!(
        result.evidence[0].summary.as_deref(),
        Some("after the patch")
    );
    harness.check.assert_clean();
}

// ---------------------------------------------------------------------------------------------
// Capability gating

async fn rejected(name: &str, reply: Value, capabilities: CapabilitySet) -> ErrorObject {
    rejected_by(name, reply, capabilities, ChildSettings::default()).await
}

async fn rejected_by(
    name: &str,
    reply: Value,
    capabilities: CapabilitySet,
    children: ChildSettings,
) -> ErrorObject {
    let harness = Harness::new();
    let decide = move |call: DecideCall| -> Result<Decision, ErrorObject> {
        let mut message = reply.clone();
        message["v"] = json!(1);
        message["id"] = json!(call.id);
        Ok(Decision::from_reply(
            serde_json::from_value(message).unwrap(),
        ))
    };
    let engine = harness
        .builder()
        .children(children)
        .controller(
            "c",
            controller(FnController::new(decide).with_capabilities(capabilities)),
        )
        .tool(tool(
            ScriptedTool::new("t", vec![], true).then(ToolOutput::new(json!({}))),
        ))
        .build()
        .unwrap();
    let config = config(
        json!({"version": 1, "controller": {"kind": "builtin", "name": "c"}, "tools": ["t"], "policy": {"default": "allow"}}),
    );
    let run = engine
        .start(start_params(name, json!({}), None, config))
        .await
        .unwrap()
        .run;
    let result = ended(&engine, &run).await;
    assert_eq!(result.status, RunStatus::Failed);
    let error = result.error.unwrap();
    assert_eq!(error.code, ErrorCode::ControllerFailed);
    let events = all_events(&engine, &run).await;
    assert_eq!(
        count(&events, "step.decided"),
        0,
        "the rejected decision was never accepted"
    );
    harness.check.assert_clean();
    serde_json::from_value(error.data.unwrap()["cause"].clone()).unwrap()
}

#[tokio::test]
async fn actions_and_members_beyond_the_negotiated_capabilities_are_rejected() {
    let input = rejected(
        "no-input",
        json!({"state": {}, "action": {"type": "input", "prompt": "?"}}),
        CapabilitySet::base(),
    )
    .await;
    assert_eq!(input.code, ErrorCode::UnsupportedAction);
    assert_eq!(input.data.unwrap()["type"], "input");

    let emit = rejected(
        "no-emit",
        json!({"state": {}, "action": {"type": "finish", "output": 1}, "emit": [{"name": "x_note"}]}),
        CapabilitySet::base(),
    )
    .await;
    assert_eq!(emit.code, ErrorCode::UnsupportedCapability);
    assert_eq!(emit.data.unwrap()["capability"], "emit");

    let workspace = rejected(
        "no-workspaces",
        json!({"state": {}, "action": {"type": "tool", "name": "t", "args": {}, "workspace": "ws_1"}}),
        CapabilitySet::base(),
    )
    .await;
    assert_eq!(workspace.code, ErrorCode::UnsupportedCapability);
    assert_eq!(workspace.data.unwrap()["capability"], "workspaces");

    // An engine whose settings turn child runs off does not offer `children`, so a controller
    // that claims it still cannot spawn (revision 1.4).
    let spawn = rejected_by(
        "no-children",
        json!({"state": {}, "action": {"type": "spawn", "children": [{"key": "a", "input": 1}]}}),
        CapabilitySet::all(),
        ChildSettings::default().with_enabled(false),
    )
    .await;
    assert_eq!(spawn.code, ErrorCode::UnsupportedAction);
    assert_eq!(spawn.data.unwrap()["type"], "spawn");
    // Nor can a controller that does not claim it, whatever the engine offers.
    let join = rejected(
        "join-not-claimed",
        json!({"state": {}, "action": {"type": "join"}}),
        CapabilitySet::base(),
    )
    .await;
    assert_eq!(join.code, ErrorCode::UnsupportedAction);
    assert_eq!(join.data.unwrap()["type"], "join");
}

// ---------------------------------------------------------------------------------------------
// Model fallback

#[tokio::test]
async fn a_failed_model_call_falls_back_under_the_same_effect() {
    let harness = Harness::new();
    let flaky = ScriptedProvider::always(ScriptedResponse::error(ErrorObject::new(
        ErrorCode::ModelFailed,
        "overloaded",
    )));
    let steady = ScriptedProvider::always(ScriptedResponse::value(json!({"text": "hello"})));
    let flaky = Arc::new(flaky);
    let engine = harness
        .builder()
        .controller("c", controller(FnController::new(ask_once)))
        .model_provider("flaky", flaky.clone())
        .model_provider("steady", Arc::new(steady))
        .build()
        .unwrap();
    let models = json!({"coder": {"provider": "flaky", "model": "big", "fallback": [{"provider": "flaky", "model": "small"}, {"provider": "steady"}]}});
    let run = start(&engine, "fallback", model_config(models, json!({}))).await;
    let result = ended(&engine, &run).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(result.output, Some(json!({"text": "hello"})));

    let events = all_events(&engine, &run).await;
    let started: Vec<&Value> = events
        .iter()
        .filter(|event| event["type"] == "model.started")
        .collect();
    assert_eq!(started.len(), 3);
    let calls: Vec<&Value> = started.iter().map(|event| &event["call"]).collect();
    assert_eq!(
        calls,
        [&json!("call_1"), &json!("call_2"), &json!("call_3")],
        "each attempt is a new call"
    );
    assert!(
        started
            .iter()
            .all(|event| event["effect"] == started[0]["effect"]),
        "under one effect"
    );
    let providers: Vec<&Value> = started.iter().map(|event| &event["provider"]).collect();
    assert_eq!(
        providers,
        [&json!("flaky"), &json!("flaky"), &json!("steady")]
    );
    let failed: Vec<&Value> = events
        .iter()
        .filter(|event| event["type"] == "model.failed")
        .collect();
    assert_eq!(failed.len(), 2);
    let next: Vec<&Value> = failed.iter().map(|event| &event["fallback"]).collect();
    assert_eq!(
        next,
        [&json!("flaky"), &json!("steady")],
        "each failure names the provider tried next"
    );
    let models: Vec<Option<String>> = flaky
        .calls()
        .iter()
        .map(|call| call.model.clone())
        .collect();
    assert_eq!(models, [Some("big".to_owned()), Some("small".to_owned())]);
    harness.check.assert_clean();
}

#[tokio::test]
async fn when_every_target_failed_the_controller_receives_the_error() {
    let harness = Harness::new();
    let flaky = ScriptedProvider::always(ScriptedResponse::error(ErrorObject::new(
        ErrorCode::ModelFailed,
        "overloaded",
    )));
    let engine = harness
        .builder()
        .controller("c", controller(FnController::new(ask_once)))
        .model_provider("flaky", Arc::new(flaky))
        .build()
        .unwrap();
    let models = json!({"coder": {"provider": "flaky", "fallback": [{"provider": "flaky"}]}});
    let run = start(&engine, "no-fallback-left", model_config(models, json!({}))).await;
    let result = ended(&engine, &run).await;
    assert_eq!(
        result.error.unwrap().data.unwrap()["cause"]["code"],
        "model_failed"
    );
    let events = all_events(&engine, &run).await;
    let failed: Vec<&Value> = events
        .iter()
        .filter(|event| event["type"] == "model.failed")
        .collect();
    assert_eq!(failed.len(), 2);
    assert_eq!(failed[0]["fallback"], "flaky");
    assert!(failed[1].get("fallback").is_none(), "no target was left");
    harness.check.assert_clean();
}

// ---------------------------------------------------------------------------------------------
// Large values

#[tokio::test]
async fn values_larger_than_64_kib_travel_in_events_as_artifact_references() {
    let harness = Harness::new();
    let text = "x".repeat(70_000);
    let provider = ScriptedProvider::always(ScriptedResponse::value(json!({"text": text})));
    let engine = harness
        .builder()
        .controller("c", controller(FnController::new(ask_once)))
        .model_provider("scripted", Arc::new(provider))
        .build()
        .unwrap();
    let run = start(
        &engine,
        "large",
        model_config(json!({"coder": {"provider": "scripted"}}), json!({})),
    )
    .await;
    let result = ended(&engine, &run).await;
    assert_eq!(result.status, RunStatus::Completed);
    assert_eq!(
        result.output.as_ref().unwrap()["text"]
            .as_str()
            .unwrap()
            .len(),
        70_000,
        "the controller and the result get the value itself"
    );

    let events = all_events(&engine, &run).await;
    let completed = events
        .iter()
        .find(|event| event["type"] == "model.completed")
        .unwrap();
    assert!(completed.get("value").is_none());
    let reference = completed["value_ref"].as_str().unwrap();
    assert!(reference.starts_with("json_"), "{reference}");
    let mut content = String::new();
    let mut offset = 0;
    loop {
        let chunk = engine
            .artifact(&run, &reference.parse().unwrap(), Some(offset), None)
            .await
            .unwrap();
        content.push_str(&chunk.content);
        offset += chunk.content.len() as u64;
        if chunk.eof {
            break;
        }
    }
    let value: Value = serde_json::from_str(&content).unwrap();
    assert_eq!(value["text"].as_str().unwrap().len(), 70_000);
    harness.check.assert_clean();
}
