//! Event streams (sections 8.4, 8.5, 10.7 and 10.8): a cursor carried across an engine restart,
//! a subscriber that falls behind, a subscription on an engine that does not execute the run,
//! and an elapsed-time budget that runs out while a model streams.

mod support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use reins_core::call::{CancelToken, DeltaSink};
use reins_core::controller::{DecideCall, Decision, FnController};
use reins_core::engine::{Engine, Notification, Subscription};
use reins_core::model::{ModelCall, ModelOutput, ModelProvider};
use reins_core::tool::{ScriptedTool, ToolOutput};
use reins_protocol::common::{EffectClass, RunStatus};
use reins_protocol::controller::{Action, ControllerEvent};
use reins_protocol::ErrorObject;
use serde_json::{json, Map, Value};
use support::*;
use tokio::sync::Notify;

fn action(value: Value) -> Action {
    serde_json::from_value(value).unwrap()
}

/// Ask the model, then deploy, then finish.
fn model_then_deploy(call: DecideCall) -> Result<Decision, ErrorObject> {
    let next = match &call.event {
        ControllerEvent::Start => json!({"type": "model", "name": "coder", "args": {}}),
        ControllerEvent::Model { result: Ok(_), .. } => {
            json!({"type": "tool", "name": "deploy", "args": {}})
        }
        ControllerEvent::Tool {
            result: Ok(output), ..
        } => json!({"type": "finish", "output": output.value}),
        ControllerEvent::Model {
            result: Err(error), ..
        }
        | ControllerEvent::Tool {
            result: Err(error), ..
        } => {
            json!({"type": "fail", "error": {"code": "blocked", "message": "failed", "data": {"cause": error.to_value()}}})
        }
        other => {
            json!({"type": "fail", "error": {"code": "internal", "message": format!("unexpected {}", other.event_type())}})
        }
    };
    Ok(Decision::new(Map::new(), action(next)))
}

/// A provider that waits for `open`, streams its deltas, then answers, or, with `hang`, never
/// answers. It keeps the sink and token of its last call.
#[derive(Default)]
struct Streaming {
    open: Notify,
    streamed: Notify,
    deltas: Vec<Value>,
    hang: bool,
    sink: Mutex<Option<DeltaSink>>,
    token: Mutex<Option<CancelToken>>,
}

#[async_trait::async_trait]
impl ModelProvider for Streaming {
    async fn call(
        &self,
        _call: ModelCall,
        deltas: DeltaSink,
        cancel: CancelToken,
    ) -> Result<ModelOutput, ErrorObject> {
        *self.sink.lock().unwrap() = Some(deltas.clone());
        *self.token.lock().unwrap() = Some(cancel);
        self.open.notified().await;
        for delta in &self.deltas {
            deltas.send(delta.clone());
        }
        self.streamed.notify_one();
        if self.hang {
            std::future::pending::<()>().await;
        }
        let text: String = self
            .deltas
            .iter()
            .filter_map(|delta| delta["text"].as_str())
            .collect();
        Ok(ModelOutput::new(json!({"text": text})))
    }
}

fn text_deltas(count: usize) -> Vec<Value> {
    (0..count)
        .map(|index| json!({"text": format!("{index},")}))
        .collect()
}

fn model_config(extra: Value) -> reins_protocol::config::RunConfig {
    let mut value = json!({
        "version": 1, "controller": {"kind": "builtin", "name": "c"}, "models": {"coder": {"provider": "streaming"}},
        "tools": ["deploy"], "policy": {"default": "allow"}, "grants": ["net"]
    });
    for (key, member) in extra.as_object().unwrap() {
        value[key] = member.clone();
    }
    config(value)
}

/// The next notification within a real-time limit; `None` at the end.
async fn next(subscription: &mut Subscription) -> Option<Value> {
    match tokio::time::timeout(Duration::from_secs(5), subscription.next())
        .await
        .expect("no notification arrived")
    {
        Some(Notification::Event(event)) => Some(serde_json::to_value(&*event).unwrap()),
        Some(Notification::End) | None => None,
    }
}

async fn drain(subscription: &mut Subscription) -> Vec<Value> {
    let mut events = Vec::new();
    while let Some(event) = next(subscription).await {
        events.push(event);
    }
    events
}

fn durable(events: &[Value]) -> Vec<Value> {
    events
        .iter()
        .filter(|event| event.get("ephemeral") != Some(&json!(true)))
        .cloned()
        .collect()
}

fn seqs(events: &[Value]) -> Vec<u64> {
    events
        .iter()
        .map(|event| event["seq"].as_u64().unwrap())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cursor_carries_across_an_engine_restart_without_gaps_or_duplicates() {
    let harness = Harness::new();
    let deploy = Arc::new(
        ScriptedTool::new("deploy", vec![EffectClass::Net], true)
            .then(ToolOutput::new(json!({"deployed": true})))
            .crash_after_effect(1),
    );
    let build = |provider: Arc<Streaming>| {
        harness
            .builder()
            .controller("c", controller(FnController::new(model_then_deploy)))
            .model_provider("streaming", provider)
            .tool(deploy.clone())
            .build()
            .unwrap()
    };
    let provider = Arc::new(Streaming {
        deltas: text_deltas(3),
        ..Streaming::default()
    });
    provider.open.notify_one();
    let first = build(provider);
    let run = first
        .start(start_params(
            "restart",
            json!({}),
            None,
            model_config(json!({})),
        ))
        .await
        .unwrap()
        .run;

    // A host follows the run on the first engine until the tool starts; the process then dies.
    let mut subscription = first.subscribe(&run, 0).await.unwrap();
    let mut before = Vec::new();
    while before
        .last()
        .is_none_or(|event: &Value| event["type"] != "tool.started")
    {
        before.push(next(&mut subscription).await.unwrap());
    }
    let cursor = subscription.cursor();
    tokio::time::timeout(Duration::from_secs(5), deploy.crashed().notified())
        .await
        .unwrap();
    drop(subscription);
    drop(first);
    harness.clock.advance(61_000);

    // The host reconnects to a new engine with the cursor it had.
    let provider = Arc::new(Streaming {
        deltas: text_deltas(3),
        ..Streaming::default()
    });
    provider.open.notify_one();
    let second = build(provider);
    second.resume(&run).await.unwrap();
    let mut subscription = second.subscribe(&run, cursor).await.unwrap();
    let after = drain(&mut subscription).await;

    let everything = all_events(&second, &run).await;
    let mut seen = durable(&before);
    seen.extend(durable(&after));
    assert_eq!(
        seqs(&seen),
        (1..=everything.len() as u64).collect::<Vec<_>>(),
        "no gap and no duplicate across the restart"
    );
    assert_eq!(seen, everything);
    assert_eq!(seqs(&durable(&after))[0], cursor + 1);
    assert_eq!(after.last().unwrap()["type"], "run.completed");
    assert!(after.iter().any(|event| event["type"] == "run.resumed"));

    // Pages read with `events` from the same cursor give the same events.
    let mut paged = Vec::new();
    let mut position = cursor;
    loop {
        let page = second.events(&run, position, Some(1), None).await.unwrap();
        if page.events.is_empty() {
            assert!(page.done);
            break;
        }
        position = page.next;
        paged.extend(
            page.events
                .iter()
                .map(|event| serde_json::to_value(event).unwrap()),
        );
    }
    assert_eq!(paged, durable(&after));
    // The deltas the first engine streamed carry the seq of their model.started.
    let started = before
        .iter()
        .find(|event| event["type"] == "model.started")
        .unwrap();
    for delta in before.iter().filter(|event| event["type"] == "model.delta") {
        assert_eq!(delta["seq"], started["seq"]);
    }
    harness.check.assert_clean();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_subscriber_gets_every_durable_event_and_the_deltas_merged() {
    let harness = Harness::new();
    let provider = Arc::new(Streaming {
        deltas: text_deltas(50),
        ..Streaming::default()
    });
    let deploy = ScriptedTool::new("deploy", vec![EffectClass::Net], true)
        .then(ToolOutput::new(json!({"deployed": true})));
    let engine = harness
        .builder()
        .controller("c", controller(FnController::new(model_then_deploy)))
        .model_provider("streaming", provider.clone())
        .tool(tool(deploy))
        .build()
        .unwrap();
    let run = engine
        .start(start_params(
            "slow-reader",
            json!({}),
            None,
            model_config(json!({})),
        ))
        .await
        .unwrap()
        .run;
    let mut slow = engine.subscribe(&run, 0).await.unwrap();
    provider.open.notify_one();
    // The subscriber reads nothing until the run has ended.
    let result = ended(&engine, &run).await;
    assert_eq!(result.status, RunStatus::Completed);

    let received = drain(&mut slow).await;
    assert_eq!(
        durable(&received),
        all_events(&engine, &run).await,
        "every durable event, in order"
    );
    let deltas: Vec<&Value> = received
        .iter()
        .filter(|event| event["type"] == "model.delta")
        .collect();
    assert!(
        !deltas.is_empty() && deltas.len() < 50,
        "{} delta events",
        deltas.len()
    );
    let represented: u64 = deltas
        .iter()
        .map(|delta| delta.get("coalesced").and_then(Value::as_u64).unwrap_or(1))
        .sum();
    assert_eq!(
        represented, 50,
        "the merged events stand for every adapter delta"
    );
    let text: String = deltas
        .iter()
        .map(|delta| delta["delta"]["text"].as_str().unwrap())
        .collect();
    let expected: String = (0..50).map(|index| format!("{index},")).collect();
    assert_eq!(
        text, expected,
        "text deltas are concatenated, never dropped"
    );
    let types = types(&received);
    let started = types
        .iter()
        .position(|kind| kind == "model.started")
        .unwrap();
    let completed = types
        .iter()
        .position(|kind| kind == "model.completed")
        .unwrap();
    let positions: Vec<usize> = types
        .iter()
        .enumerate()
        .filter(|(_, kind)| *kind == "model.delta")
        .map(|(index, _)| index)
        .collect();
    assert!(
        positions
            .iter()
            .all(|position| *position > started && *position < completed),
        "{types:?}"
    );
    harness.check.assert_clean();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_subscription_on_an_engine_that_does_not_execute_the_run_sees_the_durable_log() {
    let harness = Harness::new();
    let provider = Arc::new(Streaming {
        deltas: text_deltas(3),
        ..Streaming::default()
    });
    let deploy = ScriptedTool::new("deploy", vec![EffectClass::Net], true)
        .then(ToolOutput::new(json!({"deployed": true})));
    let owner = harness
        .builder()
        .controller("c", controller(FnController::new(model_then_deploy)))
        .model_provider("streaming", provider.clone())
        .tool(tool(deploy))
        .build()
        .unwrap();
    let observer: Engine = harness
        .builder()
        .controller("c", controller(FnController::new(model_then_deploy)))
        .build()
        .unwrap();
    let run = owner
        .start(start_params(
            "observed",
            json!({}),
            None,
            model_config(json!({})),
        ))
        .await
        .unwrap()
        .run;
    let mut watching = observer.subscribe(&run, 0).await.unwrap();
    provider.open.notify_one();
    let received = drain(&mut watching).await;
    let everything = all_events(&owner, &run).await;
    assert_eq!(
        received, everything,
        "the durable log, in order; ephemeral events exist only where the call runs"
    );
    assert_eq!(everything.last().unwrap()["type"], "run.completed");
    harness.check.assert_clean();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_elapsed_budget_that_runs_out_mid_stream_closes_the_call() {
    let harness = Harness::new();
    let provider = Arc::new(Streaming {
        deltas: text_deltas(3),
        hang: true,
        ..Streaming::default()
    });
    let deploy = Counting::new(ScriptedTool::new("deploy", vec![EffectClass::Net], true));
    let engine = harness
        .builder()
        .controller("c", controller(FnController::new(model_then_deploy)))
        .model_provider("streaming", provider.clone())
        .tool(tool(deploy.share()))
        .build()
        .unwrap();
    let run = engine
        .start(start_params(
            "mid-stream",
            json!({}),
            None,
            model_config(json!({"budget": {"max_elapsed_ms": 5000}})),
        ))
        .await
        .unwrap()
        .run;
    let mut subscription = engine.subscribe(&run, 0).await.unwrap();
    provider.open.notify_one();
    tokio::time::timeout(Duration::from_secs(5), provider.streamed.notified())
        .await
        .unwrap();
    harness.clock.advance(5000);
    let result = ended(&engine, &run).await;
    assert_eq!(result.status, RunStatus::Failed);
    let error = result.error.unwrap();
    assert_eq!(error.code.as_str(), "budget_exceeded");
    assert_eq!(error.data.unwrap()["limit"], "max_elapsed_ms");
    assert!(
        provider
            .token
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .is_cancelled(),
        "the call in flight was closed"
    );
    let late = provider.sink.lock().unwrap().clone().unwrap();
    assert!(
        !late.send(json!({"text": "late"})),
        "a delta after the close is discarded"
    );

    let received = drain(&mut subscription).await;
    let types = types(&received);
    assert_eq!(types[types.len() - 2..], ["budget.exceeded", "run.failed"]);
    assert!(!types.contains(&"model.completed".to_owned()));
    let text: String = received
        .iter()
        .filter(|event| event["type"] == "model.delta")
        .map(|delta| delta["delta"]["text"].as_str().unwrap())
        .collect();
    assert_eq!(
        text, "0,1,2,",
        "the deltas before the limit arrived, the late one did not"
    );
    assert_eq!(deploy.executions(), 0);
    harness.check.assert_clean();
}
