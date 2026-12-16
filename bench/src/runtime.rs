//! Benchmarks of `reins-runtime` driven by a Rust host over its standard input and output:
//! decision latency of a host-served controller, time to first model output from a replayed
//! provider, cancellation delay of host-served calls, usage accounting from replayed recordings
//! and memory per session.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use reins_core::model::ModelCall;
use reins_models::record::{call_key, Recording, FORMAT_VERSION};
use reins_protocol::common::ModelUsage;
use serde_json::{json, Map, Value};

use crate::counts::{
    CANCEL_RUNS, CANCEL_WARMUP, DECIDE_RUNS, DECIDE_STEPS, MEMORY_SESSIONS, MEMORY_WARMUP,
    TTFMO_RUNS, TTFMO_WARMUP,
};
use crate::host::{decide_reply, rss_kib, Handler, Host, Inbound};
use crate::inprocess::{
    block_spec, compare_usage, effective, intervals, ttfmo_deltas, ttfmo_output, usage_fixture,
    usage_output, usage_step,
};
use crate::{between, BenchResult, Series};

const WAIT: Duration = Duration::from_secs(60);
const GRACE: Duration = Duration::from_secs(15);

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn store_args(store: &str, dir: &Path) -> Vec<String> {
    match store {
        "sqlite" => vec![
            "--store".into(),
            format!("sqlite:{}", dir.join("runs.db").display()),
            "--state-dir".into(),
            dir.join("state").display().to_string(),
        ],
        _ => vec!["--store".into(), "memory".into()],
    }
}

/// Wait until the run is no longer `running`; its `result`.
async fn settle(host: &Host, run: &str) -> BenchResult<Value> {
    let deadline = Instant::now() + WAIT;
    loop {
        let result = host
            .request("result", json!({"run": run, "wait_ms": 5_000}))
            .await?;
        if result["status"] != "running" {
            return Ok(result);
        }
        if Instant::now() > deadline {
            return Err(format!("the run {run} did not settle").into());
        }
    }
}

fn is_op(message: &Value, op: &str) -> bool {
    message["op"] == op
}

fn event_of(message: &Value, run: &str, kind: &str) -> bool {
    message["op"] == "event" && message["event"]["run"] == run && message["event"]["type"] == kind
}

/// A handler that answers every `decide` with the checkpoint step function and stamps it.
fn checkpoint_handler(stamps: Arc<Mutex<Vec<Instant>>>) -> Handler {
    Arc::new(move |message: &Value, at: Instant| {
        if message["op"] != "decide" {
            return None;
        }
        lock(&stamps).push(at);
        let taken = message["state"]["n"].as_u64().unwrap_or(0);
        let steps = message["input"]["steps"].as_u64().unwrap_or(0);
        Some(if taken < steps {
            decide_reply(
                message,
                json!({"n": taken + 1}),
                json!({"type": "checkpoint"}),
            )
        } else {
            decide_reply(
                message,
                json!({"n": taken}),
                json!({"type": "finish", "output": {"steps": taken}}),
            )
        })
    })
}

/// Warm decision latency of a controller the host serves over standard input and output: the
/// interval between consecutive `decide` requests of one run, stamped when the host reads them.
pub async fn decide_latency(runtime: &Path, store: &'static str) -> BenchResult<Series> {
    let dir = tempfile::tempdir()?;
    let stamps: Arc<Mutex<Vec<Instant>>> = Arc::default();
    let host = Host::spawn(
        runtime,
        &store_args(store, dir.path()),
        Some(checkpoint_handler(stamps.clone())),
    )?;
    host.hello(json!({"controllers": [{"name": "bench"}]}))
        .await?;
    let mut runs = Vec::new();
    for index in 0..=DECIDE_RUNS {
        lock(&stamps).clear();
        let run = format!("decide-{index}");
        host.request(
            "start",
            json!({
                "run": run,
                "task": {"input": {"steps": DECIDE_STEPS}},
                "config": {
                    "version": 1,
                    "controller": {"kind": "host", "name": "bench"},
                    "budget": {"max_steps": DECIDE_STEPS + 10},
                    "deadlines": {"decide_ms": 600_000}
                }
            }),
        )
        .await?;
        let result = settle(&host, &run).await?;
        if result["status"] != "completed" || result["usage"]["steps"] != DECIDE_STEPS + 1 {
            return Err(format!("the decision run ended {result}").into());
        }
        let samples = intervals(&lock(&stamps));
        if index > 0 {
            runs.push(samples);
        }
    }
    host.close(GRACE).await?;
    Ok(Series {
        name: format!("decide_latency/rust/pipes/{store}"),
        metric: "decide_latency",
        transport: "pipes",
        store,
        span:
            "decide request read by the host to the next one of the same run (checkpoint actions)"
                .into(),
        warmup: 1,
        runs,
    })
}

fn key(provider: &str, args: &Value) -> BenchResult<String> {
    let Value::Object(args) = args.clone() else {
        return Err("model arguments must be an object".into());
    };
    let call = ModelCall {
        call: "call_1".parse()?,
        effect: "bench/0".parse()?,
        run: "bench".parse()?,
        role: "coder".parse()?,
        provider: provider.parse()?,
        model: None,
        args,
        options: None,
        deadline_ms: 300_000,
        attempt: 1,
    };
    Ok(call_key(&call))
}

fn recording(
    provider: &str,
    args: Value,
    deltas: Vec<Value>,
    outcome: Result<(Value, Option<ModelUsage>), Value>,
) -> BenchResult<String> {
    let key = key(provider, &args)?;
    let Value::Object(args) = args else {
        return Err("model arguments must be an object".into());
    };
    let (value, usage, error) = match outcome {
        Ok((value, usage)) => (Some(value), usage, None),
        Err(error) => (None, None, Some(serde_json::from_value(error)?)),
    };
    Ok(Recording {
        v: FORMAT_VERSION,
        key,
        role: "coder".into(),
        provider: provider.into(),
        model: None,
        args,
        options: None,
        deltas,
        value,
        usage,
        error,
    }
    .to_line()
        + "\n")
}

/// Settings with replay providers: each name with its recording file's lines.
fn replay_settings(dir: &Path, providers: &[(&str, String)]) -> BenchResult<String> {
    let mut replay = Map::new();
    for (name, lines) in providers {
        let file = dir.join(format!("{name}.jsonl"));
        std::fs::write(&file, lines)?;
        replay.insert(
            (*name).into(),
            json!({"file": file.display().to_string(), "sequential": false}),
        );
    }
    let settings = dir.join("settings.json");
    std::fs::write(
        &settings,
        serde_json::to_vec(&json!({"models": {"replay": replay}}))?,
    )?;
    Ok(settings.display().to_string())
}

/// Time to first model output through the runtime: a built-in replay provider streams two
/// deltas, which reach the host as `model.delta` events of its subscription.
pub async fn ttfmo(runtime: &Path) -> BenchResult<Vec<Series>> {
    let dir = tempfile::tempdir()?;
    let line = recording(
        "fixture",
        json!({"prompt": "bench"}),
        ttfmo_deltas(),
        Ok((
            ttfmo_output(),
            Some(ModelUsage {
                input_tokens: 12,
                output_tokens: 2,
                ..ModelUsage::default()
            }),
        )),
    )?;
    let settings = replay_settings(dir.path(), &[("fixture", line)])?;
    let mut host = Host::spawn(
        runtime,
        &[
            "--settings".into(),
            settings,
            "--store".into(),
            "memory".into(),
        ],
        None,
    )?;
    host.hello(json!({"controllers": [{"name": "bench"}]}))
        .await?;
    let mut from_decision = Vec::new();
    let mut from_start = Vec::new();
    for index in 0..TTFMO_WARMUP + TTFMO_RUNS {
        let run = format!("ttfmo-{index}");
        let started = Instant::now();
        host.request(
            "start",
            json!({
                "run": run,
                "task": {"input": {}},
                "config": {
                    "version": 1,
                    "controller": {"kind": "host", "name": "bench"},
                    "models": {"coder": {"provider": "fixture"}},
                    "budget": {"max_steps": 10}
                }
            }),
        )
        .await?;
        let sub = host
            .request("subscribe", json!({"run": run, "after": 0}))
            .await?["sub"]
            .clone();
        let (mut decided, mut delta, mut ended) = (None, None, false);
        while !ended {
            let Inbound { message, at } = host.next(WAIT).await?;
            if is_op(&message, "decide") && message["run"] == run {
                let action = if message["event"]["type"] == "start" {
                    json!({"type": "model", "name": "coder", "args": {"prompt": "bench"}})
                } else {
                    json!({"type": "finish", "output": null})
                };
                let reply = decide_reply(&message, json!({}), action);
                if decided.is_none() {
                    decided = Some(Instant::now());
                }
                host.send(&reply).await?;
            } else if event_of(&message, &run, "model.delta") && delta.is_none() {
                delta = Some(at);
            } else if is_op(&message, "end") && message["sub"] == sub {
                ended = true;
            }
        }
        let (Some(decided), Some(delta)) = (decided, delta) else {
            return Err(format!("the run {run} delivered no model.delta").into());
        };
        let result = settle(&host, &run).await?;
        if result["status"] != "completed" {
            return Err(format!("a time-to-first-output run ended {result}").into());
        }
        if index >= TTFMO_WARMUP {
            from_decision.push(between(decided, delta));
            from_start.push(between(started, delta));
        }
    }
    host.close(GRACE).await?;
    Ok(vec![
        Series {
            name: "ttfmo/rust/pipes/from-decision".into(),
            metric: "ttfmo",
            transport: "pipes",
            store: "memory",
            span: "host writes the decide reply with the model action to the first model.delta it reads"
                .into(),
            warmup: TTFMO_WARMUP,
            runs: vec![from_decision],
        },
        Series {
            name: "ttfmo/rust/pipes/from-start".into(),
            metric: "ttfmo",
            transport: "pipes",
            store: "memory",
            span: "host writes start to the first model.delta it reads (start, subscribe, first decide, model)"
                .into(),
            warmup: TTFMO_WARMUP,
            runs: vec![from_start],
        },
    ])
}

/// Cancellation delay through the runtime: a tool and a model the host serves never answer;
/// `cancel` is sent once the call is in flight (for the model, once its first delta came back
/// as an event).
pub async fn cancel_delay(runtime: &Path) -> BenchResult<Vec<Series>> {
    let mut host = Host::spawn(runtime, &["--store".into(), "memory".into()], None)?;
    host.hello(json!({
        "controllers": [{"name": "bench"}],
        "tools": [block_spec()],
        "models": [{"name": "stream"}]
    }))
    .await?;
    let mut series = Vec::new();
    for kind in ["tool", "model"] {
        let (mut finals, mut stops, mut events) = (Vec::new(), Vec::new(), Vec::new());
        for index in 0..CANCEL_WARMUP + CANCEL_RUNS {
            let run = format!("cancel-{kind}-{index}");
            host.request(
                "start",
                json!({
                    "run": run,
                    "task": {"input": {}},
                    "config": {
                        "version": 1,
                        "controller": {"kind": "host", "name": "bench"},
                        "tools": ["block"],
                        "models": {"coder": {"provider": "stream"}},
                        "policy": {"default": "allow"},
                        "budget": {"max_steps": 10}
                    }
                }),
            )
            .await?;
            let sub = host
                .request("subscribe", json!({"run": run, "after": 0}))
                .await?["sub"]
                .clone();
            // Drive the run until the call is in flight.
            let mut call = None;
            loop {
                let Inbound { message, .. } = host.next(WAIT).await?;
                if is_op(&message, "decide") && message["run"] == run {
                    let action = match (message["event"]["type"].as_str(), kind) {
                        (Some("start"), "tool") => {
                            json!({"type": "tool", "name": "block", "args": {}})
                        }
                        (Some("start"), _) => {
                            json!({"type": "model", "name": "coder", "args": {"prompt": "bench"}})
                        }
                        _ => json!({"type": "finish", "output": null}),
                    };
                    host.send(&decide_reply(&message, json!({}), action))
                        .await?;
                } else if is_op(&message, "invoke") && message["run"] == run {
                    let id = message["id"].clone();
                    call = Some(id.clone());
                    if kind == "tool" {
                        break;
                    }
                    host.send(&json!({"v": 1, "id": id, "delta": {"text": "partial"}}))
                        .await?;
                } else if kind == "model" && event_of(&message, &run, "model.delta") {
                    break;
                }
            }
            let call = call.ok_or("no call in flight")?;
            let answer = host
                .call("cancel", json!({"run": run, "reason": "bench"}))
                .await?;
            let snapshot = answer
                .outcome
                .map_err(|error| format!("cancel failed: {error}"))?;
            if snapshot["status"] != "cancelled" {
                return Err(format!("cancel answered {snapshot}").into());
            }
            let (mut stop, mut event, mut ended) = (None, None, false);
            while !(ended && stop.is_some()) {
                let Inbound { message, at } = host.next(WAIT).await?;
                if is_op(&message, "cancel") && message["id"] == call {
                    stop = Some(at);
                } else if event_of(&message, &run, "run.cancelled") {
                    event = Some(at);
                } else if is_op(&message, "end") && message["sub"] == sub {
                    ended = true;
                }
            }
            let (Some(stop), Some(event)) = (stop, event) else {
                return Err(format!("the cancellation of {run} was not observed").into());
            };
            if index >= CANCEL_WARMUP {
                finals.push(between(answer.sent, answer.received));
                stops.push(between(answer.sent, stop));
                events.push(between(answer.sent, event));
            }
        }
        for (what, span, samples) in [
            (
                "final",
                "host writes cancel to reading its reply (the run is cancelled, durably)",
                finals,
            ),
            (
                "stop",
                "host writes cancel to reading the runtime's cancel notification for the call",
                stops,
            ),
            (
                "event",
                "host writes cancel to reading the run.cancelled event",
                events,
            ),
        ] {
            series.push(Series {
                name: format!("cancel_delay/rust/pipes/{kind}/{what}"),
                metric: "cancel_delay",
                transport: "pipes",
                store: "memory",
                span: format!("host-served {kind} in flight: {span}"),
                warmup: CANCEL_WARMUP,
                runs: vec![samples],
            });
        }
    }
    host.close(GRACE).await?;
    Ok(series)
}

/// Usage accounting through the runtime: built-in replay providers answer from recordings with
/// the fixture's usage (the primary's recording of one call is a failure, so the fallback
/// answers it), and the run's usage and its `model.completed` events are compared with them.
pub async fn usage_accounting(runtime: &Path) -> BenchResult<Value> {
    let dir = tempfile::tempdir()?;
    let fixture = usage_fixture();
    let (mut primary, mut fallback) = (String::new(), String::new());
    for (turn, call) in fixture.iter().enumerate() {
        let args = json!({"turn": turn});
        let value = usage_output(turn, call);
        let usage = if call.in_value {
            None
        } else {
            Some(effective(call))
        };
        if call.primary.is_some() {
            primary += &recording("fixture", args, Vec::new(), Ok((value, usage)))?;
        } else {
            primary += &recording(
                "fixture",
                args.clone(),
                Vec::new(),
                Err(
                    json!({"code": "model_failed", "message": "the primary provider is unavailable"}),
                ),
            )?;
            fallback += &recording("backup", args, Vec::new(), Ok((value, usage)))?;
        }
    }
    let settings = replay_settings(dir.path(), &[("fixture", primary), ("backup", fallback)])?;
    let calls = fixture.len();
    let handler: Handler = Arc::new(move |message: &Value, _at: Instant| {
        if message["op"] != "decide" {
            return None;
        }
        let turn = message["state"]["n"].as_u64().unwrap_or(0);
        let (state, action) = usage_step(turn, calls);
        Some(decide_reply(message, state, action))
    });
    let host = Host::spawn(
        runtime,
        &[
            "--settings".into(),
            settings,
            "--store".into(),
            "memory".into(),
        ],
        Some(handler),
    )?;
    host.hello(json!({"controllers": [{"name": "bench"}]}))
        .await?;
    host.request(
        "start",
        json!({
            "run": "usage",
            "task": {"input": {}},
            "config": {
                "version": 1,
                "controller": {"kind": "host", "name": "bench"},
                "models": {"coder": {"provider": "fixture", "fallback": [{"provider": "backup"}]}},
                "budget": {"max_steps": 20}
            }
        }),
    )
    .await?;
    let result = settle(&host, "usage").await?;
    if result["status"] != "completed" {
        return Err(format!("the usage run ended {result}").into());
    }
    let page = host
        .request("events", json!({"run": "usage", "after": 0, "limit": 1000}))
        .await?;
    let events = page["events"].as_array().cloned().unwrap_or_default();
    host.close(GRACE).await?;
    Ok(compare_usage("pipes", &fixture, &result["usage"], &events))
}

/// Memory per session: the runtime's resident set size after a warm-up, then with 100 and 500
/// sessions open, for two kinds of session: `active` (the run's first `decide` is in flight to the
/// host, which holds it) and `suspended` (the run waits for an approval; it holds no lease).
pub async fn memory_per_session(runtime: &Path, store: &'static str) -> BenchResult<Vec<Value>> {
    let mut measurements = Vec::new();
    for state in ["active", "suspended"] {
        let dir = tempfile::tempdir()?;
        let held: Arc<Mutex<usize>> = Arc::default();
        let handler: Handler = {
            let held = held.clone();
            Arc::new(move |message: &Value, _at: Instant| {
                if message["op"] != "decide" {
                    return None;
                }
                let run = message["run"].as_str().unwrap_or("");
                let start = message["event"]["type"] == "start";
                if run.starts_with("warm-") || !start {
                    return Some(decide_reply(
                        message,
                        json!({}),
                        json!({"type": "finish", "output": null}),
                    ));
                }
                if state == "active" {
                    *lock(&held) += 1;
                    return None;
                }
                Some(decide_reply(
                    message,
                    json!({}),
                    json!({"type": "tool", "name": "gate", "args": {}}),
                ))
            })
        };
        let mut host = Host::spawn(runtime, &store_args(store, dir.path()), Some(handler))?;
        host.hello(json!({
            "controllers": [{"name": "bench"}],
            "tools": [{
                "name": "gate",
                "description": "Needs an approval; never runs in this benchmark.",
                "input_schema": {"type": "object"},
                "effects": ["net"],
                "idempotent": true
            }]
        }))
        .await?;
        let config = json!({
            "version": 1,
            "controller": {"kind": "host", "name": "bench"},
            "tools": ["gate"],
            "policy": {"default": "defer"},
            "grants": ["net"],
            "budget": {"max_steps": 10},
            "deadlines": {"decide_ms": 600_000}
        });
        for index in 0..MEMORY_WARMUP {
            let run = format!("warm-{index}");
            host.request(
                "start",
                json!({"run": run, "task": {"input": {}}, "config": config}),
            )
            .await?;
            let result = settle(&host, &run).await?;
            if result["status"] != "completed" {
                return Err(format!("a warm-up run ended {result}").into());
            }
        }
        let baseline = rss_kib(host.pid())?;
        let mut points = Vec::new();
        let mut started = 0;
        let begin = Instant::now();
        for target in MEMORY_SESSIONS {
            while started < target {
                host.request(
                    "start",
                    json!({"run": format!("session-{started}"), "task": {"input": {}}, "config": config}),
                )
                .await?;
                started += 1;
            }
            // Every session must have reached its state before the size is read.
            if state == "active" {
                let deadline = Instant::now() + WAIT;
                while *lock(&held) < target {
                    if Instant::now() > deadline {
                        return Err("the held decide requests did not all arrive".into());
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            } else {
                for index in 0..target {
                    let run = format!("session-{index}");
                    let result = settle(&host, &run).await?;
                    if result["status"] != "awaiting_approval" {
                        return Err(format!("the session {run} is {}", result["status"]).into());
                    }
                }
            }
            points.push(json!({
                "sessions": target,
                "rss_kib": rss_kib(host.pid())?,
                "elapsed_ms": begin.elapsed().as_millis() as u64,
            }));
        }
        // Nothing else may be left unread: drain what was forwarded (held decides).
        while let Ok(inbound) = host.next(Duration::from_millis(1)).await {
            drop(inbound);
        }
        let first = &points[0];
        let last = &points[points.len() - 1];
        let sessions =
            last["sessions"].as_u64().unwrap_or(0) - first["sessions"].as_u64().unwrap_or(0);
        let grown = last["rss_kib"].as_i64().unwrap_or(0) - first["rss_kib"].as_i64().unwrap_or(0);
        let total = last["rss_kib"].as_i64().unwrap_or(0) - baseline as i64;
        measurements.push(json!({
            "store": store,
            "state": state,
            "baseline_rss_kib": baseline,
            "points": points,
            "per_session_kib": grown as f64 / sessions.max(1) as f64,
            "per_session_kib_from_baseline": total as f64 / last["sessions"].as_f64().unwrap_or(1.0),
        }));
        host.close(GRACE).await?;
    }
    Ok(measurements)
}
