//! Benchmarks of the engine embedded in a Rust program (`reins-core`, memory store): decision
//! latency of a native controller, time to first model output, cancellation delay and usage
//! accounting.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use reins_core::call::{CancelToken, DeltaSink};
use reins_core::controller::{Controller, DecideCall, Decision, FnController};
use reins_core::engine::{Engine, Notification, Subscription};
use reins_core::model::{
    ModelCall, ModelOutput, ModelProvider, ScriptedProvider, ScriptedResponse,
};
use reins_core::tool::FnTool;
use reins_protocol::common::{ModelUsage, RunStatus, ToolSpec};
use reins_protocol::host::{StartParams, Task};
use reins_protocol::ident::RunId;
use reins_protocol::{Action, Capability, CapabilitySet, ControllerEvent, ErrorCode, ErrorObject};
use serde_json::{json, Map, Value};
use tokio::sync::{oneshot, Notify};

use crate::counts::{
    CANCEL_RUNS, CANCEL_WARMUP, DECIDE_RUNS, DECIDE_STEPS, TTFMO_RUNS, TTFMO_WARMUP,
};
use crate::{between, BenchResult, Series};

const WAIT: Duration = Duration::from_secs(60);

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn action(value: Value) -> Action {
    serde_json::from_value(value).expect("the bench writes valid actions")
}

fn state(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

fn run_id(text: &str) -> BenchResult<RunId> {
    Ok(RunId::new(text)?)
}

fn params(run: &str, input: Value, config: Value) -> BenchResult<StartParams> {
    Ok(StartParams {
        task: Task::new(input),
        config: serde_json::from_value(config)?,
        run: Some(run_id(run)?),
    })
}

/// Wait until the run is no longer `running`.
async fn settle(engine: &Engine, run: &RunId) -> BenchResult<reins_protocol::host::ResultResult> {
    let deadline = Instant::now() + WAIT;
    loop {
        let result = engine.result(run, Some(5_000)).await?;
        if result.status != RunStatus::Running {
            return Ok(result);
        }
        if Instant::now() > deadline {
            return Err(format!("the run {run} did not settle").into());
        }
    }
}

/// The next event of a subscription whose type is `kind`, with the instant it was delivered.
async fn next_of(subscription: &mut Subscription, kind: &str) -> BenchResult<Instant> {
    let deadline = Instant::now() + WAIT;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left, subscription.next()).await {
            Err(_) => return Err(format!("no {kind} event within {WAIT:?}").into()),
            Ok(Some(Notification::Event(event))) => {
                if event.event_type() == kind {
                    return Ok(Instant::now());
                }
            }
            Ok(_) => return Err(format!("the subscription ended before a {kind} event").into()),
        }
    }
}

/// The step function of the decision-latency runs: `checkpoint` until `steps` decisions were
/// taken, then `finish`. The count lives in the controller state, as it would in a worker.
fn checkpoint_step(call: &DecideCall) -> Decision {
    let taken = call.state.get("n").and_then(Value::as_u64).unwrap_or(0);
    let steps = call.input["steps"].as_u64().unwrap_or(0);
    if taken < steps {
        Decision::new(
            state(json!({"n": taken + 1})),
            action(json!({"type": "checkpoint"})),
        )
    } else {
        Decision::new(
            state(json!({"n": taken})),
            action(json!({"type": "finish", "output": {"steps": taken}})),
        )
    }
}

fn checkpoint_config() -> Value {
    json!({
        "version": 1,
        "controller": {"kind": "builtin", "name": "bench"},
        "budget": {"max_steps": DECIDE_STEPS + 10},
        "deadlines": {"decide_ms": 600_000}
    })
}

/// Intervals between consecutive stamps, in microseconds.
pub fn intervals(stamps: &[Instant]) -> Vec<f64> {
    stamps
        .windows(2)
        .map(|pair| between(pair[0], pair[1]))
        .collect()
}

/// Warm decision latency of a native controller: the interval between consecutive `decide`
/// calls of one run whose every decision is a `checkpoint` (one store commit per step).
pub async fn decide_latency() -> BenchResult<Series> {
    let stamps: Arc<Mutex<Vec<Instant>>> = Arc::default();
    let controller = {
        let stamps = stamps.clone();
        FnController::new(move |call: DecideCall| {
            lock(&stamps).push(Instant::now());
            Ok(checkpoint_step(&call))
        })
        .with_capabilities(CapabilitySet::base().with(Capability::Checkpoint))
    };
    let engine = Engine::builder()
        .controller("bench", Arc::new(controller))
        .build()?;
    let mut runs = Vec::new();
    for index in 0..=DECIDE_RUNS {
        lock(&stamps).clear();
        let run = format!("decide-{index}");
        engine
            .start(params(
                &run,
                json!({"steps": DECIDE_STEPS}),
                checkpoint_config(),
            )?)
            .await?;
        let result = settle(&engine, &run_id(&run)?).await?;
        if result.status != RunStatus::Completed || result.usage.steps != DECIDE_STEPS as u64 + 1 {
            return Err(format!("the decision run ended {result:?}").into());
        }
        let samples = intervals(&lock(&stamps));
        if index > 0 {
            runs.push(samples);
        }
    }
    engine.shutdown().await;
    Ok(Series {
        name: "decide_latency/rust/in-process".into(),
        metric: "decide_latency",
        transport: "in-process",
        store: "memory",
        span: "decide call to the next decide call of one run (checkpoint actions)".into(),
        warmup: 1,
        runs,
    })
}

/// A controller that asks the role `coder` for output once, after the bench has subscribed to
/// the run, and finishes when the output arrives.
struct GatedModel {
    gates: Mutex<HashMap<String, Arc<Notify>>>,
    decided: Mutex<HashMap<String, Instant>>,
}

#[async_trait]
impl Controller for GatedModel {
    async fn decide(&self, call: DecideCall) -> Result<Decision, ErrorObject> {
        match call.event {
            ControllerEvent::Start => {
                let gate = lock(&self.gates).get(call.run.as_str()).cloned();
                if let Some(gate) = gate {
                    gate.notified().await;
                }
                lock(&self.decided).insert(call.run.to_string(), Instant::now());
                Ok(Decision::new(
                    Map::new(),
                    action(json!({"type": "model", "name": "coder", "args": {"prompt": "bench"}})),
                ))
            }
            _ => Ok(Decision::new(
                Map::new(),
                action(json!({"type": "finish", "output": null})),
            )),
        }
    }
}

/// The scripted model output of the time-to-first-output runs (also used by the runtime bench).
pub fn ttfmo_deltas() -> Vec<Value> {
    vec![json!({"text": "Hel"}), json!({"text": "lo."})]
}

/// The complete output that follows the deltas.
pub fn ttfmo_output() -> Value {
    json!({
        "text": "Hello.",
        "tool_calls": [],
        "stop": "end",
        "usage": {"input_tokens": 12, "output_tokens": 2}
    })
}

/// Time to first model output: from the decision that asks for the model (taken in the controller
/// as it returns) and from `start`, to the first `model.delta` event a subscriber receives.
pub async fn ttfmo() -> BenchResult<Vec<Series>> {
    let controller = Arc::new(GatedModel {
        gates: Mutex::default(),
        decided: Mutex::default(),
    });
    let provider = ScriptedProvider::always(
        ScriptedResponse::with_usage(
            ttfmo_output(),
            ModelUsage {
                input_tokens: 12,
                output_tokens: 2,
                ..ModelUsage::default()
            },
        )
        .streaming(ttfmo_deltas()),
    );
    let engine = Engine::builder()
        .controller("bench", controller.clone())
        .model_provider("fixture", Arc::new(provider))
        .build()?;
    let config = json!({
        "version": 1,
        "controller": {"kind": "builtin", "name": "bench"},
        "models": {"coder": {"provider": "fixture"}},
        "budget": {"max_steps": 10}
    });
    let mut from_decision = Vec::new();
    let mut from_start = Vec::new();
    for index in 0..TTFMO_WARMUP + TTFMO_RUNS {
        let run = format!("ttfmo-{index}");
        let gate = Arc::new(Notify::new());
        lock(&controller.gates).insert(run.clone(), gate.clone());
        let started = Instant::now();
        engine
            .start(params(&run, json!({}), config.clone())?)
            .await?;
        let id = run_id(&run)?;
        let mut subscription = engine.subscribe(&id, 0).await?;
        gate.notify_one();
        let delta = next_of(&mut subscription, "model.delta").await?;
        let decided = lock(&controller.decided)
            .remove(&run)
            .ok_or("the controller did not record its decision")?;
        lock(&controller.gates).remove(&run);
        let result = settle(&engine, &id).await?;
        if result.status != RunStatus::Completed {
            return Err(format!("a time-to-first-output run ended {result:?}").into());
        }
        if index >= TTFMO_WARMUP {
            from_decision.push(between(decided, delta));
            from_start.push(between(started, delta));
        }
    }
    engine.shutdown().await;
    Ok(vec![
        Series {
            name: "ttfmo/rust/in-process/from-decision".into(),
            metric: "ttfmo",
            transport: "in-process",
            store: "memory",
            span: "controller returns the model action to the first model.delta at a subscriber"
                .into(),
            warmup: TTFMO_WARMUP,
            runs: vec![from_decision],
        },
        Series {
            name: "ttfmo/rust/in-process/from-start".into(),
            metric: "ttfmo",
            transport: "in-process",
            store: "memory",
            span: "start called to the first model.delta at a subscriber (subscribed right after start)"
                .into(),
            warmup: TTFMO_WARMUP,
            runs: vec![from_start],
        },
    ])
}

/// What a blocking tool or a hanging model stream reports to the bench.
#[derive(Default)]
struct Probe {
    started: Mutex<Option<oneshot::Sender<()>>>,
    stopped: Mutex<Option<oneshot::Sender<Instant>>>,
}

impl Probe {
    fn arm(&self) -> (oneshot::Receiver<()>, oneshot::Receiver<Instant>) {
        let (started, started_rx) = oneshot::channel();
        let (stopped, stopped_rx) = oneshot::channel();
        *lock(&self.started) = Some(started);
        *lock(&self.stopped) = Some(stopped);
        (started_rx, stopped_rx)
    }

    fn running(&self) {
        if let Some(started) = lock(&self.started).take() {
            let _ = started.send(());
        }
    }

    fn stopped(&self, at: Instant) {
        if let Some(stopped) = lock(&self.stopped).take() {
            let _ = stopped.send(at);
        }
    }
}

/// A model whose stream sends one delta and then waits until it is cancelled.
struct HangingStream {
    probe: Arc<Probe>,
}

#[async_trait]
impl ModelProvider for HangingStream {
    async fn call(
        &self,
        _call: ModelCall,
        deltas: DeltaSink,
        cancel: CancelToken,
    ) -> Result<ModelOutput, ErrorObject> {
        deltas.send(json!({"text": "partial"}));
        self.probe.running();
        cancel.cancelled().await;
        self.probe.stopped(Instant::now());
        Err(ErrorObject::new(
            ErrorCode::Cancelled,
            "the model call was cancelled",
        ))
    }
}

/// The specification of the tool that blocks until it is cancelled (also served by the runtime
/// bench's host).
pub fn block_spec() -> Value {
    json!({
        "name": "block",
        "description": "Waits until it is cancelled.",
        "input_schema": {"type": "object"},
        "effects": [],
        "idempotent": true
    })
}

fn kind_decide(kind: &'static str) -> impl Fn(DecideCall) -> Result<Decision, ErrorObject> {
    move |call: DecideCall| {
        let next = match (&call.event, kind) {
            (ControllerEvent::Start, "tool") => {
                json!({"type": "tool", "name": "block", "args": {}})
            }
            (ControllerEvent::Start, _) => {
                json!({"type": "model", "name": "coder", "args": {"prompt": "bench"}})
            }
            _ => json!({"type": "finish", "output": null}),
        };
        Ok(Decision::new(Map::new(), action(next)))
    }
}

/// Cancellation delay: from `cancel` called while a tool call or a model stream is in flight, to
/// the reply of `cancel` (the run is final), to the call's cancellation token firing (the work is
/// told to stop) and to the `run.cancelled` event at a subscriber.
pub async fn cancel_delay() -> BenchResult<Vec<Series>> {
    let probe = Arc::new(Probe::default());
    let block = {
        let probe = probe.clone();
        let spec: ToolSpec = serde_json::from_value(block_spec())?;
        FnTool::new(spec, move |_call, _progress, cancel| {
            let probe = probe.clone();
            async move {
                probe.running();
                cancel.cancelled().await;
                probe.stopped(Instant::now());
                Err(ErrorObject::new(
                    ErrorCode::Cancelled,
                    "the tool call was cancelled",
                ))
            }
        })
    };
    let engine = Engine::builder()
        .controller("tool", Arc::new(FnController::new(kind_decide("tool"))))
        .controller("model", Arc::new(FnController::new(kind_decide("model"))))
        .tool(Arc::new(block))
        .model_provider(
            "hang",
            Arc::new(HangingStream {
                probe: probe.clone(),
            }),
        )
        .build()?;
    let mut series = Vec::new();
    for kind in ["tool", "model"] {
        let config = json!({
            "version": 1,
            "controller": {"kind": "builtin", "name": kind},
            "tools": ["block"],
            "models": {"coder": {"provider": "hang"}},
            "policy": {"default": "allow"},
            "budget": {"max_steps": 10}
        });
        let (mut finals, mut stops, mut events) = (Vec::new(), Vec::new(), Vec::new());
        for index in 0..CANCEL_WARMUP + CANCEL_RUNS {
            let run = format!("cancel-{kind}-{index}");
            let id = run_id(&run)?;
            let (running, stopped) = probe.arm();
            engine
                .start(params(&run, json!({}), config.clone())?)
                .await?;
            let mut subscription = engine.subscribe(&id, 0).await?;
            tokio::time::timeout(WAIT, running)
                .await
                .map_err(|_| format!("the {kind} call did not start"))??;
            let issued = Instant::now();
            let snapshot = engine.cancel(&id, Some("bench".into())).await?;
            let replied = Instant::now();
            if snapshot.status != RunStatus::Cancelled {
                return Err(format!("cancel answered {snapshot:?}").into());
            }
            let stop = tokio::time::timeout(WAIT, stopped)
                .await
                .map_err(|_| format!("the {kind} call was not told to stop"))??;
            let event = next_of(&mut subscription, "run.cancelled").await?;
            if index >= CANCEL_WARMUP {
                finals.push(between(issued, replied));
                stops.push(between(issued, stop));
                events.push(between(issued, event));
            }
        }
        for (what, span, samples) in [
            (
                "final",
                "cancel called to its reply (the run is cancelled, durably)",
                finals,
            ),
            (
                "stop",
                "cancel called to the call's cancellation token firing",
                stops,
            ),
            (
                "event",
                "cancel called to the run.cancelled event at a subscriber",
                events,
            ),
        ] {
            series.push(Series {
                name: format!("cancel_delay/rust/in-process/{kind}/{what}"),
                metric: "cancel_delay",
                transport: "in-process",
                store: "memory",
                span: format!("{kind} in flight: {span}"),
                warmup: CANCEL_WARMUP,
                runs: vec![samples],
            });
        }
    }
    engine.shutdown().await;
    Ok(series)
}

/// One scripted model call of the usage-accounting fixture.
pub struct UsageCall {
    /// The answer of the primary provider: `Ok(usage)` or a failure, after which the engine
    /// falls back to the second provider, whose answer is `fallback`.
    pub primary: Option<ModelUsage>,
    /// The usage of the fallback provider's answer, when the primary fails.
    pub fallback: Option<ModelUsage>,
    /// Whether the usage travels inside the output (`value.usage`) instead of beside it.
    pub in_value: bool,
}

fn usage(input: u64, output: u64, cost: Option<f64>) -> ModelUsage {
    ModelUsage {
        input_tokens: input,
        output_tokens: output,
        cost_usd: cost,
        ..ModelUsage::default()
    }
}

/// The usage-accounting fixture: six model actions, one of them answered by the fallback after
/// the primary failed, one with cache and reasoning counts, one reporting its usage inside the
/// output, a minimal one and a large one.
pub fn usage_fixture() -> Vec<UsageCall> {
    vec![
        UsageCall {
            primary: Some(usage(1_200, 340, Some(0.00573))),
            fallback: None,
            in_value: false,
        },
        UsageCall {
            primary: Some(ModelUsage {
                cache_read_tokens: Some(4_000),
                cache_write_tokens: Some(512),
                reasoning_tokens: Some(64),
                ..usage(800, 95, Some(0.0021))
            }),
            fallback: None,
            in_value: false,
        },
        UsageCall {
            primary: None,
            fallback: Some(usage(640, 128, Some(0.0011))),
            in_value: false,
        },
        UsageCall {
            primary: Some(usage(1, 1, None)),
            fallback: None,
            in_value: false,
        },
        UsageCall {
            primary: Some(usage(2_000_000_000, 3_000_000, Some(12.5))),
            fallback: None,
            in_value: false,
        },
        UsageCall {
            primary: Some(usage(333, 77, Some(0.000999))),
            fallback: None,
            in_value: true,
        },
    ]
}

/// The usage a call of the fixture ends with.
pub fn effective(call: &UsageCall) -> ModelUsage {
    call.primary.or(call.fallback).unwrap_or_default()
}

/// What a run's usage must be: the sums of the calls' counts, in call order, and the number of
/// decisions (one per call and the `finish`).
pub fn expected_usage(fixture: &[UsageCall]) -> Value {
    let (mut input, mut output, mut cost) = (0u64, 0u64, 0f64);
    for call in fixture {
        let usage = effective(call);
        input += usage.input_tokens;
        output += usage.output_tokens;
        cost += usage.cost_usd.unwrap_or(0.0);
    }
    json!({
        "steps": fixture.len() + 1,
        "input_tokens": input,
        "output_tokens": output,
        "cost_usd": cost,
    })
}

/// The output of one call of the fixture.
pub fn usage_output(turn: usize, call: &UsageCall) -> Value {
    let mut value = json!({"text": format!("turn {turn}"), "tool_calls": [], "stop": "end"});
    if call.in_value {
        value["usage"] = serde_json::to_value(effective(call)).expect("usage serializes");
    }
    value
}

/// The controller of the usage runs: one model action per call of the fixture, then `finish`.
pub fn usage_step(turn: u64, calls: usize) -> (Value, Value) {
    if (turn as usize) < calls {
        (
            json!({"n": turn + 1}),
            json!({"type": "model", "name": "coder", "args": {"turn": turn}}),
        )
    } else {
        (
            json!({"n": turn}),
            json!({"type": "finish", "output": null}),
        )
    }
}

/// Compare a run's reported usage with the fixture: the run's totals and the usage of every
/// `model.completed` event, exactly (the cost as the same sum of the same numbers).
pub fn compare_usage(
    path: &str,
    fixture: &[UsageCall],
    reported: &Value,
    events: &[Value],
) -> Value {
    let expected = expected_usage(fixture);
    let mut checks = Vec::new();
    for member in ["steps", "input_tokens", "output_tokens", "cost_usd"] {
        let equal = expected[member] == reported[member]
            || (expected[member].as_f64().is_some()
                && expected[member].as_f64() == reported[member].as_f64());
        checks.push(json!({
            "what": format!("run usage {member}"),
            "expected": expected[member],
            "reported": reported[member],
            "equal": equal,
        }));
    }
    let completed: Vec<&Value> = events
        .iter()
        .filter(|event| event["type"] == "model.completed")
        .collect();
    checks.push(json!({
        "what": "model.completed events",
        "expected": fixture.len(),
        "reported": completed.len(),
        "equal": completed.len() == fixture.len(),
    }));
    for (turn, (call, event)) in fixture.iter().zip(&completed).enumerate() {
        let want = serde_json::to_value(effective(call)).expect("usage serializes");
        checks.push(json!({
            "what": format!("usage of model call {turn}"),
            "expected": want,
            "reported": event["usage"],
            "equal": event["usage"] == want,
        }));
    }
    let failed = events
        .iter()
        .filter(|event| event["type"] == "model.failed")
        .count();
    let fallbacks = fixture.iter().filter(|call| call.primary.is_none()).count();
    checks.push(json!({
        "what": "model.failed events (primaries that failed before a fallback)",
        "expected": fallbacks,
        "reported": failed,
        "equal": failed == fallbacks,
    }));
    let pass = checks.iter().all(|check| check["equal"] == true);
    json!({
        "path": path,
        "calls": fixture.len(),
        "pass": pass,
        "checks": checks,
        "elapsed_ms": reported["elapsed_ms"],
    })
}

/// Usage accounting through the engine: scripted providers with the fixture's usage.
pub async fn usage_accounting() -> BenchResult<Value> {
    let fixture = usage_fixture();
    let mut primary = ScriptedProvider::new();
    let mut fallback = ScriptedProvider::new();
    for (turn, call) in fixture.iter().enumerate() {
        let value = usage_output(turn, call);
        let response = |usage: ModelUsage| {
            if call.in_value {
                ScriptedResponse::value(value.clone())
            } else {
                ScriptedResponse::with_usage(value.clone(), usage)
            }
        };
        match (call.primary, call.fallback) {
            (Some(usage), _) => primary = primary.respond("coder", response(usage)),
            (None, Some(usage)) => {
                primary = primary.respond(
                    "coder",
                    ScriptedResponse::error(ErrorObject::new(
                        ErrorCode::ModelFailed,
                        "the primary provider is unavailable",
                    )),
                );
                fallback = fallback.respond("coder", response(usage));
            }
            (None, None) => return Err("a fixture call without an answer".into()),
        }
    }
    let calls = fixture.len();
    let controller = FnController::new(move |call: DecideCall| {
        let turn = call.state.get("n").and_then(Value::as_u64).unwrap_or(0);
        let (next, act) = usage_step(turn, calls);
        Ok(Decision::new(state(next), action(act)))
    });
    let engine = Engine::builder()
        .controller("bench", Arc::new(controller))
        .model_provider("fixture", Arc::new(primary))
        .model_provider("backup", Arc::new(fallback))
        .build()?;
    let config = json!({
        "version": 1,
        "controller": {"kind": "builtin", "name": "bench"},
        "models": {"coder": {"provider": "fixture", "fallback": [{"provider": "backup"}]}},
        "budget": {"max_steps": 20}
    });
    let id = run_id("usage")?;
    engine.start(params("usage", json!({}), config)?).await?;
    let result = settle(&engine, &id).await?;
    if result.status != RunStatus::Completed {
        return Err(format!("the usage run ended {result:?}").into());
    }
    let page = engine.events(&id, 0, Some(1000), None).await?;
    let events: Vec<Value> = page
        .events
        .iter()
        .map(serde_json::to_value)
        .collect::<Result<_, _>>()?;
    engine.shutdown().await;
    Ok(compare_usage(
        "in-process",
        &fixture,
        &serde_json::to_value(result.usage)?,
        &events,
    ))
}
