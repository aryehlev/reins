//! A host that serves extensions badly (protocol sections 6.5, 8.12 and 10.7): replies twice,
//! replies of the wrong kind, decisions that do not validate, replies racing `cancel` on this and
//! on another connection, and recovery on a connection whose host lacks what the run needs.

mod support;

use std::sync::Arc;
use std::time::Duration;

use reins_core::store::{MemoryStore, Store};
use serde_json::{json, Value};
use support::wire::*;

fn tool(name: &str, idempotent: bool) -> Value {
    json!({
        "name": name,
        "description": "A test tool.",
        "input_schema": {"type": "object"},
        "effects": [],
        "idempotent": idempotent,
    })
}

/// `hello` with every capability, serving `ctl` and the tool `t` (not idempotent).
async fn hello_ctl_and_tool(wire: &mut Wire) {
    wire.hello(
        every_capability(),
        json!({"controllers": [{"name": "ctl"}], "tools": [tool("t", false)]}),
    )
    .await;
}

fn with_tool(run: &str) -> Value {
    hosted(run, json!({"tools": ["t"], "policy": {"default": "allow"}}))
}

/// The next decide request of `run`.
async fn decide_of(wire: &mut Wire, run: &str) -> Value {
    wire.take(|message| message["op"] == "decide" && message["run"] == run)
        .await
}

/// The next invoke request of `run`.
async fn invoke_of(wire: &mut Wire, run: &str) -> Value {
    wire.take(|message| {
        message["op"] == "invoke" && message["id"].as_str().unwrap_or("").starts_with(run)
    })
    .await
}

async fn settle(wire: &mut Wire, run: &str) -> Value {
    for _ in 0..200 {
        let result = wire.ok("result", json!({"run": run, "wait_ms": 100})).await;
        if result["status"] != "running" {
            return result;
        }
    }
    panic!("{run} did not settle");
}

async fn event_types(wire: &mut Wire, run: &str) -> Vec<String> {
    let page = wire
        .ok("events", json!({"run": run, "after": 0, "limit": 1000}))
        .await;
    page["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event["type"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn a_tool_reply_sent_twice_is_mismatched_and_the_tool_counts_once() {
    let mut wire = Wire::open(
        reins_runtime::RuntimeOptions::new(reins_runtime::Settings::default()),
        1 << 20,
    );
    hello_ctl_and_tool(&mut wire).await;
    wire.ok("start", with_tool("r1")).await;
    let decide = decide_of(&mut wire, "r1").await;
    wire.decide(&decide, json!({"type": "tool", "name": "t", "args": {}}))
        .await;
    let invoke = invoke_of(&mut wire, "r1").await;
    wire.send(&json!({"v": 1, "id": invoke["id"], "value": {"n": 1}}))
        .await;
    let next = decide_of(&mut wire, "r1").await;
    assert_eq!(next["event"]["value"], json!({"n": 1}));
    // The same reply again, while the next decide is in flight.
    wire.send(&json!({"v": 1, "id": invoke["id"], "value": {"n": 2}}))
        .await;
    let result = settle(&mut wire, "r1").await;
    assert_eq!(result["status"], "failed", "{result}");
    assert_eq!(result["error"]["data"]["cause"]["code"], "mismatched_reply");
    let cancel = wire
        .take(|message| message["op"] == "cancel" && message["id"] == next["id"])
        .await;
    assert_eq!(cancel["id"], next["id"]);
    let types = event_types(&mut wire, "r1").await;
    let completed = types
        .iter()
        .filter(|kind| *kind == "tool.completed")
        .count();
    assert_eq!(completed, 1, "{types:?}");
    wire.close().await;
}

#[tokio::test]
async fn replies_with_an_unpaired_surrogate_fail_only_their_request() {
    let mut wire = Wire::open(
        reins_runtime::RuntimeOptions::new(reins_runtime::Settings::default()),
        1 << 20,
    );
    hello_ctl_and_tool(&mut wire).await;
    wire.ok("start", with_tool("r1")).await;
    wire.ok("start", with_tool("r2")).await;
    // r1: the tool's value holds an unpaired surrogate escape. The call fails with
    // `invalid_message` at the string; the connection and the run go on.
    let decide = decide_of(&mut wire, "r1").await;
    wire.decide(&decide, json!({"type": "tool", "name": "t", "args": {}}))
        .await;
    let invoke = invoke_of(&mut wire, "r1").await;
    let id = invoke["id"].as_str().unwrap();
    wire.write(
        format!("{{\"v\":1,\"id\":\"{id}\",\"value\":{{\"name\":\"caf\\udce9\"}}}}\n").as_bytes(),
    )
    .await;
    let next = decide_of(&mut wire, "r1").await;
    let error = &next["event"]["error"];
    assert_eq!(error["code"], "tool_failed", "{next}");
    assert_eq!(error["data"]["cause"]["code"], "invalid_message", "{next}");
    assert_eq!(
        error["data"]["cause"]["data"]["path"], "/value/name",
        "{next}"
    );
    // A stream item of r2's call holds one: that call fails too, and its late value is dropped.
    let decide_two = decide_of(&mut wire, "r2").await;
    wire.decide(
        &decide_two,
        json!({"type": "tool", "name": "t", "args": {}}),
    )
    .await;
    let invoke = invoke_of(&mut wire, "r2").await;
    let id = invoke["id"].as_str().unwrap().to_owned();
    wire.write(
        format!("{{\"v\":1,\"id\":\"{id}\",\"delta\":{{\"text\":\"\\ud800\"}}}}\n").as_bytes(),
    )
    .await;
    let next_two = decide_of(&mut wire, "r2").await;
    let error = &next_two["event"]["error"];
    assert_eq!(error["code"], "tool_failed", "{next_two}");
    assert_eq!(
        error["data"]["cause"]["data"]["path"], "/delta/text",
        "{next_two}"
    );
    let cancel = wire
        .take(|message| message["op"] == "cancel" && message["id"] == id.as_str())
        .await;
    assert_eq!(cancel["id"], id.as_str());
    wire.send(&json!({"v": 1, "id": id, "value": {"late": true}}))
        .await;
    // A decide reply that holds one fails its run, and only its run.
    wire.write(
        format!(
            "{{\"v\":1,\"id\":{},\"state\":{{\"note\":\"\\udfff\"}},\"action\":{{\"type\":\"finish\"}}}}\n",
            next_two["id"]
        )
        .as_bytes(),
    )
    .await;
    let failed = settle(&mut wire, "r2").await;
    assert_eq!(failed["status"], "failed", "{failed}");
    assert_eq!(
        failed["error"]["data"]["cause"]["code"], "invalid_message",
        "{failed}"
    );
    assert_eq!(
        failed["error"]["data"]["cause"]["data"]["path"], "/state/note",
        "{failed}"
    );
    wire.decide(&next, json!({"type": "finish", "output": "went on"}))
        .await;
    assert_eq!(settle(&mut wire, "r1").await["output"], "went on");
    let types = event_types(&mut wire, "r1").await;
    assert!(types.iter().any(|kind| kind == "tool.failed"), "{types:?}");
    wire.close().await;
}

#[tokio::test]
async fn replies_of_the_wrong_kind_or_form_fail_only_their_request() {
    let mut wire = Wire::open(
        reins_runtime::RuntimeOptions::new(reins_runtime::Settings::default()),
        1 << 20,
    );
    hello_ctl_and_tool(&mut wire).await;
    // An invoke answered with a decide's reply: the tool call fails, the run goes on.
    wire.ok("start", with_tool("r1")).await;
    let decide = decide_of(&mut wire, "r1").await;
    wire.decide(&decide, json!({"type": "tool", "name": "t", "args": {}}))
        .await;
    let invoke = invoke_of(&mut wire, "r1").await;
    wire.send(&json!({"v": 1, "id": invoke["id"], "state": {}, "action": {"type": "finish"}}))
        .await;
    let next = decide_of(&mut wire, "r1").await;
    let error = &next["event"]["error"];
    assert_eq!(error["code"], "tool_failed", "{next}");
    assert_eq!(error["data"]["cause"]["code"], "invalid_message", "{next}");
    wire.decide(&next, json!({"type": "finish", "output": "went on"}))
        .await;
    assert_eq!(settle(&mut wire, "r1").await["output"], "went on");

    // Decisions that do not validate fail their run with the cause, and only their run.
    let cases = [
        (
            "state_not_object",
            json!({"state": 5, "action": {"type": "finish"}}),
        ),
        (
            "args_not_object",
            json!({"state": {}, "action": {"type": "tool", "name": "t", "args": [1]}}),
        ),
        ("invoke_reply", json!({"value": {"type": "finish"}})),
        ("empty", json!({})),
        (
            "unknown_member",
            json!({"state": {}, "action": {"type": "finish"}, "extra": true}),
        ),
        (
            "nested_unknown",
            json!({"state": {}, "action": {"type": "finish", "extra": true}}),
        ),
    ];
    for (run, _) in &cases {
        wire.ok("start", with_tool(run)).await;
    }
    wire.ok("start", with_tool("bystander")).await;
    let bystander = decide_of(&mut wire, "bystander").await;
    for (run, reply) in &cases {
        let decide = decide_of(&mut wire, run).await;
        let mut reply = reply.clone();
        reply["v"] = json!(1);
        reply["id"] = decide["id"].clone();
        wire.send(&reply).await;
        let result = settle(&mut wire, run).await;
        assert_eq!(result["status"], "failed", "{run}: {result}");
        assert_eq!(
            result["error"]["code"], "controller_failed",
            "{run}: {result}"
        );
        assert_eq!(
            result["error"]["data"]["cause"]["code"], "invalid_message",
            "{run}: {result}"
        );
    }
    wire.decide(&bystander, json!({"type": "finish", "output": "unharmed"}))
        .await;
    assert_eq!(settle(&mut wire, "bystander").await["output"], "unharmed");
    wire.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replies_racing_cancel_never_change_a_cancelled_run_or_harm_another() {
    let mut wire = Wire::open(
        reins_runtime::RuntimeOptions::new(reins_runtime::Settings::default()),
        1 << 20,
    );
    hello_ctl_and_tool(&mut wire).await;
    // A run whose decide stays in flight throughout: a mismatched reply would reject it.
    wire.ok("start", with_tool("watch")).await;
    let watch = decide_of(&mut wire, "watch").await;

    for round in 0..24 {
        let run = format!("race{round}");
        wire.ok("start", with_tool(&run)).await;
        let decide = decide_of(&mut wire, &run).await;
        // Half the rounds race a decide reply, half a tool reply; the order alternates.
        let reply = if round % 4 < 2 {
            json!({"v": 1, "id": decide["id"], "state": {}, "action": {"type": "finish", "output": round}})
        } else {
            wire.decide(&decide, json!({"type": "tool", "name": "t", "args": {}}))
                .await;
            let invoke = invoke_of(&mut wire, &run).await;
            json!({"v": 1, "id": invoke["id"], "value": {"round": round}})
        };
        let cancel =
            json!({"v": 1, "id": format!("cancel{round}"), "op": "cancel", "params": {"run": run}});
        let (first, second) = if round % 2 == 0 {
            (reply.clone(), cancel)
        } else {
            (cancel, reply.clone())
        };
        wire.write(format!("{first}\n{second}\n").as_bytes()).await;
        let answer = wire.reply(&format!("cancel{round}")).await;
        let status = answer["result"]["status"].clone();
        assert!(
            status == "cancelled" || status == "completed",
            "{run}: {answer}"
        );
        let result = settle(&mut wire, &run).await;
        assert_eq!(result["status"], status, "{run}: the status changed");
        let types = event_types(&mut wire, &run).await;
        let last = types.last().unwrap().as_str();
        assert!(
            last == "run.cancelled" || last == "run.completed",
            "{types:?}"
        );
        assert_eq!(
            types
                .iter()
                .filter(|kind| kind.starts_with("run.") && *kind != "run.started")
                .count(),
            1,
            "{run}: {types:?}"
        );
        wire.stash
            .retain(|message| message["op"] != "cancel" && message["op"] != "decide");
    }
    // A reply that arrives after the cancel was accepted is late: it changes nothing. (A reply
    // that arrived first closed its request, whatever the run's status became; sending it again
    // would be a second reply, which section 10.7 calls mismatched.)
    wire.ok("start", with_tool("late")).await;
    let decide = decide_of(&mut wire, "late").await;
    wire.ok("cancel", json!({"run": "late"})).await;
    wire.decide(&decide, json!({"type": "finish", "output": "late"}))
        .await;
    let result = settle(&mut wire, "late").await;
    assert_eq!(result["status"], "cancelled", "{result}");
    // Nothing was mismatched: the watched decide is still in flight and is answered normally.
    wire.decide(&watch, json!({"type": "finish", "output": "watched"}))
        .await;
    let result = settle(&mut wire, "watch").await;
    assert_eq!(result["output"], "watched", "{result}");
    wire.close().await;
}

#[tokio::test]
async fn a_cancel_from_another_connection_closes_the_request_and_the_late_reply_changes_nothing() {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let mut serving = Wire::with_store(&store);
    hello_ctl_and_tool(&mut serving).await;
    serving.ok("start", with_tool("r1")).await;
    serving.ok("start", with_tool("r2")).await;
    let decide = decide_of(&mut serving, "r1").await;
    let other = decide_of(&mut serving, "r2").await;

    let mut canceller = Wire::with_store(&store);
    canceller.hello(every_capability(), json!({})).await;
    let snapshot = canceller
        .ok("cancel", json!({"run": "r1", "reason": "from elsewhere"}))
        .await;
    assert_eq!(snapshot["status"], "cancelled");

    // The serving connection learns of it and tells its host to stop.
    let cancel = tokio::time::timeout(
        Duration::from_secs(20),
        serving.take(|message| message["op"] == "cancel" && message["id"] == decide["id"]),
    )
    .await
    .expect("a cancel notification for the closed decide");
    assert_eq!(cancel["id"], decide["id"]);
    serving
        .decide(&decide, json!({"type": "finish", "output": "too late"}))
        .await;
    serving
        .decide(&other, json!({"type": "finish", "output": "fine"}))
        .await;
    assert_eq!(settle(&mut serving, "r2").await["output"], "fine");
    let result = settle(&mut serving, "r1").await;
    assert_eq!(result["status"], "cancelled", "{result}");
    assert!(result.get("output").is_none(), "{result}");
    canceller.close().await;
    serving.close().await;
}

#[tokio::test]
async fn a_host_without_the_controller_cannot_recover_a_run_but_can_cancel_it() {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let mut first = Wire::with_store(&store);
    first
        .hello(
            every_capability(),
            json!({"controllers": [{"name": "ctl"}], "tools": [tool("t", true)]}),
        )
        .await;
    let config = json!({"tools": ["t"], "policy": {"default": "deny", "rules": [{"tool": "t", "decision": "defer"}]}});
    first.ok("start", hosted("r1", config)).await;
    let decide = decide_of(&mut first, "r1").await;
    first
        .decide(&decide, json!({"type": "tool", "name": "t", "args": {}}))
        .await;
    let pending = loop {
        let result = first
            .ok("result", json!({"run": "r1", "wait_ms": 200}))
            .await;
        if result["status"] == "awaiting_approval" {
            break result["pending"][0]["id"].clone();
        }
    };
    first.close().await;

    // A host that serves the tool but not the controller.
    let mut second = Wire::with_store(&store);
    second
        .hello(every_capability(), json!({"tools": [tool("t", true)]}))
        .await;
    let resolve = json!({"run": "r1", "request": pending, "response": {"decision": "allow"}});
    let error = second.err("resolve", resolve.clone()).await;
    assert_eq!(error["code"], "internal", "{error}");
    let error = second.err("signal", json!({"run": "r1", "input": 1})).await;
    assert_eq!(error["code"], "internal", "{error}");
    // Nothing changed: the request is still pending and nothing was invoked.
    let result = second.ok("result", json!({"run": "r1"})).await;
    assert_eq!(result["status"], "awaiting_approval");
    assert_eq!(result["pending"][0]["id"], pending);
    let types = event_types(&mut second, "r1").await;
    assert!(
        !types.iter().any(|kind| kind.starts_with("tool.")),
        "{types:?}"
    );
    assert!(
        !types.iter().any(|kind| kind == "approval.resolved"),
        "{types:?}"
    );
    // Cancelling needs no controller; afterwards the request is invalidated.
    assert_eq!(
        second.ok("cancel", json!({"run": "r1"})).await["status"],
        "cancelled"
    );
    let error = second.err("resolve", resolve).await;
    assert_eq!(error["code"], "request_not_pending", "{error}");
    assert_eq!(error["data"]["state"], "invalidated");
    let rest = second.close().await;
    assert!(
        rest.iter().all(|message| message["op"] != "invoke"),
        "{rest:?}"
    );
}
