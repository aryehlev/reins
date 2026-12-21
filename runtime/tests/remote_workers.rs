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
    }
    let mut progress = Vec::new();
    while progress.len() < 2 {
        let message = events.next(EXCHANGE).await.expect("a message");
        if message.event.as_deref() == Some("tool.progress") {
            assert_eq!(message.id, None, "an ephemeral event has no ID");
            progress.push(message.data.unwrap());
        }
    }
    assert_eq!(progress[0]["delta"], json!({"step": 1}), "{progress:?}");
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
