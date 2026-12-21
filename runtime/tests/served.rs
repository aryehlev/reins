//! Controllers, tools, models and policies served by the host on its own connection (protocol
//! section 8.12): round trips, the checks of section 6.5, deadlines, cancellation, late and
//! mismatched replies, and recovery on a new connection.

mod support;

use std::sync::Arc;
use std::time::Duration;

use reins_core::store::{MemoryStore, Store};
use reins_runtime::{RuntimeOptions, Settings};
use serde_json::{json, Value};
use support::*;

fn hosted(run: &str, extra: Value) -> Value {
    let mut config = json!({
        "version": 1,
        "controller": {"kind": "host", "name": "ctl"},
    });
    for (key, value) in extra.as_object().unwrap() {
        config[key] = value.clone();
    }
    start_params(run, json!({"goal": "test"}), config, None)
}

fn tool_with_output(name: &str) -> Value {
    json!({
        "name": name,
        "description": "A test tool.",
        "input_schema": {"type": "object", "properties": {"x": {"type": "integer"}}, "required": ["x"]},
        "output_schema": {"type": "object", "properties": {"ok": {"type": "boolean"}}, "required": ["ok"]},
        "effects": [],
        "idempotent": true,
    })
}

async fn failure(host: &Host, run: &str) -> Value {
    let result = host.settle(run).await;
    assert_eq!(result["status"], "failed", "{result}");
    result["error"].clone()
}

#[tokio::test]
async fn a_host_controller_decides_and_is_named_when_there_are_several() {
    let host = Host::start();
    host.hello(
        json!({"controllers": [{"name": "ctl"}, {"name": "other", "description": "unused"}]}),
    )
    .await;
    host.ok("start", hosted("r1", json!({}))).await;
    let decide = host.next_request().await;
    assert_eq!(decide["op"], "decide");
    assert_eq!(decide["id"], "r1/0");
    assert_eq!(decide["controller"], "ctl");
    assert_eq!(decide["event"], json!({"type": "start"}));
    host.decide(
        &decide,
        json!({"n": 1}),
        json!({"type": "finish", "output": {"answer": 42}}),
    )
    .await;
    let result = host.settle("r1").await;
    assert_eq!(result["status"], "completed");
    assert_eq!(result["output"], json!({"answer": 42}));

    // With one controller the member is left out.
    let single = Host::start();
    single
        .hello(json!({"controllers": [{"name": "ctl"}]}))
        .await;
    single.ok("start", hosted("r1", json!({}))).await;
    let decide = single.next_request().await;
    assert!(decide.get("controller").is_none());
    single
        .decide(
            &decide,
            json!({}),
            json!({"type": "fail", "error": {"code": "blocked", "message": "no"}}),
        )
        .await;
    assert_eq!(failure(&single, "r1").await["code"], "blocked");
    for host in [host, single] {
        host.close().await;
        host.assert_clean();
    }
}

#[tokio::test]
async fn rejected_decisions_fail_the_run_with_their_cause() {
    let host = Host::start();
    host.hello_with(
        json!(["model", "tool", "finish", "fail"]),
        json!({"controllers": [{"name": "ctl"}]}),
    )
    .await;
    type Reply = Box<dyn Fn(&Value) -> Value>;
    let cases: Vec<(&str, Reply, &str)> = vec![
        (
            "own_error",
            Box::new(
                |request| json!({"v": 1, "id": request["id"], "error": {"code": "x_broken", "message": "it broke"}}),
            ),
            "x_broken",
        ),
        (
            "unknown_action",
            Box::new(
                |request| json!({"v": 1, "id": request["id"], "state": {}, "action": {"type": "dance"}}),
            ),
            "unsupported_action",
        ),
        (
            "action_capability",
            Box::new(
                |request| json!({"v": 1, "id": request["id"], "state": {}, "action": {"type": "input", "prompt": "?"}}),
            ),
            "unsupported_action",
        ),
        (
            "member_capability",
            Box::new(
                |request| json!({"v": 1, "id": request["id"], "state": {}, "action": {"type": "finish"}, "emit": [{"name": "progress"}]}),
            ),
            "unsupported_capability",
        ),
        (
            "invalid",
            Box::new(|request| json!({"v": 1, "id": request["id"], "action": {"type": "finish"}})),
            "invalid_message",
        ),
        (
            "version",
            Box::new(
                |request| json!({"v": 2, "id": request["id"], "state": {}, "action": {"type": "finish"}}),
            ),
            "unsupported_version",
        ),
        (
            "two_forms",
            Box::new(
                |request| json!({"v": 1, "id": request["id"], "state": {}, "action": {"type": "finish"}, "error": {"code": "internal", "message": "x"}}),
            ),
            "invalid_message",
        ),
    ];
    for (run, reply, cause) in cases {
        host.ok("start", hosted(run, json!({}))).await;
        let request = host.next_request().await;
        assert_eq!(request["run"], run);
        host.send(&reply(&request)).await;
        let error = failure(&host, run).await;
        assert_eq!(error["code"], "controller_failed", "{run}");
        assert_eq!(error["data"]["cause"]["code"], cause, "{run}: {error}");
    }
    host.close().await;
    host.assert_clean();
}

#[tokio::test]
async fn a_mismatched_reply_rejects_the_decides_in_flight() {
    let host = Host::start();
    host.hello(json!({"controllers": [{"name": "ctl"}]})).await;
    host.ok("start", hosted("r1", json!({}))).await;
    host.ok("start", hosted("r2", json!({}))).await;
    let first = host.next_request().await;
    let second = host.next_request().await;
    host.send(&json!({"v": 1, "id": "never-issued", "state": {}, "action": {"type": "finish"}}))
        .await;
    for request in [&first, &second] {
        let run = request["run"].as_str().unwrap();
        let error = failure(&host, run).await;
        assert_eq!(error["data"]["cause"]["code"], "mismatched_reply");
    }
    // Both requests were closed: the host is told to stop, and the replies are now late.
    let mut cancelled = vec![
        host.notification_where(|message| message["op"] == "cancel")
            .await["id"]
            .clone(),
        host.notification_where(|message| message["op"] == "cancel")
            .await["id"]
            .clone(),
    ];
    cancelled.sort_by_key(ToString::to_string);
    assert_eq!(cancelled, [json!("r1/0"), json!("r2/0")]);
    host.decide(&first, json!({}), json!({"type": "finish"}))
        .await;
    // A second reply to an answered request is mismatched too: it rejects the decide in flight.
    host.ok("start", hosted("r3", json!({}))).await;
    let third = host.next_request().await;
    host.decide(
        &third,
        json!({}),
        json!({"type": "tool", "name": "t", "args": {}}),
    )
    .await;
    let fourth = host.next_request().await;
    assert_eq!(fourth["id"], "r3/1");
    host.decide(&third, json!({}), json!({"type": "finish"}))
        .await;
    let error = failure(&host, "r3").await;
    assert_eq!(error["data"]["cause"]["code"], "mismatched_reply");
    host.close().await;
    host.assert_clean();
}

#[tokio::test]
async fn the_decide_deadline_closes_the_request_and_late_replies_change_nothing() {
    let host = Host::start();
    host.hello(json!({"controllers": [{"name": "ctl"}]})).await;
    host.ok(
        "start",
        hosted("r1", json!({"deadlines": {"decide_ms": 200}})),
    )
    .await;
    let decide = host.next_request().await;
    let error = failure(&host, "r1").await;
    assert_eq!(error["data"]["cause"]["code"], "deadline_exceeded");
    let cancel = host
        .notification_where(|message| message["op"] == "cancel")
        .await;
    assert_eq!(cancel["id"], "r1/0");
    host.decide(&decide, json!({}), json!({"type": "finish", "output": 1}))
        .await;
    // The late reply is discarded: the connection works, nothing else fails.
    host.ok("start", hosted("r2", json!({}))).await;
    let decide = host.next_request().await;
    host.decide(&decide, json!({}), json!({"type": "finish", "output": 2}))
        .await;
    assert_eq!(host.settle("r2").await["output"], 2);
    assert_eq!(
        host.ok("result", json!({"run": "r1"})).await["status"],
        "failed"
    );
    host.close().await;
    host.assert_clean();
}

#[tokio::test]
async fn host_tools_and_policies_round_trip() {
    let host = Host::start();
    host.hello(json!({
        "controllers": [{"name": "ctl"}],
        "tools": [tool_with_output("t")],
        "policies": [{"name": "gate"}]
    }))
    .await;
    let config = json!({"tools": ["t"], "policy": {"kind": "host", "name": "gate"}});
    host.ok("start", hosted("r1", config.clone())).await;
    let sub = host.ok("subscribe", json!({"run": "r1", "after": 0})).await["sub"].clone();
    let decide = host.next_request().await;
    host.decide(
        &decide,
        json!({}),
        json!({"type": "tool", "name": "t", "args": {"x": 1}}),
    )
    .await;

    // The policy is asked first.
    let query = host.next_request().await;
    assert_eq!(query["op"], "invoke");
    assert_eq!(query["capability"], "policy:gate");
    assert_eq!(query["id"], "r1/0/policy");
    assert!(query.get("effect").is_none());
    assert_eq!(query["args"]["tool"], "t");
    assert_eq!(query["args"]["effect"], "r1/0");
    assert_eq!(query["args"]["args"], json!({"x": 1}));
    assert!(query["args"]["args_hash"]
        .as_str()
        .unwrap()
        .starts_with("sha256:"));
    host.reply_value(&query, json!({"decision": "allow"})).await;

    // Then the tool.
    let invoke = host.next_request().await;
    assert_eq!(invoke["capability"], "tool:t");
    assert_eq!(invoke["id"], "r1/call_1");
    assert_eq!(invoke["effect"], "r1/0");
    assert_eq!(invoke["args"], json!({"x": 1}));
    host.send(&json!({"v": 1, "id": invoke["id"], "delta": {"pct": 50}}))
        .await;
    host.send(&json!({"v": 1, "id": invoke["id"], "value": {"ok": true},
        "evidence": [{"name": "t", "passed": true, "summary": "fine"}]}))
        .await;
    let decide = host.next_request().await;
    assert_eq!(decide["event"]["type"], "tool");
    assert_eq!(decide["event"]["value"], json!({"ok": true}));
    host.decide(
        &decide,
        json!({}),
        json!({"type": "finish", "output": "done"}),
    )
    .await;
    let result = host.settle("r1").await;
    assert_eq!(result["status"], "completed");
    assert_eq!(result["evidence"][0]["name"], "t");
    assert_eq!(result["evidence"][0]["passed"], true);
    let progress = host
        .notification_where(|message| {
            message["sub"] == sub && message["event"]["type"] == "tool.progress"
        })
        .await;
    assert_eq!(progress["event"]["delta"], json!({"pct": 50}));

    // A denying policy, and one that answers nonsense, deny.
    for (run, answer) in [
        (
            "r2",
            json!({"v": 1, "value": {"decision": "deny", "reason": "not today"}}),
        ),
        ("r3", json!({"v": 1, "value": {"decision": "perhaps"}})),
        (
            "r4",
            json!({"v": 1, "error": {"code": "internal", "message": "policy down"}}),
        ),
    ] {
        host.ok("start", hosted(run, config.clone())).await;
        let decide = host.next_request().await;
        host.decide(
            &decide,
            json!({}),
            json!({"type": "tool", "name": "t", "args": {"x": 1}}),
        )
        .await;
        let query = host.next_request().await;
        let mut answer = answer.clone();
        answer["id"] = query["id"].clone();
        host.send(&answer).await;
        let decide = host.next_request().await;
        assert_eq!(decide["event"]["error"]["code"], "denied", "{run}");
        host.decide(&decide, json!({}), json!({"type": "finish"}))
            .await;
        host.settle(run).await;
    }
    host.close().await;
    host.assert_clean();
}

#[tokio::test]
async fn host_tool_failures_deadlines_and_cancellation() {
    let host = Host::start();
    host.hello(json!({
        "controllers": [{"name": "ctl"}],
        "tools": [tool_with_output("t")]
    }))
    .await;
    let config = json!({
        "tools": ["t"],
        "policy": {"default": "allow"},
        "deadlines": {"tool_ms": 300}
    });
    host.ok("start", hosted("r1", config.clone())).await;
    let tool = json!({"type": "tool", "name": "t", "args": {"x": 1}});

    // An error code a tool may not use is delivered as tool_failed with the cause.
    let decide = host.next_request().await;
    host.decide(&decide, json!({}), tool.clone()).await;
    let invoke = host.next_request().await;
    host.reply_error(&invoke, "denied", "I deny").await;
    let decide = host.next_request().await;
    assert_eq!(decide["event"]["error"]["code"], "tool_failed");
    assert_eq!(decide["event"]["error"]["data"]["cause"]["code"], "denied");

    // A value that violates the output schema.
    host.decide(&decide, json!({}), tool.clone()).await;
    let invoke = host.next_request().await;
    host.reply_value(&invoke, json!({"ok": "yes"})).await;
    let decide = host.next_request().await;
    assert_eq!(decide["event"]["error"]["code"], "validation_failed");

    // The deadline: the call is closed and the host told to stop.
    host.decide(&decide, json!({}), tool.clone()).await;
    let invoke = host.next_request().await;
    let decide = host.next_request().await;
    assert_eq!(decide["event"]["error"]["code"], "deadline_exceeded");
    let cancel = host
        .notification_where(|message| message["op"] == "cancel")
        .await;
    assert_eq!(cancel["id"], invoke["id"]);
    // Late reply and late delta: discarded.
    host.send(&json!({"v": 1, "id": invoke["id"], "delta": {}}))
        .await;
    host.reply_value(&invoke, json!({"ok": true})).await;

    // Cancelling the run while a tool call is in flight.
    host.decide(&decide, json!({}), tool.clone()).await;
    let invoke = host.next_request().await;
    host.ok("cancel", json!({"run": "r1"})).await;
    let cancel = host
        .notification_where(|message| message["op"] == "cancel")
        .await;
    assert_eq!(cancel["id"], invoke["id"]);
    assert_eq!(host.settle("r1").await["status"], "cancelled");
    host.close().await;
    host.assert_clean();
}

#[tokio::test]
async fn host_model_errors_are_restricted() {
    let host = Host::start();
    host.hello(json!({"controllers": [{"name": "ctl"}], "models": [{"name": "scripted"}]}))
        .await;
    host.ok(
        "start",
        hosted("r1", json!({"models": {"coder": {"provider": "scripted"}}})),
    )
    .await;
    let decide = host.next_request().await;
    host.decide(
        &decide,
        json!({}),
        json!({"type": "model", "name": "coder", "args": {"q": 1}}),
    )
    .await;
    let invoke = host.next_request().await;
    assert_eq!(invoke["capability"], "model:scripted");
    assert_eq!(invoke["options"], json!({"role": "coder"}));
    // A stream item becomes a model.delta for subscribers.
    let sub = host.ok("subscribe", json!({"run": "r1", "after": 0})).await["sub"].clone();
    host.send(&json!({"v": 1, "id": invoke["id"], "delta": {"text": "Hel"}}))
        .await;
    let delta = host
        .notification_where(|message| {
            message["sub"] == sub && message["event"]["type"] == "model.delta"
        })
        .await;
    assert_eq!(delta["event"]["delta"], json!({"text": "Hel"}));
    assert_eq!(delta["event"]["call"], "call_1");
    host.ok("unsubscribe", json!({"sub": sub})).await;
    host.reply_error(&invoke, "conflict", "no").await;
    let decide = host.next_request().await;
    assert_eq!(decide["event"]["error"]["code"], "model_failed");
    assert_eq!(
        decide["event"]["error"]["data"]["cause"]["code"],
        "conflict"
    );
    host.decide(&decide, json!({}), json!({"type": "finish"}))
        .await;
    host.settle("r1").await;
    host.close().await;
    host.assert_clean();
}

/// A run that waits for approval of the host tool `t`.
async fn waiting_for_approval(host: &Host, run: &str) {
    let config = json!({
        "tools": ["t"],
        "policy": {"default": "deny", "rules": [{"tool": "t", "decision": "defer"}]}
    });
    host.ok("start", hosted(run, config)).await;
    let decide = host.next_request().await;
    host.decide(
        &decide,
        json!({"waiting": true}),
        json!({"type": "tool", "name": "t", "args": {"x": 7}}),
    )
    .await;
    assert_eq!(host.settle(run).await["status"], "awaiting_approval");
}

fn shared(store: &Arc<dyn Store>) -> RuntimeOptions {
    RuntimeOptions::new(Settings::default()).with_store(store.clone())
}

#[tokio::test]
async fn a_new_connection_recovers_runs_it_can_serve() {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let provides = json!({"controllers": [{"name": "ctl"}], "tools": [tool_with_output("t")]});

    // Connection A starts two runs and goes away while they wait for approval.
    let first = Host::with(shared(&store));
    first.hello(provides.clone()).await;
    waiting_for_approval(&first, "r1").await;
    waiting_for_approval(&first, "r2").await;
    first.close().await;
    first.assert_clean();

    // A host that does not provide the controller cannot recover the run.
    let without = Host::with(shared(&store));
    without
        .hello(json!({"tools": [tool_with_output("t")]}))
        .await;
    let error = without.err("resume", json!({"run": "r1"})).await;
    assert_eq!(error["code"], "internal");
    // Reads work without recovering.
    assert_eq!(
        without.ok("result", json!({"run": "r1"})).await["status"],
        "awaiting_approval"
    );
    without.close().await;

    // Nor can one that negotiated fewer capabilities than the run uses.
    let fewer = Host::with(shared(&store));
    fewer
        .hello_with(json!(["model", "tool", "finish", "fail"]), provides.clone())
        .await;
    let error = fewer.err("resume", json!({"run": "r1"})).await;
    assert_eq!(error["code"], "internal");
    assert!(error["message"].as_str().unwrap().contains("capabilities"));
    fewer.close().await;

    // The same names and capabilities: resolve recovers the run here and it completes.
    let second = Host::with(shared(&store));
    second.hello(provides.clone()).await;
    let pending = second.ok("result", json!({"run": "r1"})).await["pending"][0]["id"].clone();
    second
        .ok(
            "resolve",
            json!({"run": "r1", "request": pending, "response": {"decision": "allow"}}),
        )
        .await;
    let invoke = second.next_request().await;
    assert_eq!(invoke["capability"], "tool:t");
    assert_eq!(invoke["args"], json!({"x": 7}));
    assert!(invoke["id"].as_str().unwrap().starts_with("r1/"));
    second.reply_value(&invoke, json!({"ok": true})).await;
    let decide = second.next_request().await;
    assert_eq!(decide["id"], "r1/1");
    assert_eq!(decide["state"], json!({"waiting": true}));
    second
        .decide(
            &decide,
            json!({}),
            json!({"type": "finish", "output": "recovered"}),
        )
        .await;
    assert_eq!(second.settle("r1").await["output"], "recovered");
    let types = Host::types(&second.events("r1").await);
    assert!(types.contains(&"run.resumed".to_owned()), "{types:?}");
    second.close().await;
    second.assert_clean();

    // With the recover setting, the runs of the store are recovered after hello.
    let settings = Settings {
        recover: true,
        ..Settings::default()
    };
    let third = Host::with(RuntimeOptions::new(settings).with_store(store.clone()));
    third.hello(provides).await;
    let mut resumed = false;
    for _ in 0..100 {
        let types = Host::types(&third.events("r2").await);
        if types.contains(&"run.resumed".to_owned()) {
            resumed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(resumed, "r2 was recovered without resume");
    let pending = third.ok("result", json!({"run": "r2"})).await["pending"][0]["id"].clone();
    third
        .ok(
            "resolve",
            json!({"run": "r2", "request": pending, "response": {"decision": "deny"}}),
        )
        .await;
    let decide = third.next_request().await;
    assert_eq!(decide["event"]["error"]["code"], "denied");
    third
        .decide(&decide, json!({}), json!({"type": "finish"}))
        .await;
    assert_eq!(third.settle("r2").await["status"], "completed");
    third.close().await;
    third.assert_clean();
}

/// Every capability of [`Host::hello`], and `deadline`.
fn with_deadline() -> Value {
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
        "deadline"
    ])
}

#[tokio::test]
async fn a_host_controller_that_negotiated_deadline_is_told_the_time_the_engine_waits() {
    // Section 6.1, revision 1.4: with `deadline`, a decide request carries `deadline_ms`, the
    // time the runtime waits for the reply: the run's `decide_ms`, or what is left of its
    // elapsed-time budget when that is less. Without it, the request has no `deadline_ms`.
    let host = Host::start();
    let hello = host
        .hello_with(with_deadline(), json!({"controllers": [{"name": "ctl"}]}))
        .await;
    assert!(
        hello["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("deadline")),
        "{hello}"
    );
    host.ok(
        "start",
        hosted("r1", json!({"deadlines": {"decide_ms": 7_000}})),
    )
    .await;
    let decide = host.next_request().await;
    assert_eq!(decide["deadline_ms"], 7_000, "{decide}");
    host.decide(&decide, json!({}), json!({"type": "finish"}))
        .await;
    host.settle("r1").await;
    host.ok(
        "start",
        hosted(
            "r2",
            json!({"deadlines": {"decide_ms": 7_000}, "budget": {"max_elapsed_ms": 3_000}}),
        ),
    )
    .await;
    let decide = host.next_request().await;
    let ms = decide["deadline_ms"].as_u64().expect("deadline_ms");
    assert!((1..=3_000).contains(&ms), "{decide}");
    host.decide(&decide, json!({}), json!({"type": "finish"}))
        .await;
    host.settle("r2").await;
    host.close().await;
    host.assert_clean();

    let host = Host::start();
    host.hello(json!({"controllers": [{"name": "ctl"}]})).await;
    host.ok(
        "start",
        hosted("r1", json!({"deadlines": {"decide_ms": 7_000}})),
    )
    .await;
    let decide = host.next_request().await;
    assert!(decide.get("deadline_ms").is_none(), "{decide}");
    host.decide(&decide, json!({}), json!({"type": "finish"}))
        .await;
    host.settle("r1").await;
    host.close().await;
    host.assert_clean();
}

#[tokio::test]
async fn a_host_policy_is_told_the_time_the_engine_waits_and_a_query_given_up_is_cancelled() {
    // Section 7.8, revision 1.4: a policy query's `deadline_ms` is the time the engine waits for
    // the decision, which an elapsed-time budget may shorten, and the runtime sends `cancel`
    // for a query it stops waiting for: at that deadline, and when the run is cancelled.
    let host = Host::start();
    host.hello(json!({
        "controllers": [{"name": "ctl"}],
        "tools": [tool_with_output("t")],
        "policies": [{"name": "gate"}]
    }))
    .await;
    let tool_call = json!({"type": "tool", "name": "t", "args": {"x": 1}});
    let gated = |extra: Value| {
        let mut config = json!({"tools": ["t"], "policy": {"kind": "host", "name": "gate"}});
        for (key, value) in extra.as_object().unwrap() {
            config[key] = value.clone();
        }
        config
    };

    // The budget leaves less than `decide_ms`: the query carries what is left.
    host.ok(
        "start",
        hosted(
            "r1",
            gated(json!({"deadlines": {"decide_ms": 60_000}, "budget": {"max_elapsed_ms": 5_000}})),
        ),
    )
    .await;
    let decide = host.next_request().await;
    host.decide(&decide, json!({}), tool_call.clone()).await;
    let query = host.next_request().await;
    assert_eq!(query["capability"], "policy:gate");
    let ms = query["deadline_ms"].as_u64().unwrap();
    assert!((1..=5_000).contains(&ms), "{query}");
    host.reply_value(&query, json!({"decision": "deny"})).await;
    let decide = host.next_request().await;
    host.decide(&decide, json!({}), json!({"type": "finish"}))
        .await;
    host.settle("r1").await;

    // Unanswered: at the deadline the query is denied and cancelled.
    host.ok(
        "start",
        hosted("r2", gated(json!({"deadlines": {"decide_ms": 300}}))),
    )
    .await;
    let decide = host.next_request().await;
    host.decide(&decide, json!({}), tool_call.clone()).await;
    let query = host.next_request().await;
    assert_eq!(query["deadline_ms"], 300, "{query}");
    let cancel = host
        .notification_where(|message| message["op"] == "cancel" && message["id"] == query["id"])
        .await;
    assert_eq!(cancel["id"], "r2/0/policy");
    let decide = host.next_request().await;
    assert_eq!(decide["event"]["error"]["code"], "denied", "{decide}");
    host.decide(&decide, json!({}), json!({"type": "finish"}))
        .await;
    host.settle("r2").await;

    // Cancelling the run cancels the query.
    host.ok("start", hosted("r3", gated(json!({})))).await;
    let decide = host.next_request().await;
    host.decide(&decide, json!({}), tool_call).await;
    let query = host.next_request().await;
    host.ok("cancel", json!({"run": "r3"})).await;
    let cancel = host
        .notification_where(|message| message["op"] == "cancel" && message["id"] == query["id"])
        .await;
    assert_eq!(cancel["id"], "r3/0/policy");
    assert_eq!(host.settle("r3").await["status"], "cancelled");
    host.close().await;
    host.assert_clean();
}

/// `isolation.peer_claims: refuse` (`--isolation-claims refuse`): the runtime did not start the
/// host's process, so a host tool that declares an isolation level is not contained at it. Its
/// call fails with `isolation_unavailable` (reason `not_contained`) before the policy or the
/// host is asked; a tool that declares none still runs (protocol section 10.12, revision 1.4).
#[tokio::test]
async fn refused_peer_claims_disable_host_tools_that_declare_isolation() {
    for (claims, contained) in [("refuse", false), ("accept", true)] {
        let settings =
            Settings::from_json(&json!({"isolation": {"peer_claims": claims}}).to_string())
                .unwrap();
        let host = Host::with(RuntimeOptions::new(settings));
        let mut boxed = plain_tool("boxed", true);
        boxed["isolation"] = json!("process");
        host.hello(json!({"controllers": [{"name": "ctl"}],
            "tools": [boxed, plain_tool("plain", true)]}))
            .await;
        host.ok(
            "start",
            hosted(
                "r1",
                json!({"tools": ["boxed", "plain"], "policy": {"default": "allow"}}),
            ),
        )
        .await;
        let decide = host.next_request().await;
        host.decide(
            &decide,
            json!({}),
            json!({"type": "tool", "name": "boxed", "args": {}}),
        )
        .await;
        let next = host.next_request().await;
        if contained {
            // Accepted, the host's claim stands: the host is asked to run the tool.
            assert_eq!(next["op"], "invoke", "{claims}: {next}");
            host.reply_value(&next, json!({"ran": true})).await;
            let decide = host.next_request().await;
            assert_eq!(decide["event"]["value"], json!({"ran": true}), "{decide}");
            host.decide(
                &decide,
                json!({}),
                json!({"type": "finish", "output": "done"}),
            )
            .await;
        } else {
            assert_eq!(next["op"], "decide", "{claims}: {next}");
            let error = &next["event"]["error"];
            assert_eq!(error["code"], "isolation_unavailable", "{next}");
            assert_eq!(error["data"]["reason"], "not_contained", "{next}");
            assert_eq!(error["data"]["tool"], "boxed", "{next}");
            assert_eq!(error["data"]["isolation"], "process", "{next}");
            host.decide(
                &next,
                json!({}),
                json!({"type": "tool", "name": "plain", "args": {}}),
            )
            .await;
            let invoke = host.next_request().await;
            assert_eq!(invoke["op"], "invoke", "{invoke}");
            assert_eq!(invoke["capability"], "tool:plain", "{invoke}");
            host.reply_value(&invoke, json!({"ran": true})).await;
            let decide = host.next_request().await;
            host.decide(
                &decide,
                json!({}),
                json!({"type": "finish", "output": "done"}),
            )
            .await;
        }
        let result = host.settle("r1").await;
        assert_eq!(result["status"], "completed", "{claims}: {result}");
        host.close().await;
        host.assert_clean();
    }
}
