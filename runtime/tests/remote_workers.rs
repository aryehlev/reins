//! Remote workers over HTTP (protocol section 11.6): announcements, leases, their expiry,
//! renewal, cancellation and deadlines, duplicate, late and mismatched replies, competing
//! workers, crashes of a worker and of the runtime, and runs that mix a process worker served
//! over a pipe with a remote one.

mod support;

use std::sync::Arc;
use std::time::{Duration, Instant};

use reins_core::store::{MemoryStore, Store};
use reins_runtime::{RuntimeOptions, Settings};
use serde_json::{json, Value};
use support::http::*;

/// `remote_run` with `change` applied to its configuration.
fn run_with(run: &str, defer: bool, change: impl FnOnce(&mut Value)) -> Value {
    let mut params = remote_run(run, defer);
    change(&mut params["config"]);
    params
}

/// Start `params`, which must succeed.
async fn start(server: &Server, params: Value) {
    let started = server.post("/v1/runs", params).await;
    assert_eq!(started.status, 200, "{:?}", started.json());
}

/// The lease ID of a granted lease.
fn id_of(lease: &Value) -> String {
    lease["lease"].as_str().unwrap().to_owned()
}

/// Answer the decide request of `lease` with `action`.
async fn answer(server: &Server, lease: &Value, action: Value) -> Reply {
    server
        .on_lease(
            &id_of(lease),
            "reply",
            Some(decision(&lease["request"], action)),
        )
        .await
}

/// Lease the decide request of a fresh run and answer it with a call of `tool`; return the
/// lease of the call.
async fn leased_call(server: &Server, tool: &str) -> Value {
    let decide = server.leased().await;
    assert_eq!(decide["request"]["op"], "decide", "{decide}");
    let reply = answer(
        server,
        &decide,
        json!({"type": "tool", "name": tool, "args": {"suite": "unit"}}),
    )
    .await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    let call = server.leased().await;
    assert_eq!(call["request"]["op"], "invoke", "{call}");
    assert_eq!(call["request"]["capability"], format!("tool:{tool}"));
    call
}

/// `(status, code, data.reason)` of a reply.
fn outcome(reply: &Reply) -> (u16, String, Value) {
    if reply.status == 200 {
        return (200, String::new(), Value::Null);
    }
    (reply.status, reply.code(), reply.data()["reason"].clone())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_expired_lease_goes_back_to_the_front_and_its_late_reply_changes_nothing() {
    // A lease expires 1 s after it was granted; it is remembered 1 s longer.
    let server = Server::with(json!({"lease_ms": 1000}), json!({})).await;
    server.announce(worker_provides()).await;
    start(&server, remote_run("r1", false)).await;

    let first = server.leased().await;
    assert_eq!(first["expires_in_ms"], 1000);
    assert_eq!(first["request"]["id"], "r1/0");
    tokio::time::sleep(Duration::from_millis(1300)).await;
    let lease = id_of(&first);
    let renewed = server.on_lease(&lease, "renew", None).await;
    assert_eq!(
        outcome(&renewed),
        (410, "lease_expired".into(), json!("expired"))
    );
    assert_eq!(renewed.data()["lease"], lease.as_str());
    let late = answer(&server, &first, json!({"type": "finish", "output": "late"})).await;
    assert_eq!(
        outcome(&late),
        (410, "lease_expired".into(), json!("expired"))
    );

    // The same request, with its ID, under a new lease: identical apart from `deadline_ms`, the
    // time that is left (sections 6.5 and 11.6, revision 1.4).
    let second = server.leased().await;
    let without_deadline = |lease: &Value| {
        let mut request = lease["request"].clone();
        let deadline_ms = request.as_object_mut().unwrap().remove("deadline_ms");
        (
            request,
            deadline_ms.and_then(|ms| ms.as_u64()).expect("deadline_ms"),
        )
    };
    let (first_request, first_ms) = without_deadline(&first);
    let (second_request, second_ms) = without_deadline(&second);
    assert_eq!(second_request, first_request);
    assert!(second_ms + 1000 <= first_ms, "{first_ms}, then {second_ms}");
    assert_ne!(id_of(&second), lease);
    let reply = answer(
        &server,
        &second,
        json!({"type": "finish", "output": "on time"}),
    )
    .await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    let duplicate = answer(
        &server,
        &second,
        json!({"type": "finish", "output": "again"}),
    )
    .await;
    assert_eq!(
        outcome(&duplicate),
        (410, "lease_expired".into(), json!("answered"))
    );
    let result = server.settle("r1").await;
    assert_eq!(result["output"], "on time", "{result}");
    let decided = server
        .events("r1")
        .await
        .iter()
        .filter(|event| event["type"] == "step.decided")
        .count();
    assert_eq!(decided, 1, "only the reply on time was taken");

    // Once forgotten, an old lease is unknown.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let forgotten = answer(
        &server,
        &first,
        json!({"type": "finish", "output": "later"}),
    )
    .await;
    assert_eq!(
        outcome(&forgotten),
        (410, "lease_expired".into(), json!("unknown"))
    );
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn renewals_keep_a_lease_and_tell_the_worker_of_a_cancellation() {
    let server = Server::with(json!({"lease_ms": 400}), json!({})).await;
    server.announce(worker_provides()).await;
    start(&server, remote_run("r1", false)).await;
    let decide = server.leased().await;
    let lease = id_of(&decide);
    for _ in 0..5 {
        tokio::time::sleep(Duration::from_millis(200)).await;
        let renewed = server.on_lease(&lease, "renew", Some(json!({}))).await;
        assert_eq!(renewed.status, 200, "{:?}", renewed.json());
        assert_eq!(renewed.json(), json!({"expires_in_ms": 400}));
    }
    let extra = server
        .on_lease(&lease, "renew", Some(json!({"more": 1})))
        .await;
    assert_eq!(extra.code(), "invalid_message", "{:?}", extra.json());
    let reply = answer(
        &server,
        &decide,
        json!({"type": "tool", "name": "ci.run", "args": {}}),
    )
    .await;
    assert_eq!(
        reply.status, 200,
        "a renewed lease outlives its first expiry"
    );

    // The run is cancelled while its tool call is leased: every step says so.
    let call = server.leased().await;
    let cancelled = server
        .post("/v1/runs/r1/cancel", json!({"reason": "withdrawn"}))
        .await;
    assert_eq!(cancelled.status, 200, "{:?}", cancelled.json());
    let lease = id_of(&call);
    let mut closed = None;
    for _ in 0..50 {
        let renewed = server.on_lease(&lease, "renew", None).await;
        if renewed.status != 200 {
            closed = Some(renewed);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let closed = closed.expect("the lease is closed");
    assert_eq!((closed.status, closed.code()), (409, "cancelled".into()));
    assert_eq!(closed.data()["lease"], lease.as_str());
    let delta = server
        .on_lease(
            &lease,
            "delta",
            Some(json!({"v": 1, "id": call["request"]["id"], "delta": {}})),
        )
        .await;
    assert_eq!(delta.code(), "cancelled");
    let reply = server
        .on_lease(
            &lease,
            "reply",
            Some(json!({"v": 1, "id": call["request"]["id"], "value": 1})),
        )
        .await;
    assert_eq!(reply.code(), "cancelled");
    assert_eq!(server.settle("r1").await["status"], "cancelled");
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn deadlines_close_leases_and_a_renewal_does_not_extend_them() {
    let server = Server::with(json!({"lease_ms": 60000}), json!({})).await;
    server.announce(worker_provides()).await;

    // A tool call: its lease states what is left of its deadline.
    start(
        &server,
        run_with("r1", false, |config| {
            config["deadlines"] = json!({"tool_ms": 600});
        }),
    )
    .await;
    let call = leased_call(&server, "ci.run").await;
    let left = call["request"]["deadline_ms"].as_u64().unwrap();
    assert!((1..=600).contains(&left), "{call}");
    let lease = id_of(&call);
    let begun = Instant::now();
    let mut closed = None;
    while begun.elapsed() < Duration::from_secs(10) {
        let renewed = server.on_lease(&lease, "renew", None).await;
        if renewed.status != 200 {
            closed = Some(renewed);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let closed = closed.expect("the deadline closes the lease");
    assert_eq!(closed.status, 504, "{:?}", closed.json());
    assert_eq!(closed.code(), "deadline_exceeded");
    assert_eq!(closed.data()["lease"], lease.as_str());
    assert_eq!(closed.data()["deadline_ms"], 600);
    let failed = server.wait_event("r1", "tool.failed").await;
    assert_eq!(failed["error"]["code"], "deadline_exceeded", "{failed}");

    // A decide request.
    start(
        &server,
        run_with("r2", false, |config| {
            config["deadlines"] = json!({"decide_ms": 500});
        }),
    )
    .await;
    // The first decision of r1 after the failed call is queued first; skip it.
    let mut decide = server.leased().await;
    while decide["request"]["run"] != "r2" {
        decide = server.leased().await;
    }
    tokio::time::sleep(Duration::from_millis(800)).await;
    let late = answer(
        &server,
        &decide,
        json!({"type": "finish", "output": "late"}),
    )
    .await;
    assert_eq!(late.status, 504, "{:?}", late.json());
    assert_eq!(late.code(), "deadline_exceeded");
    let result = server.settle("r2").await;
    assert_eq!(result["status"], "failed", "{result}");
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_that_crashes_mid_lease_gets_idempotent_calls_again_and_others_fail_unknown() {
    let server = Server::with(json!({"lease_ms": 300}), json!({})).await;
    server.announce(worker_provides()).await;

    // An idempotent tool: the call comes back with its ID.
    start(&server, remote_run("r1", false)).await;
    let call = leased_call(&server, "ci.run").await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let again = server.leased().await;
    assert_eq!(
        again["request"]["id"], call["request"]["id"],
        "the same call, the same ID"
    );
    assert_eq!(again["request"]["args"], call["request"]["args"]);
    assert!(
        again["request"]["deadline_ms"].as_u64() < call["request"]["deadline_ms"].as_u64(),
        "its deadline keeps running"
    );
    let reply = server
        .on_lease(
            &id_of(&again),
            "reply",
            Some(json!({"v": 1, "id": again["request"]["id"], "value": {"passed": true}})),
        )
        .await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    let next = server.leased().await;
    assert_eq!(next["request"]["event"]["type"], "tool", "{next}");
    assert_eq!(
        next["request"]["event"]["value"],
        json!({"passed": true}),
        "{next}"
    );
    answer(&server, &next, json!({"type": "finish", "output": "done"})).await;

    // A tool that is not idempotent: the call's outcome is unknown, and the worker's late
    // reply changes nothing.
    start(&server, remote_run("r2", false)).await;
    let call = leased_call(&server, "ci.deploy").await;
    let failed = server.wait_event("r2", "tool.failed").await;
    assert_eq!(failed["error"]["code"], "unknown_outcome", "{failed}");
    let late = server
        .on_lease(
            &id_of(&call),
            "reply",
            Some(json!({"v": 1, "id": call["request"]["id"], "value": "deployed"})),
        )
        .await;
    assert_eq!(
        outcome(&late),
        (410, "lease_expired".into(), json!("expired"))
    );
    let next = server.leased().await;
    assert_eq!(next["request"]["run"], "r2");
    assert_eq!(
        next["request"]["event"]["error"]["code"], "unknown_outcome",
        "{next}"
    );
    answer(
        &server,
        &next,
        json!({"type": "fail", "error": {"code": "tool_failed", "message": "unknown"}}),
    )
    .await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_leased_invoke_carries_the_call_id_of_the_events_and_its_lease_keeps_runs_apart() {
    // Two runs each call the same tool: call IDs are unique within a run only, so both leased
    // requests have the same `id`, which is the `call` of their run's events (section 7.3).
    // Each reply goes to its own lease and reaches its own run.
    let server = Server::start().await;
    server.announce(worker_provides()).await;
    start(&server, remote_run("r1", false)).await;
    let first = leased_call(&server, "ci.run").await;
    start(&server, remote_run("r2", false)).await;
    let second = leased_call(&server, "ci.run").await;
    assert_eq!(first["request"]["run"], "r1");
    assert_eq!(second["request"]["run"], "r2");
    let id = first["request"]["id"].as_str().unwrap().to_owned();
    assert_eq!(second["request"]["id"], id.as_str(), "{second}");
    assert!(!id.contains('/'), "the bare call ID, without the run: {id}");

    // Answered in the other order, with a value of each run's own.
    for (lease, run) in [(&second, "r2"), (&first, "r1")] {
        let reply = server
            .on_lease(
                &id_of(lease),
                "reply",
                Some(
                    json!({"v": 1, "id": lease["request"]["id"], "value": {"passed": run == "r1"}}),
                ),
            )
            .await;
        assert_eq!(reply.status, 200, "{:?}", reply.json());
    }
    // The next decides of both runs follow, in either order: each run's driver forms its own
    // once it has stored the result, so which is queued first is a race.
    let mut runs = Vec::new();
    for _ in 0..2 {
        let next = server.leased().await;
        let run = next["request"]["run"].as_str().unwrap().to_owned();
        assert!(!runs.contains(&run), "{next}");
        runs.push(run.clone());
        let run = run.as_str();
        assert_eq!(
            next["request"]["event"]["value"],
            json!({"passed": run == "r1"}),
            "each run receives the value of its own lease: {next}"
        );
        answer(&server, &next, json!({"type": "finish", "output": run})).await;
    }
    for run in ["r1", "r2"] {
        assert_eq!(server.settle(run).await["output"], run);
        let started = server.wait_event(run, "tool.started").await;
        assert_eq!(started["call"], id.as_str(), "{started}");
        let completed = server.wait_event(run, "tool.completed").await;
        assert_eq!(completed["call"], id.as_str(), "{completed}");
    }
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn path_args_give_a_remote_tool_the_paths_policy_and_approvals_are_bound_to() {
    // A worker tool names the paths of a call with `path_args` (section 5.2): `paths` rules
    // match it, its approval requests carry the paths, and a path outside the workspace fails
    // the call before anyone is asked.
    let server = Server::start().await;
    let mut provides = worker_provides();
    provides["tools"].as_array_mut().unwrap().push(json!({
        "name": "docs.edit", "description": "Edit documents.",
        "input_schema": {"type": "object"}, "effects": ["net"], "idempotent": true,
        "path_args": ["/path", "/also"]
    }));
    server.announce(provides).await;
    start(
        &server,
        run_with("r1", false, |config| {
            config["tools"] = json!(["docs.edit"]);
            config["policy"] = json!({"default": "deny", "rules": [
                {"tool": "docs.edit", "paths": ["docs/**"], "decision": "allow"},
                {"tool": "docs.edit", "decision": "defer"}
            ]});
        }),
    )
    .await;

    // Every path under docs/: the `paths` rule allows the call.
    let decide = server.leased().await;
    let args = json!({"path": "docs/a.md", "also": ["docs/b.md", "docs/a.md"]});
    answer(
        &server,
        &decide,
        json!({"type": "tool", "name": "docs.edit", "args": args}),
    )
    .await;
    let call = server.leased().await;
    assert_eq!(call["request"]["capability"], "tool:docs.edit", "{call}");
    let reply = server
        .on_lease(
            &id_of(&call),
            "reply",
            Some(json!({"v": 1, "id": call["request"]["id"], "value": {"ok": true}})),
        )
        .await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());

    // A path outside docs/: the rule does not match, and the approval is bound to the paths.
    let decide = server.leased().await;
    assert_eq!(
        decide["request"]["event"]["value"],
        json!({"ok": true}),
        "{decide}"
    );
    let args = json!({"path": "docs/c.md", "also": ["src/main.rs"]});
    answer(
        &server,
        &decide,
        json!({"type": "tool", "name": "docs.edit", "args": args}),
    )
    .await;
    let approval = server.wait_event("r1", "approval.requested").await;
    assert_eq!(
        approval["paths"],
        json!(["docs/c.md", "src/main.rs"]),
        "{approval}"
    );
    let denied = server
        .post(
            &format!(
                "/v1/runs/r1/requests/{}/resolve",
                approval["id"].as_str().unwrap()
            ),
            json!({"response": {"decision": "deny"}}),
        )
        .await;
    assert_eq!(denied.status, 200, "{:?}", denied.json());

    // A path that leaves the workspace: the call fails validation and policy is not asked.
    let decide = server.leased().await;
    assert_eq!(
        decide["request"]["event"]["error"]["code"], "denied",
        "{decide}"
    );
    let args = json!({"path": "docs/../../etc/passwd"});
    answer(
        &server,
        &decide,
        json!({"type": "tool", "name": "docs.edit", "args": args}),
    )
    .await;
    let decide = server.leased().await;
    let error = &decide["request"]["event"]["error"];
    assert_eq!(error["code"], "validation_failed", "{decide}");
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("outside its workspace"),
        "{error}"
    );
    answer(
        &server,
        &decide,
        json!({"type": "finish", "output": "done"}),
    )
    .await;
    assert_eq!(server.settle("r1").await["output"], "done");
    let requested = server
        .events("r1")
        .await
        .into_iter()
        .filter(|event| event["type"] == "approval.requested")
        .count();
    assert_eq!(requested, 1, "only the call outside docs/ was deferred");
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn competing_workers_each_get_a_different_request_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let other_token = fake_token("other-worker");
    let other_file = dir.path().join("other.token");
    std::fs::write(&other_file, &other_token).unwrap();
    let server = Arc::new(
        Server::with(
            json!({"principals": {"second": {"tokens": [{"file": other_file}], "workers": [WORKER]}}}),
            json!({}),
        )
        .await,
    );
    server.announce(worker_provides()).await;
    let other_auth = format!("Bearer {other_token}");

    // Two workers wait; one run arrives: one of them leases it, the other gets nothing.
    let first = {
        let server = server.clone();
        tokio::spawn(async move { server.lease(3000).await })
    };
    let second = {
        let address = server.address;
        let auth = other_auth.clone();
        tokio::spawn(async move {
            let body = json!({"wait_ms": 3000}).to_string();
            send(
                address,
                "POST",
                &format!("/v1/workers/{WORKER}/lease"),
                &[
                    ("Authorization", &auth),
                    ("Content-Type", "application/json"),
                ],
                Some(body.as_bytes()),
            )
            .await
        })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    start(&server, remote_run("r1", false)).await;
    let (first, second) = (first.await.unwrap(), second.await.unwrap());
    let mut statuses = [first.status, second.status];
    statuses.sort_unstable();
    assert_eq!(statuses, [200, 204]);
    let winner = if first.status == 200 { first } else { second };
    let lease = winner.json();
    assert_eq!(lease["request"]["id"], "r1/0");
    answer(&server, &lease, json!({"type": "finish", "output": 1})).await;

    // Requests are leased first in, first out.
    for run in ["r2", "r3", "r4"] {
        start(&server, remote_run(run, false)).await;
    }
    for run in ["r2", "r3", "r4"] {
        let lease = server.leased().await;
        assert_eq!(lease["request"]["run"], run);
        answer(&server, &lease, json!({"type": "finish", "output": 1})).await;
    }
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mismatched_and_malformed_steps_have_no_effect_and_a_rejected_reply_answers_the_lease() {
    let server = Server::with(
        json!({"principals": {"runner": {"workers": [WORKER, "gpu-box"]}}}),
        json!({}),
    )
    .await;
    // Nothing can be leased before an announcement.
    let early = server.lease(0).await;
    assert_eq!(
        outcome(&early),
        (409, "conflict".into(), json!("hello_required"))
    );
    let mut doubled = worker_provides();
    doubled["tools"][1]["name"] = json!("ci.run");
    let refused = server
        .worker_post(
            &format!("/v1/workers/{WORKER}/hello"),
            Some(
                json!({"protocol": {"min": 1, "max": 1}, "worker": {"name": "w", "version": "1"},
                "capabilities": ["finish"], "provides": doubled}),
            ),
        )
        .await;
    assert_eq!(
        refused.data()["path"],
        "/provides/tools/1/name",
        "{:?}",
        refused.json()
    );
    server.announce(worker_provides()).await;
    start(&server, remote_run("r1", false)).await;
    let decide = server.leased().await;
    let lease = id_of(&decide);
    let id = decide["request"]["id"].clone();
    let auth = server.worker_auth();
    let target = format!("/v1/workers/{WORKER}/leases/{lease}/reply");

    let mismatched = server
        .on_lease(
            &lease,
            "reply",
            Some(json!({"v": 1, "id": "r1/9", "state": {}, "action": {"type": "finish"}})),
        )
        .await;
    assert_eq!(
        (mismatched.status, mismatched.code()),
        (409, "mismatched_reply".into())
    );
    assert_eq!(mismatched.data()["lease"], lease.as_str());
    let delta = server
        .on_lease(
            &lease,
            "delta",
            Some(json!({"v": 1, "id": id, "delta": {}})),
        )
        .await;
    assert_eq!(
        (delta.code(), delta.data()["path"].clone()),
        ("invalid_message".into(), json!(""))
    );
    let no_id = server
        .on_lease(
            &lease,
            "reply",
            Some(json!({"v": 1, "state": {}, "action": {"type": "finish"}})),
        )
        .await;
    assert_eq!(no_id.code(), "invalid_message");
    let numeric = server
        .on_lease(
            &lease,
            "reply",
            Some(json!({"v": 1, "id": 7, "state": {}, "action": {"type": "finish"}})),
        )
        .await;
    assert_eq!(numeric.code(), "invalid_message");
    for (headers, body, reason) in [
        (
            vec![("Content-Type", "application/json")],
            &b"{\"v\":1,\"id\":\"r1/0\","[..],
            "not_json",
        ),
        (
            vec![("Content-Type", "text/plain")],
            &b"{}"[..],
            "content_type",
        ),
    ] {
        let mut all = vec![("Authorization", auth.as_str())];
        all.extend(headers);
        let reply = send(server.address, "POST", &target, &all, Some(body)).await;
        reply.assert_protocol();
        assert_eq!(reply.data()["reason"], reason, "{:?}", reply.json());
    }
    let elsewhere = server
        .worker_post(
            &format!("/v1/workers/gpu-box/leases/{lease}/reply"),
            Some(decision(&decide["request"], json!({"type": "finish"}))),
        )
        .await;
    assert_eq!(
        outcome(&elsewhere),
        (410, "lease_expired".into(), json!("unknown"))
    );
    let unknown = server
        .on_lease("lease_unknown0000000000000000", "renew", None)
        .await;
    assert_eq!(
        outcome(&unknown),
        (410, "lease_expired".into(), json!("unknown"))
    );
    let bad = server.on_lease("%ZZ", "renew", None).await;
    assert_eq!(bad.data()["path"], "/lease");
    let bad_worker = server.worker_post("/v1/workers/%ZZ/lease", None).await;
    assert_eq!(bad_worker.data()["path"], "/worker");
    assert!(server
        .events("r1")
        .await
        .iter()
        .all(|event| event["type"] != "step.decided"));

    // The lease is still active: a reply the controller may not give fails the run and
    // answers the lease.
    let rejected = answer(&server, &decide, json!({"type": "spawn", "task": {}})).await;
    assert_eq!(rejected.status, 400, "{:?}", rejected.json());
    assert_eq!(rejected.code(), "unsupported_action");
    let again = answer(&server, &decide, json!({"type": "finish"})).await;
    assert_eq!(
        outcome(&again),
        (410, "lease_expired".into(), json!("answered"))
    );
    let result = server.settle("r1").await;
    assert_eq!(result["status"], "failed", "{result}");
    assert_eq!(result["error"]["code"], "controller_failed", "{result}");
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn deltas_reach_subscribers_tool_errors_fail_calls_and_models_are_served_too() {
    let server = Server::with(json!({"lease_ms": 600}), json!({})).await;
    server.announce(worker_provides()).await;
    start(
        &server,
        run_with("r1", false, |config| {
            config["models"] = json!({"coder": {"provider": "remote-model"}});
        }),
    )
    .await;
    let mut events = server.stream("/v1/runs/r1/events?after=0", &[]).await;
    let call = leased_call(&server, "ci.run").await;
    let lease = id_of(&call);
    let id = call["request"]["id"].clone();
    for step in 1..=2 {
        let delta = server
            .on_lease(
                &lease,
                "delta",
                Some(json!({"v": 1, "id": id, "delta": {"step": step}})),
            )
            .await;
        assert_eq!(delta.status, 200, "{:?}", delta.json());
        assert_eq!(delta.json(), json!({}));
        // Each is waited for: two that nobody has read yet are merged into one event.
        let progress = loop {
            let message = events.next(EXCHANGE).await.expect("a message");
            if message.event.as_deref() == Some("tool.progress") {
                assert_eq!(message.id, None, "an ephemeral event has no ID");
                break message.data.unwrap();
            }
        };
        assert_eq!(progress["delta"], json!({"step": step}), "{progress}");
    }
    let bad = server
        .on_lease(&lease, "delta", Some(json!({"v": 1, "id": id, "value": 1})))
        .await;
    assert_eq!(bad.code(), "invalid_message", "{:?}", bad.json());

    // A tool error fails the call (bad delta answered the lease; the run goes on).
    let next = server.leased().await;
    assert_eq!(next["request"]["event"]["type"], "tool", "{next}");
    assert!(next["request"]["event"]["error"].is_object(), "{next}");
    let reply = answer(
        &server,
        &next,
        json!({"type": "tool", "name": "ci.run", "args": {}}),
    )
    .await;
    assert_eq!(reply.status, 200);
    let call = server.leased().await;
    let reply = server
        .on_lease(
            &id_of(&call),
            "reply",
            Some(json!({"v": 1, "id": call["request"]["id"], "error": {"code": "tool_failed", "message": "the suite failed"}})),
        )
        .await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    let next = server.leased().await;
    assert_eq!(
        next["request"]["event"]["error"]["code"], "tool_failed",
        "{next}"
    );

    // A model call is leased like a tool call.
    answer(
        &server,
        &next,
        json!({"type": "model", "name": "coder", "args": {"messages": [{"role": "user", "content": "Hi"}]}}),
    )
    .await;
    let model = server.leased().await;
    assert_eq!(
        model["request"]["capability"], "model:remote-model",
        "{model}"
    );
    let reply = server
        .on_lease(
            &id_of(&model),
            "reply",
            Some(json!({"v": 1, "id": model["request"]["id"], "value": {"content": [{"type": "text", "text": "Hello"}], "stop": "end", "usage": {"input_tokens": 1, "output_tokens": 1}}})),
        )
        .await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    let next = server.leased().await;
    assert_eq!(next["request"]["event"]["type"], "model", "{next}");
    answer(&server, &next, json!({"type": "finish", "output": "ok"})).await;
    assert_eq!(server.settle("r1").await["status"], "completed");
    server.stop().await;
}

/// The deltas of the `model.delta` events `events` carries up to the next `model.completed`, each
/// with the number of deltas it stands for (`coalesced`, 1 when absent).
async fn deltas_until_completed(events: &mut EventStream) -> Vec<(Value, u64)> {
    let mut deltas = Vec::new();
    loop {
        let message = events.next(EXCHANGE).await.expect("a message");
        match message.event.as_deref() {
            Some("model.delta") => {
                let data = message.data.unwrap();
                let stands_for = data["coalesced"].as_u64().unwrap_or(1);
                deltas.push((data["delta"].clone(), stands_for));
            }
            Some("model.completed") => return deltas,
            _ => {}
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_deltas_of_a_canonical_model_call_are_chat_deltas_and_others_are_free() {
    // A model call whose args are a ChatRequest uses the canonical shapes: a delta that is not a
    // ChatDelta is dropped, never a model.delta (section 7.4). A call with other args streams
    // whatever its provider sends.
    let server = Server::start().await;
    server.announce(worker_provides()).await;
    start(
        &server,
        run_with("r1", false, |config| {
            config["models"] = json!({"coder": {"provider": "remote-model"}});
        }),
    )
    .await;
    let mut events = server.stream("/v1/runs/r1/events?after=0", &[]).await;
    let deltas_of = |args: Value| {
        let server = &server;
        async move {
            let decide = server.leased().await;
            answer(
                server,
                &decide,
                json!({"type": "model", "name": "coder", "args": args}),
            )
            .await;
            let model = server.leased().await;
            assert_eq!(model["request"]["capability"], "model:remote-model");
            let (lease, id) = (id_of(&model), model["request"]["id"].clone());
            for delta in [
                json!({"text": "ok"}),
                json!({"text": "no", "extra": 1}),
                json!({"step": 3}),
                json!({"text": "end"}),
            ] {
                let sent = server
                    .on_lease(
                        &lease,
                        "delta",
                        Some(json!({"v": 1, "id": id, "delta": delta})),
                    )
                    .await;
                assert_eq!(sent.status, 200, "{:?}", sent.json());
            }
            let reply = server
                .on_lease(
                    &lease,
                    "reply",
                    Some(json!({"v": 1, "id": id, "value": {"text": "done", "tool_calls": [], "stop": "end", "usage": {"input_tokens": 1, "output_tokens": 1}}})),
                )
                .await;
            assert_eq!(reply.status, 200, "{:?}", reply.json());
        }
    };
    // A stream that falls behind may get consecutive deltas of one call merged into one event
    // whose `coalesced` says how many it stands for; canonical deltas are merged by concatenating
    // their `text` (section 8.13). So the deltas are counted, not listed.
    deltas_of(json!({"messages": [{"role": "user", "content": "Hi"}]})).await;
    let canonical = deltas_until_completed(&mut events).await;
    assert!(
        canonical
            .iter()
            .all(|(delta, _)| delta.as_object().is_some_and(|delta| delta.len() == 1)),
        "only ChatDelta items reach the host: {canonical:?}"
    );
    let text: String = canonical
        .iter()
        .map(|(delta, _)| delta["text"].as_str().expect("text"))
        .collect();
    let count: u64 = canonical.iter().map(|(_, count)| count).sum();
    assert_eq!(
        (text.as_str(), count),
        ("okend", 2),
        "only ChatDelta items reach the host: {canonical:?}"
    );

    deltas_of(json!({"script": "free"})).await;
    let free = deltas_until_completed(&mut events).await;
    let count: u64 = free.iter().map(|(_, count)| count).sum();
    assert_eq!(
        count, 4,
        "a call with other args streams anything: {free:?}"
    );
    assert_eq!(
        free.last().map(|(delta, _)| delta.clone()),
        Some(json!({"text": "end"})),
        "{free:?}"
    );
    let next = server.leased().await;
    answer(&server, &next, json!({"type": "finish", "output": "ok"})).await;
    assert_eq!(server.settle("r1").await["status"], "completed");
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn leases_are_bounded_per_principal() {
    let server = Server::with(json!({"limits": {"leases_per_principal": 1}}), json!({})).await;
    server.announce(worker_provides()).await;
    start(&server, remote_run("r1", false)).await;
    start(&server, remote_run("r2", false)).await;
    let first = server.leased().await;
    let begun = Instant::now();
    let full = server.lease(5000).await;
    assert_eq!(full.status, 204);
    assert_eq!(full.header("retry-after"), Some("1"));
    assert!(begun.elapsed() < Duration::from_secs(3), "answered at once");
    answer(&server, &first, json!({"type": "finish", "output": 1})).await;
    let second = server.leased().await;
    assert_eq!(second["request"]["run"], "r2");
    // With nothing queued, `lease` without a wait answers 204 at once, without Retry-After.
    answer(&server, &second, json!({"type": "finish", "output": 1})).await;
    let empty = server.lease(0).await;
    assert_eq!((empty.status, empty.header("retry-after")), (204, None));
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn leases_do_not_survive_a_restart_of_the_runtime() {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let options = |store: Arc<dyn Store>| move |options: RuntimeOptions| options.with_store(store);
    let server = Server::with_options(
        json!({"lease_ms": 60000}),
        json!({}),
        options(store.clone()),
    )
    .await;
    server.announce(worker_provides()).await;
    // r1: a decide request is leased; r2: a call of an idempotent tool; r3: a call of a tool
    // that is not idempotent; r4: a call of a tool that is not idempotent, queued only.
    start(&server, remote_run("r1", false)).await;
    let decide = server.leased().await;
    start(&server, remote_run("r2", false)).await;
    let idempotent = leased_call(&server, "ci.run").await;
    start(&server, remote_run("r3", false)).await;
    let not_idempotent = leased_call(&server, "ci.deploy").await;
    start(&server, remote_run("r4", false)).await;
    let decide4 = server.leased().await;
    answer(
        &server,
        &decide4,
        json!({"type": "tool", "name": "ci.deploy", "args": {}}),
    )
    .await;
    server.wait_event("r4", "tool.started").await;
    server.stop().await;

    let restarted = Server::with_options(
        json!({"lease_ms": 60000}),
        json!({"recover": true}),
        options(store.clone()),
    )
    .await;
    let old = restarted.on_lease(&id_of(&decide), "renew", None).await;
    assert_eq!(
        outcome(&old),
        (410, "lease_expired".into(), json!("unknown"))
    );
    let early = restarted.lease(0).await;
    assert_eq!(
        outcome(&early),
        (409, "conflict".into(), json!("hello_required"))
    );
    restarted.announce(worker_provides()).await;

    let mut leased = Vec::new();
    for _ in 0..4 {
        leased.push(restarted.leased().await);
    }
    let by_run = |run: &str| {
        leased
            .iter()
            .find(|lease| lease["request"]["run"] == run)
            .unwrap_or_else(|| panic!("nothing of {run} in {leased:?}"))
            .clone()
    };
    // r1: the decide request again, with its ID.
    assert_eq!(by_run("r1")["request"]["id"], decide["request"]["id"]);
    // r2: the idempotent call runs again, with a new call ID.
    let again = by_run("r2");
    assert_eq!(again["request"]["op"], "invoke", "{again}");
    assert_ne!(again["request"]["id"], idempotent["request"]["id"]);
    // r3: the call whose Lease was sent reconciles as unknown; the controller is asked.
    let asked = by_run("r3");
    assert_eq!(asked["request"]["op"], "decide", "{asked}");
    assert_eq!(
        asked["request"]["event"]["error"]["code"], "unknown_outcome",
        "{asked}"
    );
    assert!(leased
        .iter()
        .all(|lease| lease["request"]["id"] != not_idempotent["request"]["id"]));
    // r4: the call that was only queued is queued again.
    let queued = by_run("r4");
    assert_eq!(queued["request"]["op"], "invoke", "{queued}");
    assert_eq!(queued["request"]["capability"], "tool:ci.deploy");
    restarted.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pipe_host_names_remote_workers_only_with_the_capability() {
    // Without HTTP, the capability is not offered.
    let host = support::Host::start();
    let hello = host
        .hello_with(json!(["finish", "remote_workers"]), Value::Null)
        .await;
    assert!(!hello["capabilities"]
        .as_array()
        .unwrap()
        .contains(&json!("remote_workers")));
    let error = host.err("start", remote_run("r1", false)).await;
    assert_eq!(error["code"], "unsupported_capability", "{error}");
    assert_eq!(error["data"]["capability"], "remote_workers");
    host.close().await;
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn a_run_mixes_a_process_worker_of_a_pipe_host_and_a_remote_worker() {
    // One runtime serves a pipe and HTTP; the pipe host starts a run whose controller is
    // remote and whose tools come from a process worker and the remote worker.
    let dir = tempfile::tempdir().unwrap();
    let host_token = fake_token("host");
    let worker_token = fake_token("worker");
    let settings = settings_json(
        dir.path(),
        &host_token,
        &worker_token,
        json!({"stdio": true}),
        json!({}),
    );
    let settings = Settings::from_json(&settings.to_string()).expect("valid settings");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let host = support::Host::with(RuntimeOptions::new(settings).with_http_listener(listener));
    let hello = host
        .hello_with(json!(["finish", "tool", "remote_workers"]), Value::Null)
        .await;
    assert!(
        hello["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("remote_workers")),
        "{hello}"
    );

    let worker_auth = format!("Bearer {worker_token}");
    let post = |target: String, body: Value| {
        let auth = worker_auth.clone();
        async move {
            let body = body.to_string();
            let reply = send(
                address,
                "POST",
                &target,
                &[
                    ("Authorization", &auth),
                    ("Content-Type", "application/json"),
                ],
                Some(body.as_bytes()),
            )
            .await;
            reply.assert_protocol();
            reply
        }
    };
    let announced = post(
        format!("/v1/workers/{WORKER}/hello"),
        json!({"protocol": {"min": 1, "max": 1}, "worker": {"name": "w", "version": "1"},
            "capabilities": ["tool", "finish"], "provides": worker_provides()}),
    )
    .await;
    assert_eq!(announced.status, 200, "{:?}", announced.json());

    let log = dir.path().join("worker.log");
    let tool_worker = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/workers/tool_worker.py")
        .to_str()
        .unwrap()
        .to_owned();
    let mut params = remote_run("mixed", false);
    params["config"]["workers"]["tw"] = json!({
        "command": ["python3", "-I", tool_worker],
        "env": {"WORKER_LOG": log.to_str().unwrap()},
    });
    params["config"]["tools"] = json!(["ci.run", "pid"]);
    params["config"]["policy"] = json!({"default": "allow"});
    let started = host.ok("start", params).await;
    assert_eq!(started["run"], "mixed");

    let lease = |wait: u64| {
        post(
            format!("/v1/workers/{WORKER}/lease"),
            json!({"wait_ms": wait}),
        )
    };
    let leased = lease(10000).await.json();
    let reply = post(
        format!("/v1/workers/{WORKER}/leases/{}/reply", id_of(&leased)),
        decision(
            &leased["request"],
            json!({"type": "tool", "name": "pid", "args": {}}),
        ),
    )
    .await;
    assert_eq!(reply.status, 200);
    // The process worker answers `pid`; the remote controller sees its value.
    let leased = lease(20000).await.json();
    assert_eq!(leased["request"]["event"]["type"], "tool", "{leased}");
    let pid = leased["request"]["event"]["value"].clone();
    assert!(pid.is_u64() || pid["pid"].is_u64(), "{leased}");
    post(
        format!("/v1/workers/{WORKER}/leases/{}/reply", id_of(&leased)),
        decision(
            &leased["request"],
            json!({"type": "tool", "name": "ci.run", "args": {}}),
        ),
    )
    .await;
    let call = lease(10000).await.json();
    assert_eq!(call["request"]["capability"], "tool:ci.run", "{call}");
    post(
        format!("/v1/workers/{WORKER}/leases/{}/reply", id_of(&call)),
        json!({"v": 1, "id": call["request"]["id"], "value": "green"}),
    )
    .await;
    let leased = lease(10000).await.json();
    post(
        format!("/v1/workers/{WORKER}/leases/{}/reply", id_of(&leased)),
        decision(
            &leased["request"],
            json!({"type": "finish", "output": "mixed"}),
        ),
    )
    .await;
    let result = host.settle("mixed").await;
    assert_eq!(result["status"], "completed", "{result}");
    assert_eq!(result["output"], "mixed");
    host.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_shutdown_ends_waiting_leases() {
    let server = Arc::new(Server::start().await);
    server.announce(worker_provides()).await;
    let waiting = {
        let server = server.clone();
        tokio::spawn(async move { server.lease(60000).await })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    let begun = Instant::now();
    server.stop().await;
    let reply = waiting.await.unwrap();
    assert_eq!(reply.status, 204);
    assert!(
        begun.elapsed() < Duration::from_secs(10),
        "{:?}",
        begun.elapsed()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_step_whose_body_is_a_request_has_no_effect() {
    // On a pipe, a line with `op` from a worker is a request: the runtime answers it with an
    // error and the request it names stays pending (section 2.7). Over a lease it is refused at
    // step 2 the same way, and the lease stays as it was.
    let server = Server::start().await;
    server.announce(worker_provides()).await;
    start(&server, remote_run("r1", false)).await;
    let decide = server.leased().await;
    let lease = id_of(&decide);
    let id = decide["request"]["id"].clone();
    let request = server
        .on_lease(
            &lease,
            "reply",
            Some(json!({"v": 1, "id": id, "op": "bogus"})),
        )
        .await;
    assert_eq!(
        (request.status, request.code()),
        (400, "unsupported_op".into()),
        "{:?}",
        request.json()
    );
    assert_eq!(request.data()["op"], "bogus");
    let other_version = server
        .on_lease(
            &lease,
            "reply",
            Some(json!({"v": 2, "id": id, "op": "decide", "state": {}, "action": {"type": "finish"}})),
        )
        .await;
    assert_eq!(
        other_version.code(),
        "unsupported_version",
        "{:?}",
        other_version.json()
    );
    let not_a_string = server
        .on_lease(&lease, "reply", Some(json!({"v": 1, "id": id, "op": 7})))
        .await;
    assert_eq!(
        (not_a_string.code(), not_a_string.data()["path"].clone()),
        ("invalid_message".into(), json!("/op"))
    );
    let renewed = server.on_lease(&lease, "renew", None).await;
    assert_eq!(renewed.status, 200, "{:?}", renewed.json());
    let reply = answer(
        &server,
        &decide,
        json!({"type": "tool", "name": "ci.run", "args": {}}),
    )
    .await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());

    // The same for a delta of an invoke.
    let call = server.leased().await;
    let lease = id_of(&call);
    let id = call["request"]["id"].clone();
    let delta = server
        .on_lease(
            &lease,
            "delta",
            Some(json!({"v": 1, "id": id, "op": "cancel", "delta": {}})),
        )
        .await;
    assert_eq!(
        (delta.status, delta.code()),
        (400, "unsupported_op".into()),
        "{:?}",
        delta.json()
    );
    let reply = server
        .on_lease(
            &lease,
            "reply",
            Some(json!({"v": 1, "id": id, "value": "green"})),
        )
        .await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    // The 200 says the reply was taken, not that the call's outcome is committed yet: the run
    // decides again only once it is, so the next decide is leased first.
    let next = server.leased().await;
    assert_eq!(next["request"]["op"], "decide", "{next}");
    let events = server.events("r1").await;
    assert!(
        events
            .iter()
            .any(|event| event["type"] == "tool.completed" && event["value"] == "green"),
        "{events:?}"
    );
    assert!(
        !events.iter().any(|event| event["type"] == "tool.failed"),
        "{events:?}"
    );
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn remote_worker_steps_take_no_query_and_a_granted_lease_has_no_retry_after() {
    let server = Server::with(json!({"limits": {"waits_per_principal": 16}}), json!({})).await;
    // Every step refuses a query parameter (section 11.3), at /<name>.
    for (target, path) in [
        (format!("/v1/workers/{WORKER}/hello?x=1"), "/x"),
        (
            format!("/v1/workers/{WORKER}/lease?wait_ms=1000"),
            "/wait_ms",
        ),
        (
            format!("/v1/workers/{WORKER}/lease?bogus=1&bogus=2"),
            "/bogus",
        ),
    ] {
        let reply = server.worker_post(&target, Some(json!({}))).await;
        assert_eq!(
            (reply.status, reply.code(), reply.data()["path"].clone()),
            (400, "invalid_message".into(), json!(path)),
            "{target}: {:?}",
            reply.json()
        );
    }
    server.announce(worker_provides()).await;
    start(&server, remote_run("r1", false)).await;
    let decide = server.leased().await;
    let lease = id_of(&decide);
    let renewed = server
        .worker_post(
            &format!("/v1/workers/{WORKER}/leases/{lease}/renew?wait_ms=1"),
            None,
        )
        .await;
    assert_eq!(
        (renewed.status, renewed.data()["path"].clone()),
        (400, json!("/wait_ms")),
        "{:?}",
        renewed.json()
    );

    // 16 waiting leases of the principal on another name; a lease of a queued request is
    // granted at once, without Retry-After, which goes with 204 only (section 11.6).
    let other = Server::with(
        json!({"limits": {"waits_per_principal": 16},
            "principals": {"runner": {"workers": [WORKER, "idle-box"]}}}),
        json!({}),
    )
    .await;
    let idle = other
        .worker_post(
            "/v1/workers/idle-box/hello",
            Some(
                json!({"protocol": {"min": 1, "max": 1}, "worker": {"name": "w", "version": "1"},
                "capabilities": ["finish"], "provides": {"controllers": [{"name": "spare"}]}}),
            ),
        )
        .await;
    assert_eq!(idle.status, 200, "{:?}", idle.json());
    other.announce(worker_provides()).await;
    start(&other, remote_run("r2", false)).await;
    let other = Arc::new(other);
    let wait = |other: Arc<Server>| {
        tokio::spawn(async move {
            other
                .worker_post(
                    "/v1/workers/idle-box/lease",
                    Some(json!({"wait_ms": 60000})),
                )
                .await
        })
    };
    let mut waits: Vec<_> = (0..16).map(|_| wait(other.clone())).collect();
    // Until a probe finds every place taken: a probe that takes a place for a millisecond can
    // turn a wait away, which then ends at once and is replaced.
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let probe = other
            .worker_post("/v1/workers/idle-box/lease", Some(json!({"wait_ms": 1})))
            .await;
        assert_eq!(probe.status, 204, "{:?}", probe.json());
        if probe.header("retry-after").is_some() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the waits never took every place"
        );
        for slot in waits.iter_mut() {
            if slot.is_finished() {
                *slot = wait(other.clone());
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let granted = other.lease(5000).await;
    assert_eq!(granted.status, 200, "{:?}", granted.json());
    assert_eq!(granted.header("retry-after"), None);
    let empty = other
        .worker_post("/v1/workers/idle-box/lease", Some(json!({"wait_ms": 5000})))
        .await;
    assert_eq!(
        (empty.status, empty.header("retry-after")),
        (204, Some("1"))
    );
    other.stop().await;
    for wait in waits {
        assert_eq!(wait.await.unwrap().status, 204);
    }
    server.stop().await;
}

/// Announce [`WORKER`] with `capabilities` and the test worker's `provides`; the capabilities
/// the runtime lists in return.
async fn announce_with(server: &Server, capabilities: Value) -> Value {
    let reply = server
        .worker_post(
            &format!("/v1/workers/{WORKER}/hello"),
            Some(json!({
                "protocol": {"min": 1, "max": 1},
                "worker": {"name": "test-worker", "version": "0.0.0"},
                "capabilities": capabilities,
                "provides": worker_provides(),
            })),
        )
        .await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    reply.json()["capabilities"].clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_leased_decide_carries_the_time_left() {
    // With `deadline` negotiated, a leased decide request carries the time the runtime still
    // waits for it: its `deadline_ms` shrinks while it waits in the queue and when it is leased
    // again after its lease expired (sections 6.1 and 11.6, revision 1.4). Without it, a leased
    // decide request has no `deadline_ms`.
    let server = Server::with(json!({"lease_ms": 300}), json!({})).await;
    let listed = announce_with(&server, json!(["finish", "tool", "deadline"])).await;
    assert!(
        listed.as_array().unwrap().contains(&json!("deadline")),
        "{listed}"
    );
    start(
        &server,
        run_with("r1", false, |config| {
            config["deadlines"] = json!({"decide_ms": 10_000});
        }),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    let first = server.leased().await;
    let first_ms = first["request"]["deadline_ms"]
        .as_u64()
        .expect("deadline_ms");
    // The request is queued a little after `start` answers, so it waited somewhat less than the
    // 400 ms slept (9 601 ms was seen under load); 300 ms is a margin no scheduler eats.
    assert!(first_ms <= 9_700, "{first}");
    // Not renewed: the lease expires and the request is leased again, with less time.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let again = server.leased().await;
    assert_eq!(again["request"]["id"], first["request"]["id"]);
    let again_ms = again["request"]["deadline_ms"]
        .as_u64()
        .expect("deadline_ms");
    assert!(again_ms + 300 <= first_ms, "{first_ms}, then {again_ms}");
    let reply = answer(&server, &again, json!({"type": "finish", "output": "done"})).await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    assert_eq!(server.settle("r1").await["status"], "completed");

    announce_with(&server, json!(["finish", "tool"])).await;
    start(
        &server,
        run_with("r2", false, |config| {
            config["deadlines"] = json!({"decide_ms": 10_000});
        }),
    )
    .await;
    let lease = server.leased().await;
    assert!(lease["request"].get("deadline_ms").is_none(), "{lease}");
    answer(&server, &lease, json!({"type": "finish", "output": "done"})).await;
    assert_eq!(server.settle("r2").await["status"], "completed");
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_expired_lease_reconciles_unknown_in_call() {
    // A leased call of a tool that is not idempotent whose lease expires is lost during the
    // call: the runtime reconciles it at once (section 10.3, revision 1.4). A remote tool has no
    // reconcile, so the outcome is `unknown`: `effect.reconciled` reports it, then `tool.failed`
    // with `unknown_outcome`, which names the effect and the cause; the call is never leased
    // again.
    let server = Server::with(json!({"lease_ms": 300}), json!({})).await;
    server.announce(worker_provides()).await;
    start(&server, remote_run("r1", false)).await;
    let call = leased_call(&server, "ci.deploy").await;
    let failed = server.wait_event("r1", "tool.failed").await;
    assert_eq!(failed["error"]["code"], "unknown_outcome", "{failed}");
    let effect = failed["effect"].clone();
    let events = server.events("r1").await;
    let types: Vec<&str> = events
        .iter()
        .filter(|event| event["effect"] == effect && event["type"] != "step.decided")
        .map(|event| event["type"].as_str().unwrap())
        .collect();
    assert_eq!(
        types,
        [
            "policy.decided",
            "tool.started",
            "effect.reconciled",
            "tool.failed"
        ],
        "{events:?}"
    );
    let reconciled = server.wait_event("r1", "effect.reconciled").await;
    assert_eq!(reconciled["outcome"], "unknown", "{reconciled}");
    assert_eq!(reconciled["tool"], "ci.deploy", "{reconciled}");
    let next = server.leased().await;
    assert_eq!(
        next["request"]["op"], "decide",
        "never leased again: {next}"
    );
    let error = &next["request"]["event"]["error"];
    assert_eq!(error["code"], "unknown_outcome", "{next}");
    assert_eq!(error["data"]["effect"], effect, "{next}");
    assert!(error["data"]["cause"]["code"].is_string(), "{next}");
    let late = server
        .on_lease(
            &id_of(&call),
            "reply",
            Some(json!({"v": 1, "id": call["request"]["id"], "value": "deployed"})),
        )
        .await;
    assert_eq!(late.status, 410, "{:?}", late.json());
    answer(&server, &next, json!({"type": "finish", "output": "done"})).await;
    assert_eq!(server.settle("r1").await["status"], "completed");
    server.stop().await;
}

/// The announcement of [`WORKER`] with the worker capability `policies`, and with
/// `provides.policies` (`review`) when `policies` is set: the first and the second announcement
/// of a worker that serves a policy (section 11.6, revision 1.4). Returns the reply.
async fn announce_policies(server: &Server, policies: bool) -> Reply {
    let listed = policies.then(|| json!([{"name": "review", "description": "Reviews calls."}]));
    announce_listing(server, listed).await
}

/// The announcement of [`WORKER`] with the worker capability `policies`, and with
/// `provides.policies` set to `policies` when it is `Some`. Returns the reply.
async fn announce_listing(server: &Server, policies: Option<Value>) -> Reply {
    let mut provides = worker_provides();
    if let Some(policies) = policies {
        provides["policies"] = policies;
    }
    server
        .worker_post(
            &format!("/v1/workers/{WORKER}/hello"),
            Some(json!({
                "protocol": {"min": 1, "max": 1},
                "worker": {"name": "test-worker", "version": "0.0.0"},
                "capabilities": ["model", "tool", "finish", "fail", "input", "deadline", "policies"],
                "provides": provides,
            })),
        )
        .await
}

/// A remote run whose policy is `review` of the remote worker.
fn worker_policy_run(run: &str) -> Value {
    run_with(run, false, |config| {
        config["policy"] = json!({"kind": "worker", "worker": WORKER, "name": "review"});
    })
}

/// The first announcement lists the capability without policies; its response lists
/// `policies`, and the second announcement adds them. Only then can a run name one.
#[tokio::test(flavor = "multi_thread")]
async fn the_double_announcement_adds_policies() {
    let server = Server::start().await;
    let first = announce_policies(&server, false).await;
    assert_eq!(first.status, 200, "{:?}", first.json());
    let listed = first.json()["capabilities"].clone();
    assert!(
        listed.as_array().unwrap().contains(&json!("policies")),
        "{listed}"
    );
    let refused = server.post("/v1/runs", worker_policy_run("r1")).await;
    assert_eq!(refused.status, 422, "{:?}", refused.json());
    assert_eq!(refused.data()["path"], "/config/policy/name");
    let second = announce_policies(&server, true).await;
    assert_eq!(second.status, 200, "{:?}", second.json());
    assert_eq!(second.json()["capabilities"], listed);
    start(&server, worker_policy_run("r1")).await;
    // A worker policy the runs of HTTP hosts may name: no host capability to negotiate.
    let mut absent = worker_policy_run("r2");
    absent["config"]["policy"]["name"] = json!("strict");
    let refused = server.post("/v1/runs", absent).await;
    assert_eq!(refused.data()["path"], "/config/policy/name");
    server.stop().await;
}

/// `provides.policies` without the worker capability `policies` is an invalid announcement,
/// and the announcement in effect does not change.
#[tokio::test(flavor = "multi_thread")]
async fn an_announcement_with_policies_and_without_the_capability_is_invalid() {
    let server = Server::start().await;
    let mut provides = worker_provides();
    provides["policies"] = json!([{"name": "review"}]);
    let reply = server
        .worker_post(
            &format!("/v1/workers/{WORKER}/hello"),
            Some(json!({
                "protocol": {"min": 1, "max": 1},
                "worker": {"name": "test-worker", "version": "0.0.0"},
                "capabilities": ["model", "tool", "finish", "fail"],
                "provides": provides,
            })),
        )
        .await;
    assert_eq!(reply.status, 400, "{:?}", reply.json());
    assert_eq!(reply.code(), "invalid_message");
    assert_eq!(reply.data()["path"], "/provides/policies");
    // Nothing was announced: a run that names the worker is refused.
    let refused = server.post("/v1/runs", remote_run("r1", false)).await;
    assert_eq!(refused.status, 422, "{:?}", refused.json());
    server.stop().await;
}

/// The policy queries of a worker policy are leased as `invoke` `policy:review` with the ID
/// `<effect>/policy`; the decision is the run's. When the worker announces again with an empty
/// list of policies, which withdraws them, a query cannot be served by it any more, and the
/// policy denies.
#[tokio::test(flavor = "multi_thread")]
async fn a_remote_worker_serves_the_policy_over_leases() {
    let server = Server::start().await;
    assert_eq!(announce_policies(&server, false).await.status, 200);
    assert_eq!(announce_policies(&server, true).await.status, 200);
    start(&server, worker_policy_run("r1")).await;
    let decide = server.leased().await;
    let reply = answer(
        &server,
        &decide,
        json!({"type": "tool", "name": "ci.run", "args": {"suite": "unit"}}),
    )
    .await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    // The policy query, leased like any invoke.
    let query = server.leased().await;
    let request = &query["request"];
    assert_eq!(request["op"], "invoke", "{query}");
    assert_eq!(request["capability"], "policy:review", "{query}");
    assert_eq!(request["id"], "r1/0/policy", "{query}");
    assert_eq!(request["args"]["tool"], "ci.run", "{query}");
    let reply = server
        .on_lease(
            &id_of(&query),
            "reply",
            Some(json!({"v": 1, "id": request["id"], "value": {"decision": "allow", "reason": "fine"}})),
        )
        .await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    let call = server.leased().await;
    assert_eq!(call["request"]["capability"], "tool:ci.run", "{call}");
    let reply = server
        .on_lease(
            &id_of(&call),
            "reply",
            Some(json!({"v": 1, "id": call["request"]["id"], "value": {"passed": true}})),
        )
        .await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    let decide = server.leased().await;
    assert_eq!(decide["request"]["event"]["value"], json!({"passed": true}));
    let decided = server.wait_event("r1", "policy.decided").await;
    assert_eq!(decided["decision"], "allow", "{decided}");
    assert_eq!(decided["reason"], "fine", "{decided}");

    // The worker announces again with an empty list of policies, which withdraws them (an
    // announcement that leaves the list out would keep them): the next query is refused at the
    // lease, and the policy denies.
    assert_eq!(announce_listing(&server, Some(json!([]))).await.status, 200);
    let reply = answer(
        &server,
        &decide,
        json!({"type": "tool", "name": "ci.deploy", "args": {}}),
    )
    .await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    let decide = server.leased().await;
    assert_eq!(decide["request"]["op"], "decide", "{decide}");
    assert_eq!(
        decide["request"]["event"]["error"]["code"], "denied",
        "{decide}"
    );
    let reply = answer(
        &server,
        &decide,
        json!({"type": "finish", "output": "done"}),
    )
    .await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    assert_eq!(server.settle("r1").await["status"], "completed");
    server.stop().await;
}

/// Rule K (section 11.6, revision 1.4): two instances, A and B, serve the worker policy under
/// one name. A restarts: its first announcement negotiates `policies` without listing them. It
/// does not withdraw the policy: B leases the policy query queued between A's first and second
/// announcement, and its decision is the run's.
#[tokio::test(flavor = "multi_thread")]
async fn a_restarting_instance_does_not_withdraw_the_policy_of_the_others() {
    let server = Server::start().await;
    // A and B start, each with its double announcement.
    for _instance in ["a", "b"] {
        assert_eq!(announce_policies(&server, false).await.status, 200);
        assert_eq!(announce_policies(&server, true).await.status, 200);
    }
    start(&server, worker_policy_run("r1")).await;
    let decide = server.leased().await;
    assert_eq!(decide["request"]["op"], "decide", "{decide}");
    // A restarts: its first announcement.
    assert_eq!(announce_policies(&server, false).await.status, 200);
    let reply = answer(
        &server,
        &decide,
        json!({"type": "tool", "name": "ci.run", "args": {"suite": "unit"}}),
    )
    .await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    // B leases the policy query.
    let query = server.leased().await;
    let request = &query["request"];
    assert_eq!(request["op"], "invoke", "{query}");
    assert_eq!(request["capability"], "policy:review", "{query}");
    assert_eq!(request["id"], "r1/0/policy", "{query}");
    // A's second announcement, while B holds the lease.
    assert_eq!(announce_policies(&server, true).await.status, 200);
    let reply = server
        .on_lease(
            &id_of(&query),
            "reply",
            Some(
                json!({"v": 1, "id": request["id"], "value": {"decision": "allow", "reason": "B"}}),
            ),
        )
        .await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    let call = server.leased().await;
    assert_eq!(call["request"]["capability"], "tool:ci.run", "{call}");
    let reply = server
        .on_lease(
            &id_of(&call),
            "reply",
            Some(json!({"v": 1, "id": call["request"]["id"], "value": {"passed": true}})),
        )
        .await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    let decided = server.wait_event("r1", "policy.decided").await;
    assert_eq!(decided["decision"], "allow", "{decided}");
    assert_eq!(decided["reason"], "B", "{decided}");
    let decide = server.leased().await;
    assert_eq!(decide["request"]["event"]["value"], json!({"passed": true}));
    answer(
        &server,
        &decide,
        json!({"type": "finish", "output": "done"}),
    )
    .await;
    assert_eq!(server.settle("r1").await["status"], "completed");
    server.stop().await;
}

/// `isolation.peer_claims: refuse`: a remote worker's tool that declares an isolation level is
/// not contained at it (the runtime did not start that process), so its call fails with
/// `isolation_unavailable`, reason `not_contained`, and is never leased (revision 1.4).
#[tokio::test(flavor = "multi_thread")]
async fn refused_peer_claims_disable_remote_tools_that_declare_isolation() {
    let server = Server::with(json!({}), json!({"isolation": {"peer_claims": "refuse"}})).await;
    let mut provides = worker_provides();
    provides["tools"][0]["isolation"] = json!("process");
    let announced = server.announce(provides).await;
    assert_eq!(announced.status, 200, "{:?}", announced.json());
    start(&server, remote_run("r1", false)).await;
    let decide = server.leased().await;
    let reply = answer(
        &server,
        &decide,
        json!({"type": "tool", "name": "ci.run", "args": {}}),
    )
    .await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    let next = server.leased().await;
    assert_eq!(next["request"]["op"], "decide", "never leased: {next}");
    let error = &next["request"]["event"]["error"];
    assert_eq!(error["code"], "isolation_unavailable", "{next}");
    assert_eq!(error["data"]["reason"], "not_contained", "{next}");
    assert_eq!(error["data"]["tool"], "ci.run", "{next}");
}

/// Announce [`WORKER`] with `capabilities` and `provides`; the reply.
async fn announce_declaring(server: &Server, capabilities: Value, provides: Value) -> Reply {
    let reply = server
        .worker_post(
            &format!("/v1/workers/{WORKER}/hello"),
            Some(json!({
                "protocol": {"min": 1, "max": 1},
                "worker": {"name": "test-worker", "version": "0.0.0"},
                "capabilities": capabilities,
                "provides": provides,
            })),
        )
        .await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    reply
}

/// The test worker's `provides` with `triage` declaring `capabilities` (left out when `None`).
fn triage_declaring(capabilities: Option<Value>) -> Value {
    let mut provides = worker_provides();
    if let Some(capabilities) = capabilities {
        provides["controllers"][0]["capabilities"] = capabilities;
    }
    provides
}

/// Section 11.6 (revision 1.4): a decide request is leased only when the set of the run's
/// controller in the announcement in effect holds every capability of the run. A controller
/// that declares its own set is checked against that set, not the announcement's.
#[tokio::test(flavor = "multi_thread")]
async fn a_lease_checks_the_controllers_own_set() {
    let server = Server::start().await;
    let every = json!([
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
    ]);
    let first = announce_declaring(&server, every.clone(), triage_declaring(None)).await;
    assert!(
        first.json()["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("provide")),
        "{:?}",
        first.json()
    );
    start(&server, remote_run("r1", false)).await;
    // The same announcement, but `triage` now declares only the base set.
    announce_declaring(&server, every, triage_declaring(Some(json!([])))).await;
    let lease = server.lease(300).await;
    assert_eq!(lease.status, 204, "{:?}", lease.json());
    let result = server.settle("r1").await;
    assert_eq!(result["status"], "failed", "{result}");
    assert_eq!(result["error"]["code"], "controller_failed", "{result}");
    let cause = &result["error"]["data"]["cause"];
    assert_eq!(cause["code"], "unsupported_capability", "{result}");
    assert!(
        cause["message"].as_str().unwrap().contains("budget"),
        "{result}"
    );
    server.stop().await;
}

/// Section 11.6 (revision 1.4): an announcement that negotiates `provide` and leaves out a
/// member `provide` permits keeps it from the announcement it replaces, when that one
/// negotiated `provide` too; a controller's declared set therefore survives an update that
/// only adds a tool.
#[tokio::test(flavor = "multi_thread")]
async fn an_announcement_that_leaves_out_provide_members_keeps_them() {
    let server = Server::start().await;
    let base = json!(["model", "tool", "finish", "fail", "provide"]);
    announce_declaring(
        &server,
        base.clone(),
        triage_declaring(Some(json!(["signal"]))),
    )
    .await;
    start(&server, remote_run("r1", false)).await;
    let mut provides = triage_declaring(None);
    provides["tools"]
        .as_array_mut()
        .unwrap()
        .push(json!({"name": "ci.lint", "description": "Lint.",
            "input_schema": {"type": "object"}, "effects": [], "idempotent": true}));
    announce_declaring(&server, base, provides).await;
    // `triage` still declares `signal`, which the run uses: its decide request is leased.
    let lease = server.leased().await;
    assert_eq!(lease["request"]["op"], "decide", "{lease}");
    let reply = answer(&server, &lease, json!({"type": "finish", "output": "done"})).await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    assert_eq!(server.settle("r1").await["status"], "completed");

    // Without `provide` in the replacing announcement nothing is kept: a run whose set holds
    // `signal` is not leased.
    start(&server, remote_run("r2", false)).await;
    announce_declaring(
        &server,
        json!(["model", "tool", "finish", "fail"]),
        triage_declaring(None),
    )
    .await;
    let lease = server.lease(300).await;
    assert_eq!(lease.status, 204, "{:?}", lease.json());
    assert_eq!(server.settle("r2").await["status"], "failed");
    server.stop().await;
}

/// G2 over HTTP (sections 8.15 and 11.6, revision 1.4): a remote worker changes what it serves
/// by announcing again. A tool it adds can be named by a later run and is leased to it; a
/// tool it withdraws refuses a later start and, for a run that resolved it, fails the call
/// with `unsupported_capability` without leasing it.
#[tokio::test(flavor = "multi_thread")]
async fn a_remote_worker_updates_what_it_serves_by_announcing_again() {
    let server = Server::start().await;
    server.announce(worker_provides()).await;
    let lint = |run: &str| {
        run_with(run, false, |config| {
            config["tools"] = json!(["ci.lint"]);
            config["policy"] = json!({"default": "allow"});
        })
    };
    let refused = server.post("/v1/runs", lint("r0")).await;
    assert_eq!(refused.status, 422, "{:?}", refused.json());
    assert_eq!(refused.data()["stage"], "config");

    let mut provides = worker_provides();
    provides["tools"]
        .as_array_mut()
        .unwrap()
        .push(json!({"name": "ci.lint", "description": "Lint.",
            "input_schema": {"type": "object"}, "effects": [], "idempotent": true}));
    server.announce(provides).await;
    start(&server, lint("r1")).await;
    let call = leased_call(&server, "ci.lint").await;
    let reply = server
        .on_lease(
            &id_of(&call),
            "reply",
            Some(json!({"v": 1, "id": call["request"]["id"], "value": {"clean": true}})),
        )
        .await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    let decide = server.leased().await;
    assert_eq!(decide["request"]["event"]["value"], json!({"clean": true}));
    // The run calls the tool again, after an announcement that withdraws it.
    let reply = answer(
        &server,
        &decide,
        json!({"type": "tool", "name": "ci.lint", "args": {}}),
    )
    .await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    server.announce(worker_provides()).await;
    let decide = server.leased().await;
    assert_eq!(decide["request"]["op"], "decide", "{decide}");
    let error = &decide["request"]["event"]["error"];
    assert_eq!(error["code"], "unsupported_capability", "{decide}");
    assert_eq!(error["data"]["capability"], "tool:ci.lint");
    answer(
        &server,
        &decide,
        json!({"type": "finish", "output": "done"}),
    )
    .await;
    assert_eq!(server.settle("r1").await["status"], "completed");
    let refused = server.post("/v1/runs", lint("r2")).await;
    assert_eq!(refused.status, 422, "{:?}", refused.json());
    server.stop().await;
}

/// A `GET` of the worker principal.
async fn worker_get(server: &Server, target: &str) -> Reply {
    let auth = server.worker_auth();
    let reply = send(
        server.address,
        "GET",
        target,
        &[("Authorization", &auth)],
        None,
    )
    .await;
    reply.assert_protocol();
    reply
}

/// The target of the artifacts of `lease`, then `rest`.
fn artifacts_of(lease: &Value, rest: &str) -> String {
    format!(
        "/v1/workers/{WORKER}/leases/{}/artifacts{rest}",
        id_of(lease)
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn a_leased_tool_call_puts_and_reads_artifacts_and_a_decide_lease_only_reads() {
    // The lease endpoints `artifact_put` and `artifact_read` (sections 7.10 and 11.6, revision
    // 1.4), with the shapes of the fixtures `protocol/fixtures/http/artifact_put/*` and
    // `artifact_read/*`: a leased tool call creates and reads artifacts, a leased decide reads
    // the ones its request references and creates none, a put is bounded by
    // `artifacts.put_bytes`, and both steps end with the lease.
    let server = Server::with(json!({}), json!({"artifacts": {"put_bytes": 4096}})).await;
    let listed = announce_with(&server, json!(["finish", "tool", "artifacts"])).await;
    assert!(
        listed.as_array().unwrap().contains(&json!("artifacts")),
        "{listed}"
    );
    start(&server, remote_run("r1", false)).await;
    let call = leased_call(&server, "ci.run").await;

    // `artifact_put/json`: content-addressed, durable before the response.
    let report = json!({"kind": "json", "content": "{\"failed\":[\"empty-input\"]}",
        "media_type": "application/json"});
    let put = server
        .worker_post(&artifacts_of(&call, ""), Some(report.clone()))
        .await;
    assert_eq!(put.status, 200, "{:?}", put.json());
    let made = put.json();
    let reference = made["ref"].as_str().unwrap().to_owned();
    assert!(reference.starts_with("json_"), "{made}");
    assert_eq!(made["kind"], "json");
    // 26 bytes, as the fixture `artifact_put/json` says.
    assert_eq!(made["bytes"], 26);
    assert_eq!(made["media_type"], "application/json");
    let again = server
        .worker_post(&artifacts_of(&call, ""), Some(report))
        .await;
    assert_eq!(again.json()["ref"], reference.as_str(), "the same content");

    // `artifact_read/referenced`: the call reads what it created; `run` names its own run.
    let read = worker_get(
        &server,
        &artifacts_of(&call, &format!("/{reference}?offset=0&limit=65536&run=r1")),
    )
    .await;
    assert_eq!(read.status, 200, "{:?}", read.json());
    let read = read.json();
    assert_eq!(read["content"], "{\"failed\":[\"empty-input\"]}");
    assert_eq!(
        (read["offset"].clone(), read["next"].clone()),
        (json!(0), json!(26))
    );
    assert_eq!(read["eof"], true);
    assert_eq!(read["encoding"], "utf8");
    assert_eq!(read["artifact"]["ref"], reference.as_str());

    // `artifact_read/not-referenced`: indistinguishable from a missing artifact.
    let missing = worker_get(&server, &artifacts_of(&call, "/diff_21")).await;
    assert_eq!(
        (
            missing.status,
            missing.code(),
            missing.data()["ref"].clone()
        ),
        (404, "not_found".into(), json!("diff_21"))
    );
    // `artifact_put/kind-diff`: a peer creates no diff.
    let diff = server
        .worker_post(
            &artifacts_of(&call, ""),
            Some(json!({"kind": "diff", "content": "diff --git a/x b/x\n"})),
        )
        .await;
    assert_eq!(
        (diff.status, diff.code(), diff.data()["path"].clone()),
        (400, "invalid_message".into(), json!("/kind"))
    );
    // `artifact_put/too-large`: 4098 bytes, one put allows 4096 here.
    let big = server
        .worker_post(
            &artifacts_of(&call, ""),
            Some(json!({"kind": "binary", "encoding": "base64",
                "content": "A".repeat(5464), "media_type": "application/octet-stream"})),
        )
        .await;
    assert_eq!((big.status, big.code()), (422, "validation_failed".into()));
    let data = big.data();
    assert_eq!(data["stage"], "input");
    assert_eq!(data["reason"], "too_large");
    assert_eq!(data["limit"], 4096);
    assert_eq!(data["bound"], "artifacts.put_bytes");
    assert_eq!(data["size"], 4098);

    // The call answers with the reference; its lease ends and its artifact steps with it.
    let reply = server
        .on_lease(
            &id_of(&call),
            "reply",
            Some(json!({"v": 1, "id": call["request"]["id"], "value": {"report": reference}})),
        )
        .await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    let late = worker_get(&server, &artifacts_of(&call, &format!("/{reference}"))).await;
    assert_eq!((late.status, late.code()), (410, "lease_expired".into()));
    let late = server
        .worker_post(
            &artifacts_of(&call, ""),
            Some(json!({"kind": "text", "content": "late"})),
        )
        .await;
    assert_eq!((late.status, late.code()), (410, "lease_expired".into()));

    // The next decide references the report through its event: it reads it and creates
    // nothing (`artifact_put/decide-lease`).
    let decide = server.leased().await;
    assert_eq!(decide["request"]["op"], "decide", "{decide}");
    let read = worker_get(&server, &artifacts_of(&decide, &format!("/{reference}"))).await;
    assert_eq!(read.status, 200, "{:?}", read.json());
    assert_eq!(read.json()["content"], "{\"failed\":[\"empty-input\"]}");
    let refused = server
        .worker_post(
            &artifacts_of(&decide, ""),
            Some(json!({"kind": "text", "content": "notes"})),
        )
        .await;
    assert_eq!(
        (
            refused.status,
            refused.code(),
            refused.data()["reason"].clone()
        ),
        (409, "conflict".into(), json!("not_in_flight"))
    );
    assert_eq!(refused.data()["lease"], id_of(&decide).as_str());
    answer(
        &server,
        &decide,
        json!({"type": "finish", "output": "done"}),
    )
    .await;
    assert_eq!(server.settle("r1").await["status"], "completed");

    // Without the worker capability `artifacts`, the lease the announcement was granted under
    // has no artifact steps.
    announce_with(&server, json!(["finish", "tool"])).await;
    start(&server, remote_run("r2", false)).await;
    let decide = server.leased().await;
    let refused = worker_get(&server, &artifacts_of(&decide, &format!("/{reference}"))).await;
    assert_eq!(
        (
            refused.status,
            refused.code(),
            refused.data()["capability"].clone()
        ),
        (400, "unsupported_capability".into(), json!("artifacts"))
    );
    let refused = server
        .worker_post(
            &artifacts_of(&decide, ""),
            Some(json!({"kind": "text", "content": "notes"})),
        )
        .await;
    assert_eq!(
        (refused.status, refused.code()),
        (400, "unsupported_capability".into())
    );
    answer(
        &server,
        &decide,
        json!({"type": "finish", "output": "done"}),
    )
    .await;
    assert_eq!(server.settle("r2").await["status"], "completed");
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_remote_worker_serves_a_context_builder_and_an_observer_whose_lost_batch_is_not_leased_again(
) {
    // Section 7.9 (revision 1.4) over leases: the run's builder `ctx` is the remote worker's,
    // invoked before the model call with the model's role; the observer `watch` sees the run
    // because its configuration names the worker. An observer batch whose lease expires is lost,
    // not leased again, and the next batch counts its events in `dropped`.
    let server = Server::with(json!({"lease_ms": 400}), json!({})).await;
    let mut provides = worker_provides();
    provides["context_builders"] = json!([{"name": "ctx"}]);
    provides["observers"] = json!([{"name": "watch"}]);
    announce_declaring(
        &server,
        json!(["model", "tool", "finish", "provide"]),
        provides,
    )
    .await;
    start(
        &server,
        run_with("r1", false, |config| {
            config["models"] = json!({"coder": {"provider": "remote-model"}});
            config["context"] = json!({"builder": "ctx", "options": {"style": "short"}});
        }),
    )
    .await;

    let mut lost: Option<(Value, usize)> = None;
    let mut batches: Vec<Value> = Vec::new();
    let mut built = false;
    let completed = |batches: &[Value]| {
        batches.iter().any(|batch| {
            batch["args"]["events"]
                .as_array()
                .unwrap()
                .iter()
                .any(|event| event["type"] == "run.completed")
        })
    };
    while !completed(&batches) {
        let lease = server.leased().await;
        let request = &lease["request"];
        let capability = request["capability"].as_str().unwrap_or_default();
        let value = match (request["op"].as_str().unwrap(), capability) {
            ("decide", _) if request["event"]["type"] == "model" => {
                answer(&server, &lease, json!({"type": "finish", "output": "done"})).await;
                continue;
            }
            ("decide", _) => {
                answer(
                    &server,
                    &lease,
                    json!({"type": "model", "name": "coder",
                        "args": {"messages": [{"role": "user", "content": "Summarize."}]}}),
                )
                .await;
                continue;
            }
            ("invoke", "context:ctx") => {
                assert_eq!(request["args"]["role"], "coder", "{request}");
                assert_eq!(request["options"], json!({"style": "short"}), "{request}");
                assert!(request.get("handles").is_none(), "no workspace: {request}");
                assert!(request["deadline_ms"].as_u64().is_some(), "{request}");
                built = true;
                json!({
                    "args": {"messages": [
                        {"role": "user", "content": "Context from the remote worker."}]},
                    "items": [{"source": "notes", "ref": "n1", "bytes": 31, "selected": true}]
                })
            }
            ("invoke", "model:remote-model") => {
                assert!(built, "the builder runs first");
                assert_eq!(
                    request["args"]["messages"][0]["content"],
                    "Context from the remote worker."
                );
                json!({"content": [{"type": "text", "text": "ok"}], "stop": "end",
                    "usage": {"input_tokens": 1, "output_tokens": 1}})
            }
            ("invoke", "observer:watch") => {
                assert_eq!(request["run"], "r1", "{request}");
                for member in ["handles", "effect", "options"] {
                    assert!(request.get(member).is_none(), "{member}: {request}");
                }
                if let Some((first, _)) = &lost {
                    assert_ne!(
                        request["id"], first["id"],
                        "a lost batch is not leased again"
                    );
                }
                if lost.is_none() {
                    // Not answered: the lease expires and the batch is lost.
                    let count = request["args"]["events"].as_array().unwrap().len();
                    lost = Some((request.clone(), count));
                    continue;
                }
                batches.push(request.clone());
                json!({})
            }
            other => panic!("unexpected lease {other:?}: {lease}"),
        };
        let reply = server
            .on_lease(
                &id_of(&lease),
                "reply",
                Some(json!({"v": 1, "id": request["id"], "value": value})),
            )
            .await;
        assert_eq!(reply.status, 200, "{:?}", reply.json());
    }
    assert_eq!(server.settle("r1").await["status"], "completed");
    let (first, count) = lost.expect("a batch was lost");
    assert!(count > 0, "{first}");
    assert_eq!(
        batches[0]["args"]["dropped"],
        json!(count),
        "the next batch counts the lost one: {}",
        batches[0]
    );
    // The observed events are the durable ones, redacted, in order.
    let seen: Vec<u64> = std::iter::once(&first)
        .chain(batches.iter())
        .flat_map(|batch| batch["args"]["events"].as_array().unwrap().clone())
        .map(|event| event["seq"].as_u64().unwrap())
        .collect();
    assert!(seen.windows(2).all(|pair| pair[0] < pair[1]), "{seen:?}");
    let assembled = server.wait_event("r1", "context.assembled").await;
    assert_eq!(assembled["builder"], "ctx", "{assembled}");
    server.stop().await;
}

/// A context builder that the announcement in effect no longer provides is missing for the run,
/// as one a host withdrew (sections 8.15 and 11.6): the model call fails with the error of an
/// unknown builder, and nothing is leased for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_context_builder_a_remote_worker_withdrew_fails_the_call_as_an_unknown_one() {
    let server = Server::start().await;
    let capabilities = json!(["model", "tool", "finish", "provide"]);
    let mut provides = worker_provides();
    provides["context_builders"] = json!([{"name": "ctx"}]);
    announce_declaring(&server, capabilities.clone(), provides.clone()).await;
    let config = |run: &str| {
        run_with(run, false, |config| {
            config["models"] = json!({"coder": {"provider": "remote-model"}});
            config["context"] = json!({"builder": "ctx"});
        })
    };
    start(&server, config("r1")).await;
    let decide = server.leased().await;
    provides["context_builders"] = json!([]);
    announce_declaring(&server, capabilities, provides).await;
    answer(
        &server,
        &decide,
        json!({"type": "model", "name": "coder", "args": {}}),
    )
    .await;
    let decide = server.leased().await;
    assert_eq!(decide["request"]["op"], "decide", "{decide}");
    let error = &decide["request"]["event"]["error"];
    assert_eq!(error["code"], "validation_failed", "{decide}");
    assert_eq!(error["data"]["stage"], "config", "{decide}");
    assert_eq!(error["data"]["path"], "/config/context/builder", "{decide}");
    answer(
        &server,
        &decide,
        json!({"type": "finish", "output": "done"}),
    )
    .await;
    assert_eq!(server.settle("r1").await["status"], "completed");
    let refused = server.post("/v1/runs", config("r2")).await;
    assert_eq!(refused.status, 422, "{:?}", refused.json());
    assert_eq!(&refused.json()["error"], error, "an unknown builder");
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_remote_workers_model_serves_the_chat_features_it_declares() {
    // Section 7.7 (revision 1.4): a model a worker announces with `features` serves requests
    // that use them; the engine refuses a request with a feature the role's model does not
    // declare before it is leased (`validation_failed`, `data.reason` `unsupported_feature`).
    let server = Server::start().await;
    let mut provides = worker_provides();
    provides["models"] = json!([{"name": "seeing", "features": ["image"]}, {"name": "blind"}]);
    announce_declaring(
        &server,
        json!(["model", "tool", "finish", "provide"]),
        provides,
    )
    .await;
    let image = json!({"messages": [{"role": "user", "content": [
        {"type": "text", "text": "What does the dialog say?"},
        {"type": "image", "source": {"type": "base64", "media_type": "image/png",
            "data": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGNgYGD4DwABBAEAwS2OUAAAAABJRU5ErkJggg=="}}
    ]}]});
    for (run, provider) in [("r1", "seeing"), ("r2", "blind")] {
        start(
            &server,
            run_with(run, false, |config| {
                config["models"] = json!({"coder": {"provider": provider}});
            }),
        )
        .await;
        let decide = server.leased().await;
        answer(
            &server,
            &decide,
            json!({"type": "model", "name": "coder", "args": image}),
        )
        .await;
        let next = server.leased().await;
        if provider == "blind" {
            assert_eq!(next["request"]["op"], "decide", "{next}");
            let error = &next["request"]["event"]["error"];
            assert_eq!(error["data"]["reason"], "unsupported_feature", "{next}");
            assert_eq!(error["data"]["feature"], "image", "{next}");
            answer(&server, &next, json!({"type": "finish", "output": "no"})).await;
            assert_eq!(server.settle(run).await["status"], "completed");
            continue;
        }
        assert_eq!(next["request"]["capability"], "model:seeing", "{next}");
        assert_eq!(
            next["request"]["args"]["messages"][0]["content"][1]["type"], "image",
            "{next}"
        );
        let reply = server
            .on_lease(
                &id_of(&next),
                "reply",
                Some(json!({"v": 1, "id": next["request"]["id"], "value": {
                    "text": "Disk full.", "tool_calls": [], "stop": "end",
                    "usage": {"input_tokens": 1, "output_tokens": 1}}})),
            )
            .await;
        assert_eq!(reply.status, 200, "{:?}", reply.json());
        let decide = server.leased().await;
        assert_eq!(decide["request"]["event"]["value"]["text"], "Disk full.");
        answer(&server, &decide, json!({"type": "finish", "output": "ok"})).await;
        assert_eq!(server.settle(run).await["status"], "completed");
    }
    server.stop().await;
}
