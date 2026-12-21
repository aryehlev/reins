//! Contract 1 over in-process pipes: `hello`, every host operation, concurrency, and every error
//! of protocol section 8 (and section 2.7) the runtime emits.

mod support;

use std::time::Duration;

use serde_json::{json, Value};
use support::*;

/// A one-pass run whose model the host serves.
fn one_pass(run: &str) -> Value {
    start_params(
        run,
        json!({"task": TASK}),
        json!({
            "version": 1,
            "controller": {"kind": "builtin", "name": "one-pass"},
            "models": {"coder": {"provider": "scripted", "model": "m-1", "options": {"temperature": 0}}},
            "budget": {"max_steps": 24}
        }),
        None,
    )
}

/// A run driven by the host's controller `ctl`.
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

#[tokio::test]
async fn hello_negotiates_version_and_capabilities() {
    let host = Host::start();
    let result = host
        .hello_with(
            json!(["input", "signal", "children", "x_future"]),
            Value::Null,
        )
        .await;
    assert_eq!(result["protocol"], 1);
    assert_eq!(result["runtime"]["name"], "reins");
    let capabilities: Vec<&str> = result["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .map(|name| name.as_str().unwrap())
        .collect();
    assert!(capabilities.contains(&"model") && capabilities.contains(&"budget"));
    // Child runs (revision 1.4) are offered unless `children.enabled` is false.
    assert!(capabilities.contains(&"children"), "{result}");

    // A second hello is refused.
    let error = host
        .err(
            "hello",
            json!({"protocol": {"min": 1, "max": 1}, "host": {"name": "h", "version": "1"}, "capabilities": []}),
        )
        .await;
    assert_eq!(error["code"], "conflict");
    assert_eq!(error["data"]["reason"], "hello_repeated");
    host.close().await;
    host.assert_clean();
}

/// `children.enabled: false`: the runtime does not offer `children`, so it is not negotiated
/// whatever the host asks for.
#[tokio::test]
async fn children_are_not_offered_when_the_settings_turn_them_off() {
    let settings =
        reins_runtime::Settings::from_json(r#"{"children": {"enabled": false}}"#).unwrap();
    let host = Host::with(reins_runtime::RuntimeOptions::new(settings));
    let result = host
        .hello_with(json!(["input", "children"]), Value::Null)
        .await;
    assert!(
        !result["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("children")),
        "{result}"
    );
    host.close().await;
    host.assert_clean();
}

#[tokio::test]
async fn every_operation_needs_hello_first() {
    let host = Host::start();
    for (op, params) in [
        ("start", one_pass("r")),
        ("events", json!({"run": "r", "after": 0})),
        ("subscribe", json!({"run": "r", "after": 0})),
        ("unsubscribe", json!({"sub": "sub_1"})),
        ("signal", json!({"run": "r", "input": {}})),
        (
            "resolve",
            json!({"run": "r", "request": "req_1", "response": {"decision": "allow"}}),
        ),
        ("cancel", json!({"run": "r"})),
        ("resume", json!({"run": "r"})),
        ("result", json!({"run": "r"})),
        ("artifact", json!({"run": "r", "ref": "diff_1"})),
    ] {
        let error = host.err(op, params).await;
        assert_eq!(error["code"], "conflict", "{op}");
        assert_eq!(error["data"]["reason"], "hello_required", "{op}");
    }
    // A hello whose versions do not overlap fails; the connection still waits for a hello.
    let error = host
        .err(
            "hello",
            json!({"protocol": {"min": 2, "max": 3}, "host": {"name": "h", "version": "1"}, "capabilities": []}),
        )
        .await;
    assert_eq!(error["code"], "unsupported_version");
    assert_eq!(error["data"]["supported"], json!({"min": 1, "max": 1}));
    let error = host.err("result", json!({"run": "r"})).await;
    assert_eq!(error["data"]["reason"], "hello_required");
    host.hello(Value::Null).await;
    let error = host.err("result", json!({"run": "r"})).await;
    assert_eq!(error["code"], "not_found");
    assert_eq!(error["data"]["run"], "r");
    host.close().await;
    host.assert_clean();
}

#[tokio::test]
async fn malformed_requests_are_answered_in_the_order_of_section_2_7() {
    let host = Host::start();
    host.hello(Value::Null).await;
    // Unknown op.
    let reply = host
        .request_with_id(
            "x1",
            "frobnicate",
            json!({"v": 1, "id": "x1", "op": "frobnicate", "params": {}}),
        )
        .await;
    assert_eq!(reply["error"]["code"], "unsupported_op");
    assert_eq!(reply["error"]["data"]["op"], "frobnicate");
    // Another version.
    let reply = host
        .request_with_id(
            "x2",
            "result",
            json!({"v": 2, "id": "x2", "op": "result", "params": {"run": "r"}}),
        )
        .await;
    assert_eq!(reply["error"]["code"], "unsupported_version");
    assert_eq!(reply["error"]["data"]["received"], 2);
    // Missing v.
    let reply = host
        .request_with_id(
            "x3",
            "result",
            json!({"id": "x3", "op": "result", "params": {"run": "r"}}),
        )
        .await;
    assert_eq!(reply["error"]["code"], "invalid_message");
    assert_eq!(reply["error"]["data"]["path"], "/v");
    // A schema violation: an unknown member, a missing one, a wrong type.
    for (id, params, path) in [
        ("x4", json!({"run": "r", "extra": 1}), "/params"),
        ("x5", json!({}), "/params"),
        (
            "x6",
            json!({"run": "r", "wait_ms": "soon"}),
            "/params/wait_ms",
        ),
    ] {
        let reply = host
            .request_with_id(
                id,
                "result",
                json!({"v": 1, "id": id, "op": "result", "params": params}),
            )
            .await;
        assert_eq!(reply["error"]["code"], "invalid_message", "{id}");
        assert!(
            reply["error"]["data"]["path"]
                .as_str()
                .unwrap()
                .starts_with(path),
            "{id}: {reply}"
        );
    }
    // A start whose configuration has another version does not validate.
    let mut params = one_pass("r");
    params["config"]["version"] = json!(2);
    let error = host.err("start", params).await;
    assert_eq!(error["code"], "invalid_message");
    // The connection still works.
    let error = host.err("resume", json!({"run": "nothing"})).await;
    assert_eq!(error["code"], "not_found");
    host.close().await;
    host.assert_clean();
}

#[tokio::test]
async fn a_line_that_is_not_well_formed_closes_the_connection() {
    let host = Host::start();
    host.hello(json!({"controllers": [{"name": "ctl"}]})).await;
    host.ok("start", hosted("r1", json!({}))).await;
    let decide = host.next_request().await;
    assert_eq!(decide["op"], "decide");
    host.send_line("{this is not json").await;
    // The runtime closes the connection: its output ends and serve returns.
    host.finished().await;
    host.assert_clean();
}

#[tokio::test]
async fn a_request_without_a_usable_id_is_a_connection_fault() {
    let host = Host::start();
    host.hello(Value::Null).await;
    host.send(&json!({"v": 1, "op": "result", "params": {"run": "r"}}))
        .await;
    host.finished().await;
    host.assert_clean();
}

#[tokio::test]
async fn start_events_result_with_a_host_model() {
    let host = Host::start();
    host.hello(json!({"models": [{"name": "scripted"}]})).await;
    let snapshot = host.ok("start", one_pass("r1")).await;
    assert_eq!(
        snapshot,
        json!({"run": "r1", "status": "running", "seq": 1})
    );

    // The model call arrives at the host.
    let invoke = host.next_request().await;
    assert_eq!(invoke["op"], "invoke");
    assert_eq!(invoke["capability"], "model:scripted");
    assert_eq!(invoke["run"], "r1");
    assert_eq!(invoke["id"], "r1/call_1");
    assert_eq!(invoke["effect"], "r1/0");
    assert_eq!(invoke["args"], json!({"task": TASK}));
    assert_eq!(
        invoke["options"],
        json!({"role": "coder", "model": "m-1", "options": {"temperature": 0}})
    );
    host.send(&json!({"v": 1, "id": invoke["id"], "delta": {"text": "thinking"}}))
        .await;
    host.reply_value(&invoke, json!({"patch": SECOND_PATCH}))
        .await;
    let result = host.settle("r1").await;
    assert_eq!(result["status"], "completed");
    assert_eq!(result["output"], json!({"patch": SECOND_PATCH}));
    let events = host.events("r1").await;
    assert_eq!(
        Host::types(&events),
        [
            "run.started",
            "step.decided",
            "model.started",
            "model.completed",
            "step.decided",
            "run.completed"
        ]
    );
    // A bounded read.
    let page = host
        .ok("events", json!({"run": "r1", "after": 2, "limit": 2}))
        .await;
    assert_eq!(page["events"].as_array().unwrap().len(), 2);
    assert_eq!(page["next"], 4);
    assert_eq!(page["done"], false);
    let page = host.ok("events", json!({"run": "r1", "after": 6})).await;
    assert_eq!(page["done"], true);
    let error = host
        .err("events", json!({"run": "r1", "after": 0, "limit": 0}))
        .await;
    assert_eq!(error["code"], "invalid_message");
    // start with a taken run ID.
    let error = host.err("start", one_pass("r1")).await;
    assert_eq!(error["code"], "conflict");
    assert_eq!(error["data"]["reason"], "run_exists");
    // resume of a final run, cancel of a final run (idempotent, unchanged).
    let snapshot = host.ok("cancel", json!({"run": "r1"})).await;
    assert_eq!(snapshot["status"], "completed");
    host.close().await;
    host.assert_clean();
}

#[tokio::test]
async fn unknown_references_refuse_start() {
    let host = Host::start();
    host.hello(json!({"controllers": [{"name": "ctl"}]})).await;
    // A controller nobody provides.
    let mut params = one_pass("r");
    params["config"]["controller"] = json!({"kind": "host", "name": "elsewhere"});
    let error = host.err("start", params).await;
    assert_eq!(error["code"], "validation_failed");
    assert_eq!(error["data"]["stage"], "config");
    // A provider nobody provides.
    let error = host.err("start", one_pass("r")).await;
    assert_eq!(error["code"], "validation_failed");
    // A tool nobody provides.
    let error = host
        .err("start", hosted("r", json!({"tools": ["missing.tool"]})))
        .await;
    assert_eq!(error["code"], "validation_failed");
    // A built-in controller with bad options.
    let mut params = one_pass("r");
    params["config"]["controller"] =
        json!({"kind": "builtin", "name": "coding.repair", "options": {"max_repairs": "many"}});
    params["config"]["models"] = json!({});
    let error = host.err("start", params).await;
    assert_eq!(error["code"], "validation_failed");
    // A worker that does not exist for a worker controller.
    let mut params = one_pass("r");
    params["config"]["controller"] = json!({"kind": "worker", "name": "c", "worker": "w"});
    params["config"]["models"] = json!({});
    let error = host.err("start", params).await;
    assert_eq!(error["code"], "validation_failed");
    assert_eq!(error["data"]["path"], "/config/controller/worker");
    host.close().await;
    host.assert_clean();
}

#[tokio::test]
async fn a_name_provided_twice_refuses_start() {
    let host = Host::start();
    host.hello(json!({
        "controllers": [{"name": "ctl"}],
        "tools": [plain_tool("workspace.read", true)],
        "models": [{"name": "anthropic"}]
    }))
    .await;
    let error = host
        .err("start", hosted("r", json!({"tools": ["workspace.read"]})))
        .await;
    assert_eq!(error["code"], "validation_failed");
    assert_eq!(error["data"]["path"], "/config/tools/0");
    assert!(error["message"]
        .as_str()
        .unwrap()
        .contains("provided twice"));
    let error = host
        .err(
            "start",
            hosted("r", json!({"models": {"m": {"provider": "anthropic"}}})),
        )
        .await;
    assert_eq!(error["data"]["path"], "/config/models/m/provider");
    host.close().await;
    host.assert_clean();
}

#[tokio::test]
async fn hello_refuses_a_name_listed_twice() {
    let host = Host::start();
    let error = host
        .err(
            "hello",
            json!({"protocol": {"min": 1, "max": 1}, "host": {"name": "h", "version": "1"}, "capabilities": [],
                   "provides": {"tools": [plain_tool("t", true), plain_tool("t", false)]}}),
        )
        .await;
    assert_eq!(error["code"], "invalid_message");
    assert_eq!(error["data"]["path"], "/params/provides/tools/1/name");
    host.close().await;
    host.assert_clean();
}

#[tokio::test]
async fn subscribe_streams_events_then_end_and_unsubscribe_stops_it() {
    let host = Host::start();
    host.hello(json!({"models": [{"name": "scripted"}]})).await;
    host.ok("start", one_pass("r1")).await;
    let sub = host.ok("subscribe", json!({"run": "r1", "after": 0})).await["sub"].clone();
    let invoke = host.next_request().await;
    host.send(&json!({"v": 1, "id": invoke["id"], "delta": {"text": "a"}}))
        .await;
    host.reply_value(&invoke, json!({"patch": SECOND_PATCH}))
        .await;
    let mut seen = Vec::new();
    loop {
        let notification = host.next_notification().await;
        assert_eq!(notification["sub"], sub);
        if notification["op"] == "end" {
            break;
        }
        seen.push(notification["event"]["type"].as_str().unwrap().to_owned());
    }
    let durable: Vec<&String> = seen.iter().filter(|kind| *kind != "model.delta").collect();
    assert_eq!(
        durable,
        [
            "run.started",
            "step.decided",
            "model.started",
            "model.completed",
            "step.decided",
            "run.completed"
        ]
    );
    // Unsubscribing after the end is harmless; an unknown sub is not found.
    assert_eq!(host.ok("unsubscribe", json!({"sub": sub})).await, json!({}));
    let error = host.err("unsubscribe", json!({"sub": "sub_none"})).await;
    assert_eq!(error["code"], "not_found");
    assert_eq!(error["data"]["sub"], "sub_none");
    // Subscribing to a final run delivers what is left, then end.
    let late = host.ok("subscribe", json!({"run": "r1", "after": 5})).await["sub"].clone();
    let notification = host.next_notification().await;
    assert_eq!(notification["sub"], late);
    assert_eq!(notification["event"]["type"], "run.completed");
    assert_eq!(host.next_notification().await["op"], "end");
    let error = host
        .err("subscribe", json!({"run": "nothing", "after": 0}))
        .await;
    assert_eq!(error["data"]["run"], "nothing");
    host.close().await;
    host.assert_clean();
}

#[tokio::test]
async fn nothing_follows_the_reply_to_unsubscribe() {
    let host = Host::start();
    host.hello(json!({"controllers": [{"name": "ctl"}]})).await;
    host.ok("start", hosted("r1", json!({}))).await;
    let sub = host.ok("subscribe", json!({"run": "r1", "after": 0})).await["sub"].clone();
    let first = host.next_notification().await;
    assert_eq!(first["event"]["type"], "run.started");
    let reply = host.request("unsubscribe", json!({"sub": sub})).await;
    assert_eq!(reply["result"], json!({}));
    // Finish the run: its events must not reach the closed subscription.
    let decide = host.next_request().await;
    host.decide(&decide, json!({}), json!({"type": "finish", "output": 1}))
        .await;
    assert_eq!(host.settle("r1").await["status"], "completed");
    let lines = host.lines.lock().unwrap().clone();
    let position = lines
        .iter()
        .position(|line| line["id"] == reply["id"])
        .unwrap();
    assert!(
        lines[position..]
            .iter()
            .all(|line| line.get("sub") != Some(&sub)),
        "a notification after the reply to unsubscribe"
    );
    host.close().await;
    host.assert_clean();
}

#[tokio::test]
async fn no_operation_blocks_the_connection() {
    let host = Host::start();
    host.hello(json!({"controllers": [{"name": "ctl"}]})).await;
    host.ok("start", hosted("r1", json!({}))).await;
    let _decide = host.next_request().await;
    // A long result wait and a long events wait are in flight...
    let waiting = {
        let host = host.clone();
        tokio::spawn(async move {
            host.ok("result", json!({"run": "r1", "wait_ms": 1500}))
                .await
        })
    };
    let reading = {
        let host = host.clone();
        tokio::spawn(async move {
            host.ok("events", json!({"run": "r1", "after": 2, "wait_ms": 1500}))
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    // ...and other requests are answered meanwhile.
    let started = std::time::Instant::now();
    let page = host.ok("events", json!({"run": "r1", "after": 0})).await;
    assert_eq!(page["events"].as_array().unwrap().len(), 1);
    assert!(started.elapsed() < Duration::from_millis(1000));
    assert!(!waiting.is_finished() && !reading.is_finished());
    assert_eq!(waiting.await.unwrap()["status"], "running");
    assert_eq!(reading.await.unwrap()["events"], json!([]));
    host.close().await;
    host.assert_clean();
}

#[tokio::test]
async fn signal_resolve_cancel_resume_and_artifact() {
    let host = Host::start();
    host.hello(json!({"controllers": [{"name": "ctl"}]})).await;
    let workspace = shout_workspace(&["fs.read", "fs.write"]);
    let mut params = hosted(
        "r1",
        json!({
            "tools": ["workspace.write"],
            "grants": ["fs.read", "fs.write"],
            "policy": {"default": "defer"}
        }),
    );
    params["task"]["workspace"] = workspace;
    host.ok("start", params).await;

    // A signal reaches the next decide request (capability signal).
    let first = host.next_request().await;
    assert_eq!(first["id"], "r1/0");
    let signal = host
        .ok(
            "signal",
            json!({"run": "r1", "input": {"note": "be brief"}}),
        )
        .await;
    assert!(signal["signal"].is_string());
    host.decide(
        &first,
        json!({"step": 1}),
        json!({"type": "tool", "name": "workspace.write", "args": {"path": "notes.txt", "content": "return text\n", "base_hash": null}}),
    )
    .await;

    // The default policy defers: an approval request.
    let result = host.settle("r1").await;
    assert_eq!(result["status"], "awaiting_approval");
    let request = result["pending"][0]["id"].as_str().unwrap().to_owned();
    let resolved = host
        .ok(
            "resolve",
            json!({"run": "r1", "request": request, "response": {"decision": "allow"}}),
        )
        .await;
    assert_eq!(resolved["request"], request.as_str());
    let error = host
        .err(
            "resolve",
            json!({"run": "r1", "request": request, "response": {"decision": "allow"}}),
        )
        .await;
    assert_eq!(error["code"], "already_resolved");
    let error = host
        .err(
            "resolve",
            json!({"run": "r1", "request": request, "response": {"decision": "deny"}}),
        )
        .await;
    assert_eq!(error["code"], "request_not_pending");
    assert_eq!(error["data"]["state"], "resolved");
    let error = host
        .err(
            "resolve",
            json!({"run": "r1", "request": "req_none", "response": {"decision": "deny"}}),
        )
        .await;
    assert_eq!(error["code"], "not_found");

    // The tool ran; the next decide request carries the signal; finish.
    let second = host.next_request().await;
    assert_eq!(second["id"], "r1/1");
    assert_eq!(second["event"]["type"], "tool");
    assert_eq!(second["signals"][0]["input"], json!({"note": "be brief"}));
    host.decide(
        &second,
        json!({"step": 2}),
        json!({"type": "finish", "output": "done"}),
    )
    .await;
    let result = host.settle("r1").await;
    assert_eq!(result["status"], "completed");

    // The diff of the workspace is an artifact.
    let diff = &result["diffs"][0];
    let reference = diff["ref"]
        .as_str()
        .unwrap_or_else(|| panic!("a diff with an artifact: {result}"))
        .to_owned();
    let chunk = host
        .ok("artifact", json!({"run": "r1", "ref": reference}))
        .await;
    assert_eq!(chunk["eof"], true);
    assert!(chunk["content"].as_str().unwrap().contains("return text"));
    let partial = host
        .ok(
            "artifact",
            json!({"run": "r1", "ref": reference, "offset": 0, "limit": 4}),
        )
        .await;
    assert_eq!(partial["next"], 4);
    let error = host
        .err("artifact", json!({"run": "r1", "ref": "diff_none"}))
        .await;
    assert_eq!(error["code"], "not_found");
    assert_eq!(error["data"]["ref"], "diff_none");

    // Signals, resolve and resume of a final run.
    let error = host.err("signal", json!({"run": "r1", "input": {}})).await;
    assert_eq!(error["code"], "conflict");
    assert_eq!(error["data"]["reason"], "run_final");
    let snapshot = host.ok("resume", json!({"run": "r1"})).await;
    assert_eq!(snapshot["status"], "completed");

    // cancel: a second run is cancelled while its decide request is in flight; the host is
    // told to stop.
    host.ok("start", hosted("r2", json!({}))).await;
    let decide = host.next_request().await;
    assert_eq!(decide["id"], "r2/0");
    let snapshot = host
        .ok("cancel", json!({"run": "r2", "reason": "no longer needed"}))
        .await;
    assert_eq!(snapshot["status"], "cancelled");
    let cancel = host
        .notification_where(|message| message["op"] == "cancel")
        .await;
    assert_eq!(cancel["id"], "r2/0");
    // The late reply is discarded.
    host.decide(&decide, json!({}), json!({"type": "finish", "output": 1}))
        .await;
    let result = host.ok("result", json!({"run": "r2"})).await;
    assert_eq!(result["status"], "cancelled");
    host.close().await;
    host.assert_clean();
}
