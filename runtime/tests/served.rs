//! Context builders and observers a host serves on its own connection (protocol section 7.9,
//! revision 1.4): the `invoke` the runtime sends to a builder and what it does with the value,
//! the refusal of a builder name provided twice, and observers that receive batches of events
//! and cannot change a run.

mod support;

use std::time::Duration;

use reins_runtime::{ObserverSettings, RuntimeOptions, Settings};
use serde_json::{json, Value};
use support::*;

/// Every capability a host may offer, with `provide` (revision 1.4).
fn capabilities() -> Value {
    json!([
        "model",
        "tool",
        "finish",
        "fail",
        "input",
        "checkpoint",
        "signal",
        "emit",
        "verify",
        "workspaces",
        "budget",
        "provide"
    ])
}

/// A run driven by the host's controller `ctl` with these members of the configuration added.
fn driven(run: &str, extra: Value, workspace: Option<Value>) -> Value {
    let mut config = json!({"version": 1, "controller": {"kind": "host", "name": "ctl"}});
    for (key, value) in extra.as_object().unwrap() {
        config[key] = value.clone();
    }
    start_params(run, json!({"goal": "test"}), config, workspace)
}

/// The model action of the tests: one user message.
fn model_action() -> Value {
    json!({
        "type": "model",
        "name": "coder",
        "args": {"messages": [{"role": "user", "content": "Summarize."}], "max_tokens": 64}
    })
}

/// A chat reply with this text.
fn chat_reply(text: &str) -> Value {
    json!({
        "text": text,
        "tool_calls": [],
        "stop": "end",
        "usage": {"input_tokens": 8, "output_tokens": 4}
    })
}

/// The value of the builder `notes`: a message before the action's, and one item.
fn notes_value(request: &Value) -> Value {
    json!({
        "args": {
            "messages": [
                {"role": "user", "content": "Notes: keep it short."},
                request["args"]["args"]["messages"][0],
            ],
            "max_tokens": request["args"]["args"]["max_tokens"],
        },
        "items": [{"source": "rule", "ref": "notes", "bytes": 21, "tokens": 5, "selected": true}],
        "tokens": 5,
    })
}

/// A host with the controller `ctl` and the model provider `coder`, which then provides these
/// context builders and observers.
async fn serving(host: &Host, builders: &[&str], observers: &[&str]) {
    host.hello_with(
        capabilities(),
        json!({"controllers": [{"name": "ctl"}], "models": [{"name": "coder"}]}),
    )
    .await;
    let named =
        |names: &[&str]| -> Vec<Value> { names.iter().map(|name| json!({"name": name})).collect() };
    let mut provides = json!({});
    if builders.is_empty() && observers.is_empty() {
        return;
    }
    if !builders.is_empty() {
        provides["context_builders"] = json!(named(builders));
    }
    if !observers.is_empty() {
        provides["observers"] = json!(named(observers));
    }
    host.ok("provide", json!({"provides": provides})).await;
}

// --- context builders ----------------------------------------------------------------------

/// The runtime invokes the host's builder before the model call with the role, the action's
/// args, `config.context.max_tokens`, `config.context.options`, the model effect, a deadline and
/// the run's default workspace limited to `fs.read`; the model receives the assembled args, and
/// `context.assembled` names the builder and records its items.
#[tokio::test]
async fn a_host_context_builder_assembles_the_model_input() {
    let host = Host::start();
    serving(&host, &["notes"], &[]).await;
    host.ok(
        "start",
        driven(
            "r1",
            json!({
                "models": {"coder": {"provider": "coder"}},
                "grants": ["fs.read", "fs.write"],
                "context": {"builder": "notes", "max_tokens": 1000, "options": {"style": "short"}},
            }),
            Some(shout_workspace(&["fs.read", "fs.write"])),
        ),
    )
    .await;
    let decide = host.next_request().await;
    host.decide(&decide, json!({}), model_action()).await;

    let invoke = host.next_request().await;
    assert_eq!(invoke["op"], "invoke", "{invoke}");
    assert_eq!(invoke["capability"], "context:notes", "{invoke}");
    assert_eq!(invoke["run"], "r1");
    assert_eq!(
        invoke["args"],
        json!({
            "role": "coder",
            "args": {"messages": [{"role": "user", "content": "Summarize."}], "max_tokens": 64},
            "max_tokens": 1000,
        })
    );
    assert_eq!(invoke["options"], json!({"style": "short"}));
    assert!(invoke["effect"]
        .as_str()
        .is_some_and(|effect| effect.starts_with("r1/")));
    let deadline = invoke["deadline_ms"].as_u64().expect("a deadline");
    assert!(deadline > 0 && deadline <= 300_000, "{invoke}");
    let workspace = &invoke["handles"]["workspace"];
    assert_eq!(workspace["grants"], json!(["fs.read"]), "{invoke}");
    assert_eq!(workspace["kind"], "x_memory", "{invoke}");
    host.reply_value(&invoke, notes_value(&invoke)).await;

    let model = host.next_request().await;
    assert_eq!(model["capability"], "model:coder", "{model}");
    assert_eq!(
        model["args"]["messages"],
        json!([
            {"role": "user", "content": "Notes: keep it short."},
            {"role": "user", "content": "Summarize."},
        ]),
        "{model}"
    );
    host.reply_value(&model, chat_reply("short")).await;
    let decide = host.next_request().await;
    host.decide(
        &decide,
        json!({}),
        json!({"type": "finish", "output": "done"}),
    )
    .await;
    assert_eq!(host.settle("r1").await["status"], "completed");
    let events = host.events("r1").await;
    let assembled = events
        .iter()
        .find(|event| event["type"] == "context.assembled")
        .expect("context.assembled");
    assert_eq!(assembled["builder"], "notes", "{assembled}");
    assert_eq!(assembled["items"][0]["ref"], "notes", "{assembled}");
    host.close().await;
    host.assert_clean();
}

/// The `deadline_ms` of the builder's `invoke` is what remains of the model call's deadline
/// (section 7.9): when the run's elapsed budget leaves less than the role's `model_ms`, the
/// builder is not given more than the budget leaves, since the runtime stops waiting then.
#[tokio::test]
async fn a_host_context_builder_is_given_no_more_than_the_run_has_left() {
    let host = Host::start();
    serving(&host, &["notes"], &[]).await;
    host.ok(
        "start",
        driven(
            "r1",
            json!({
                "models": {"coder": {"provider": "coder"}},
                "deadlines": {"model_ms": 300_000},
                "budget": {"max_elapsed_ms": 60_000},
                "context": {"builder": "notes"},
            }),
            None,
        ),
    )
    .await;
    let decide = host.next_request().await;
    host.decide(&decide, json!({}), model_action()).await;

    let invoke = host.next_request().await;
    assert_eq!(invoke["capability"], "context:notes", "{invoke}");
    let deadline = invoke["deadline_ms"].as_u64().expect("a deadline");
    assert!(deadline > 0 && deadline <= 60_000, "{invoke}");
    host.reply_value(&invoke, notes_value(&invoke)).await;

    let model = host.next_request().await;
    assert_eq!(model["capability"], "model:coder", "{model}");
    host.reply_value(&model, chat_reply("short")).await;
    let decide = host.next_request().await;
    host.decide(
        &decide,
        json!({}),
        json!({"type": "finish", "output": "done"}),
    )
    .await;
    assert_eq!(host.settle("r1").await["status"], "completed");
    host.close().await;
    host.assert_clean();
}

/// A run without `fs.read` sends the builder no handle.
#[tokio::test]
async fn a_run_without_fs_read_sends_the_builder_no_handle() {
    let host = Host::start();
    serving(&host, &["notes"], &[]).await;
    host.ok(
        "start",
        driven(
            "r1",
            json!({
                "models": {"coder": {"provider": "coder"}},
                "grants": ["fs.write"],
                "context": {"builder": "notes"},
            }),
            Some(shout_workspace(&["fs.read", "fs.write"])),
        ),
    )
    .await;
    let decide = host.next_request().await;
    host.decide(&decide, json!({}), model_action()).await;
    let invoke = host.next_request().await;
    assert_eq!(invoke["capability"], "context:notes", "{invoke}");
    assert!(invoke.get("handles").is_none(), "{invoke}");
    assert!(invoke.get("options").is_none(), "{invoke}");
    host.reply_error(&invoke, "internal", "the builder failed")
        .await;
    // The attempt fails as with a built-in builder: the controller sees the model call fail.
    let decide = host.next_request().await;
    assert_eq!(decide["op"], "decide", "{decide}");
    let line = decide.to_string();
    assert!(
        line.contains("model_failed") || line.contains("internal"),
        "{line}"
    );
    host.decide(
        &decide,
        json!({}),
        json!({"type": "fail", "error": {"code": "blocked", "message": "no context"}}),
    )
    .await;
    assert_eq!(host.settle("r1").await["status"], "failed");
    host.close().await;
    host.assert_clean();
}

/// A builder name the host provides and the runtime also has refuses the run with
/// `validation_failed` at `/config/context/builder`; no run is created.
#[tokio::test]
async fn a_builder_provided_twice_refuses_start() {
    let host = Host::start();
    serving(&host, &["default"], &[]).await;
    let error = host
        .err(
            "start",
            driven(
                "r1",
                json!({"models": {"coder": {"provider": "coder"}}, "context": {"builder": "default"}}),
                None,
            ),
        )
        .await;
    assert_eq!(error["code"], "validation_failed", "{error}");
    assert_eq!(error["data"]["path"], "/config/context/builder", "{error}");
    assert_eq!(error["data"]["stage"], "config", "{error}");
    let result = host.request("result", json!({"run": "r1"})).await;
    assert_eq!(result["error"]["code"], "not_found", "{result}");
    // A run that names no builder uses `default` too.
    let error = host
        .err(
            "start",
            driven(
                "r2",
                json!({"models": {"coder": {"provider": "coder"}}, "context": {"max_tokens": 10}}),
                None,
            ),
        )
        .await;
    assert_eq!(error["data"]["path"], "/config/context/builder", "{error}");
    // After withdrawing it the run starts.
    host.ok(
        "provide",
        json!({"withdraw": {"context_builders": ["default"]}}),
    )
    .await;
    host.ok(
        "start",
        driven(
            "r3",
            json!({"models": {"coder": {"provider": "coder"}}, "context": {"builder": "default"}}),
            None,
        ),
    )
    .await;
    let decide = host.next_request().await;
    host.decide(
        &decide,
        json!({}),
        json!({"type": "finish", "output": "done"}),
    )
    .await;
    assert_eq!(host.settle("r3").await["status"], "completed");
    host.close().await;
    host.assert_clean();
}

// --- observers -------------------------------------------------------------------------------

/// What an observer received: the events of every batch, in order, and the `dropped` counts.
#[derive(Default)]
struct Received {
    events: Vec<Value>,
    dropped: u64,
    invokes: Vec<Value>,
}

impl Received {
    fn take(&mut self, invoke: &Value) {
        assert_eq!(invoke["op"], "invoke", "{invoke}");
        assert_eq!(invoke["capability"], "observer:audit", "{invoke}");
        self.invokes.push(invoke.clone());
        self.events
            .extend(invoke["args"]["events"].as_array().unwrap().iter().cloned());
        self.dropped += invoke["args"]["dropped"].as_u64().unwrap_or(0);
    }

    fn ended(&self, run: &str) -> bool {
        self.events
            .iter()
            .any(|event| event["type"] == "run.completed" && event["run"] == run)
    }
}

/// The `seq` of each event.
fn seqs(events: &[Value]) -> Vec<u64> {
    events
        .iter()
        .map(|event| event["seq"].as_u64().unwrap())
        .collect()
}

/// Drive the run `run` of the controller `ctl`: `checkpoints` checkpoints, then `finish`.
/// Observer invokes are answered as `answer` says (an error code, or a value when `None`) until
/// the observer has seen the run end.
async fn observe_run(
    host: &Host,
    run: &str,
    checkpoints: usize,
    answer: impl Fn(&Value) -> Option<&'static str>,
) -> Received {
    let mut received = Received::default();
    let mut decided = 0;
    while !received.ended(run) {
        let request = host.next_request().await;
        if request["op"] == "decide" {
            let action = if decided < checkpoints {
                json!({"type": "checkpoint", "label": format!("c{decided}")})
            } else {
                json!({"type": "finish", "output": "done"})
            };
            decided += 1;
            host.decide(&request, json!({"n": decided}), action).await;
            continue;
        }
        received.take(&request);
        match answer(&request) {
            Some(code) => {
                host.reply_error(&request, code, "the observer failed")
                    .await
            }
            None => host.reply_value(&request, json!({})).await,
        }
    }
    received
}

/// The host's observer receives the run's durable events in order, in `invoke`s with the
/// capability `observer:audit`, the run, `deadline_ms` `observers.deadline_ms` and no effect,
/// handles or options; error replies do not change the run.
#[tokio::test]
async fn host_observers_receive_events_and_cannot_change_the_run() {
    let settings = Settings {
        observers: ObserverSettings {
            deadline_ms: 2_500,
            ..ObserverSettings::default()
        },
        ..Settings::default()
    };
    let host = Host::with(RuntimeOptions::new(settings));
    serving(&host, &[], &["audit"]).await;
    host.ok("start", driven("r1", json!({}), None)).await;
    // Every batch fails: the run goes on all the same.
    let received = observe_run(&host, "r1", 3, |_| Some("internal")).await;
    assert_eq!(host.settle("r1").await["status"], "completed");
    for invoke in &received.invokes {
        assert_eq!(invoke["run"], "r1", "{invoke}");
        assert_eq!(invoke["deadline_ms"], 2_500, "{invoke}");
        for member in ["effect", "handles", "options"] {
            assert!(invoke.get(member).is_none(), "{member}: {invoke}");
        }
    }
    assert_eq!(received.dropped, 0);
    let durable = host.events("r1").await;
    assert_eq!(
        seqs(&received.events),
        seqs(&durable),
        "the observer saw every durable event in order"
    );
    // Redacted as the runtime's own observers see them: the output payload is removed.
    let completed = received.events.last().unwrap();
    assert_eq!(completed["type"], "run.completed", "{completed}");
    assert!(completed.get("output").is_none(), "{completed}");
    assert_eq!(durable.last().unwrap()["output"], "done");
    host.close().await;
    host.assert_clean();
}

/// A slow observer never holds up the run: a batch waits for the one in flight, the queue is
/// bounded by `observers.queue_events`, the oldest events go, and a later batch counts them in
/// `dropped`; batches hold at most `observers.batch_events` events.
#[tokio::test]
async fn a_slow_observer_loses_the_oldest_events_and_counts_them() {
    let settings = Settings {
        observers: ObserverSettings {
            queue_events: 16,
            batch_events: 4,
            ..ObserverSettings::default()
        },
        ..Settings::default()
    };
    let host = Host::with(RuntimeOptions::new(settings));
    serving(&host, &[], &["audit"]).await;
    host.ok("start", driven("r1", json!({}), None)).await;
    // The first batch is held while the controller checkpoints 40 times and finishes.
    let mut held = None;
    let mut decided = 0;
    while decided <= 40 {
        let request = host.next_request().await;
        if request["op"] == "invoke" {
            assert!(held.is_none(), "one batch in flight: {request}");
            held = Some(request);
            continue;
        }
        let action = if decided < 40 {
            json!({"type": "checkpoint"})
        } else {
            json!({"type": "finish", "output": "done"})
        };
        decided += 1;
        host.decide(&request, json!({"n": decided}), action).await;
    }
    assert_eq!(host.settle("r1").await["status"], "completed");
    let durable = host.events("r1").await;
    let first = match held {
        Some(first) => first,
        None => host.next_request().await,
    };
    // Nothing else is sent while the first batch is in flight.
    assert!(host
        .try_next_request(Duration::from_millis(200))
        .await
        .is_none());
    let mut received = Received::default();
    received.take(&first);
    host.reply_value(&first, json!({})).await;
    while !received.ended("r1") {
        let next = host.next_request().await;
        received.take(&next);
        let size = next["args"]["events"].as_array().unwrap().len();
        assert!((1..=4).contains(&size), "{next}");
        host.reply_value(&next, json!({})).await;
    }
    assert!(received.dropped > 0, "events were dropped");
    assert_eq!(
        received.events.len() as u64 + received.dropped,
        durable.len() as u64,
        "every event was delivered or counted"
    );
    let got = seqs(&received.events);
    assert!(got.windows(2).all(|pair| pair[0] < pair[1]), "{got:?}");
    assert_eq!(got.last(), seqs(&durable).last(), "the newest are kept");
    host.close().await;
    host.assert_clean();
}

/// An observer provided after a run started receives nothing of that run, and the next run's
/// events only.
#[tokio::test]
async fn an_observer_provided_after_start_sees_later_runs_only() {
    let host = Host::start();
    serving(&host, &[], &[]).await;
    host.ok("start", driven("r1", json!({}), None)).await;
    host.ok(
        "provide",
        json!({"provides": {"observers": [{"name": "audit"}]}}),
    )
    .await;
    let decide = host.next_request().await;
    assert_eq!(decide["op"], "decide", "{decide}");
    host.decide(
        &decide,
        json!({}),
        json!({"type": "finish", "output": "done"}),
    )
    .await;
    assert_eq!(host.settle("r1").await["status"], "completed");
    assert!(host
        .try_next_request(Duration::from_millis(300))
        .await
        .is_none());

    host.ok("start", driven("r2", json!({}), None)).await;
    let received = observe_run(&host, "r2", 1, |_| None).await;
    assert!(received.events.iter().all(|event| event["run"] == "r2"));
    assert_eq!(host.settle("r2").await["status"], "completed");
    host.close().await;
    host.assert_clean();
}

// --- artifacts of a host-served tool call (section 8.16) -------------------------------------

/// A host with the controller `ctl` and the tool `pytest`, with these capabilities.
async fn tool_host(host: &Host, artifacts: bool) {
    let mut capabilities = capabilities();
    if artifacts {
        capabilities
            .as_array_mut()
            .unwrap()
            .push(json!("artifacts"));
    }
    let result = host
        .hello_with(
            capabilities,
            json!({"controllers": [{"name": "ctl"}], "tools": [plain_tool("pytest", true)]}),
        )
        .await;
    // The runtime lists what it offers; the capability is negotiated when both list it.
    assert!(
        result["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("artifacts")),
        "{result}"
    );
}

fn log_put(invoke: &Value) -> Value {
    json!({
        "invoke": invoke["id"],
        "kind": "log",
        "content": "collected 2 items\n2 passed\n",
        "media_type": "text/plain",
    })
}

/// During its call a host-served tool puts an artifact naming the invoke in flight; the reply
/// comes once the store holds it, so the host reads it with `artifact` before it answers the
/// call. Once the call is answered the invoke id no longer allows puts, and the id of a
/// `decide` never did.
#[tokio::test]
async fn a_host_tool_puts_an_artifact_during_its_call() {
    let host = Host::start();
    tool_host(&host, true).await;
    host.ok(
        "start",
        driven(
            "r1",
            json!({"tools": ["pytest"], "policy": {"default": "allow"}}),
            None,
        ),
    )
    .await;
    let decide = host.next_request().await;
    // A decide request allows no puts.
    let error = host.err("put_artifact", log_put(&decide)).await;
    assert_eq!(error["code"], "conflict", "{error}");
    assert_eq!(error["data"]["reason"], "not_in_flight", "{error}");
    assert_eq!(
        error["data"]["invoke"], decide["id"],
        "the id it named: {error}"
    );
    host.decide(
        &decide,
        json!({}),
        json!({"type": "tool", "name": "pytest", "args": {}}),
    )
    .await;
    let invoke = host.next_request().await;
    assert_eq!(invoke["capability"], "tool:pytest", "{invoke}");
    let reference = host.ok("put_artifact", log_put(&invoke)).await;
    assert_eq!(reference["kind"], "log", "{reference}");
    assert_eq!(reference["bytes"], 27, "{reference}");
    assert_eq!(reference["media_type"], "text/plain", "{reference}");
    assert_eq!(
        reference["digest"],
        "sha256:dcb30446640fa3aed41e154a32adca421b58a8e6a4e113f8b21a3aeab3d76b24"
    );
    // Content-addressed: the same content gives the same reference.
    let again = host.ok("put_artifact", log_put(&invoke)).await;
    assert_eq!(again["ref"], reference["ref"]);
    // Durable before the reply: readable while the call is still in flight.
    let read = host
        .ok(
            "artifact",
            json!({"run": "r1", "ref": reference["ref"], "offset": 0, "limit": 9}),
        )
        .await;
    assert_eq!(read["next"], 9, "{read}");
    assert_eq!(read["eof"], false, "{read}");
    // A put that breaks the rules of the kind is refused at stage input.
    let mut bad = log_put(&invoke);
    bad["kind"] = json!("json");
    bad["content"] = json!("{not json");
    let error = host.err("put_artifact", bad).await;
    assert_eq!(error["code"], "validation_failed", "{error}");
    assert_eq!(error["data"]["stage"], "input", "{error}");
    host.reply_value(&invoke, json!({"log": reference["ref"]}))
        .await;
    let decide = host.next_request().await;
    assert_eq!(decide["op"], "decide", "{decide}");
    // The call was answered: its id no longer allows puts.
    let error = host.err("put_artifact", log_put(&invoke)).await;
    assert_eq!(error["code"], "conflict", "{error}");
    assert_eq!(error["data"]["reason"], "not_in_flight", "{error}");
    assert_eq!(error["data"]["invoke"], invoke["id"], "{error}");
    host.decide(
        &decide,
        json!({}),
        json!({"type": "finish", "output": "done"}),
    )
    .await;
    assert_eq!(host.settle("r1").await["status"], "completed");
    host.close().await;
    host.assert_clean();
}

/// Without the host capability `artifacts`, `put_artifact` is `unsupported_capability`.
#[tokio::test]
async fn put_artifact_needs_the_capability() {
    let host = Host::start();
    tool_host(&host, false).await;
    host.ok(
        "start",
        driven(
            "r1",
            json!({"tools": ["pytest"], "policy": {"default": "allow"}}),
            None,
        ),
    )
    .await;
    let decide = host.next_request().await;
    host.decide(
        &decide,
        json!({}),
        json!({"type": "tool", "name": "pytest", "args": {}}),
    )
    .await;
    let invoke = host.next_request().await;
    let error = host.err("put_artifact", log_put(&invoke)).await;
    assert_eq!(error["code"], "unsupported_capability", "{error}");
    assert_eq!(error["data"]["capability"], "artifacts", "{error}");
    host.reply_value(&invoke, json!({})).await;
    let decide = host.next_request().await;
    host.decide(
        &decide,
        json!({}),
        json!({"type": "finish", "output": "done"}),
    )
    .await;
    assert_eq!(host.settle("r1").await["status"], "completed");
    host.close().await;
    host.assert_clean();
}
