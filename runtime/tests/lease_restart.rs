//! Durable leases across a restart of the runtime (protocol section 11.6, revision 1.4): a
//! remote worker that lists the worker capability `durable_leases` keeps the lease of a call of a
//! tool that is not idempotent through a restart, and its reply decides the reconciliation of the
//! call (section 10.3). The runtime stores the mark `x-lease/<call>` before it sends the `Lease`,
//! and restores the leases from the marks before its endpoint serves. Every test runs two
//! processes, one after the other, on one store: SQLite, or, for the crash cases, a store that
//! fails at a chosen write as a process that dies does (`reins_core::testing::FaultyStore`, the
//! fault injector of `core/tests/crash_matrix.rs`), so that nothing after that write is durable.

mod support;

use std::sync::Arc;
use std::time::{Duration, Instant};

use reins_core::store::{MemoryStore, Store};
use reins_core::testing::{Fault, FaultyStore};
use serde_json::{json, Value};
use support::http::*;

/// The SQLite store of a test, in `dir`.
fn sqlite(dir: &tempfile::TempDir) -> String {
    format!("sqlite:{}", dir.path().join("runs.db").display())
}

/// Announce [`WORKER`] with `durable_leases` listed or not; the capabilities the runtime lists.
async fn announce(server: &Server, durable: bool) -> Value {
    let mut capabilities = vec!["model", "tool", "finish", "fail"];
    if durable {
        capabilities.push("durable_leases");
    }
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

fn id_of(lease: &Value) -> String {
    lease["lease"].as_str().unwrap().to_owned()
}

/// Start `run` and lease its call of `ci.deploy`, which is not idempotent; the lease.
async fn leased_deploy(server: &Server, run: &str) -> Value {
    leased_deploy_of(server, run, remote_run(run, false)).await
}

/// As [`leased_deploy`], for a run whose tool deadline (`deadlines.tool_ms`) is `tool_ms`.
async fn leased_deploy_within(server: &Server, run: &str, tool_ms: u64) -> Value {
    let mut params = remote_run(run, false);
    params["config"]["deadlines"] = json!({"tool_ms": tool_ms});
    leased_deploy_of(server, run, params).await
}

/// Start `run` with the `start` params `params` and lease its call of `ci.deploy`.
async fn leased_deploy_of(server: &Server, run: &str, params: Value) -> Value {
    let started = server.post("/v1/runs", params).await;
    assert_eq!(started.status, 200, "{:?}", started.json());
    let decide = server.leased().await;
    assert_eq!(decide["request"]["run"], run, "{decide}");
    let reply = server
        .on_lease(
            &id_of(&decide),
            "reply",
            Some(decision(
                &decide["request"],
                json!({"type": "tool", "name": "ci.deploy", "args": {}}),
            )),
        )
        .await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    let call = server.leased().await;
    assert_eq!(call["request"]["op"], "invoke", "{call}");
    assert_eq!(call["request"]["run"], run, "{call}");
    call
}

/// The reply to the leased call `call` with the value `deployed`.
fn deployed(call: &Value) -> Option<Value> {
    Some(json!({"v": 1, "id": call["request"]["id"], "value": "deployed"}))
}

/// `(status, code, data.reason)` of a reply.
fn outcome(reply: &Reply) -> (u16, String, Value) {
    if reply.status == 200 {
        return (200, String::new(), Value::Null);
    }
    (reply.status, reply.code(), reply.data()["reason"].clone())
}

/// Lease the decide request of `run` that follows its call, check its event with `check`, and
/// finish the run.
async fn finish_after_call(server: &Server, run: &str, check: impl Fn(&Value)) {
    let next = server.leased().await;
    assert_eq!(next["request"]["op"], "decide", "{next}");
    assert_eq!(next["request"]["run"], run, "{next}");
    check(&next["request"]["event"]);
    let reply = server
        .on_lease(
            &id_of(&next),
            "reply",
            Some(decision(
                &next["request"],
                json!({"type": "finish", "output": "done"}),
            )),
        )
        .await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    assert_eq!(server.settle(run).await["status"], "completed");
}

/// The types of the events of `run` that carry the effect of its first call.
async fn call_events(server: &Server, run: &str) -> Vec<Value> {
    let effect = format!("{run}/0");
    server
        .events(run)
        .await
        .into_iter()
        .filter(|event| event["effect"] == effect.as_str() && event["type"] != "step.decided")
        .collect()
}

fn types(events: &[Value]) -> Vec<&str> {
    events
        .iter()
        .map(|event| event["type"].as_str().unwrap())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_durable_lease_survives_a_restart_and_its_reply_is_applied() {
    let dir = tempfile::tempdir().unwrap();
    let store = sqlite(&dir);
    let server = Server::with(json!({}), json!({"store": store})).await;
    let listed = announce(&server, true).await;
    assert!(
        listed
            .as_array()
            .unwrap()
            .contains(&json!("durable_leases")),
        "{listed}"
    );
    let call = leased_deploy(&server, "r1").await;
    server.stop().await;

    let restarted = Server::with(json!({}), json!({"store": store, "recover": true})).await;
    // The worker kept working through the restart: its lease is answered as before, without a
    // new announcement, and is renewed from the restart.
    let lease = id_of(&call);
    let renewed = restarted.on_lease(&lease, "renew", None).await;
    assert_eq!(renewed.status, 200, "{:?}", renewed.json());
    assert_eq!(renewed.json(), json!({"expires_in_ms": 30_000}));
    let delta = restarted
        .on_lease(
            &lease,
            "delta",
            Some(json!({"v": 1, "id": call["request"]["id"], "delta": {"pct": 50}})),
        )
        .await;
    assert_eq!(delta.status, 200, "{:?}", delta.json());
    let replied = restarted.on_lease(&lease, "reply", deployed(&call)).await;
    assert_eq!(replied.status, 200, "{:?}", replied.json());
    let again = restarted.on_lease(&lease, "reply", deployed(&call)).await;
    assert_eq!(
        outcome(&again),
        (410, "lease_expired".into(), json!("answered"))
    );

    // The reply decided the reconciliation: applied, with the worker's value.
    announce(&restarted, true).await;
    finish_after_call(&restarted, "r1", |event| {
        assert_eq!(event["type"], "tool", "{event}");
        assert_eq!(event["value"], "deployed", "{event}");
    })
    .await;
    let events = call_events(&restarted, "r1").await;
    assert_eq!(
        types(&events),
        [
            "policy.decided",
            "tool.started",
            "effect.reconciled",
            "tool.completed"
        ],
        "{events:?}"
    );
    assert_eq!(events[2]["outcome"], "applied", "{}", events[2]);
    restarted.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reply_that_arrives_before_recovery_is_kept() {
    // The restarted runtime does not recover runs on its own: the reply arrives before the run
    // is recovered, and the recovery that `resume` starts later takes it.
    let dir = tempfile::tempdir().unwrap();
    let store = sqlite(&dir);
    let server = Server::with(json!({}), json!({"store": store})).await;
    announce(&server, true).await;
    let call = leased_deploy(&server, "r1").await;
    server.stop().await;

    let restarted = Server::with(json!({}), json!({"store": store})).await;
    let replied = restarted
        .on_lease(&id_of(&call), "reply", deployed(&call))
        .await;
    assert_eq!(replied.status, 200, "{:?}", replied.json());
    announce(&restarted, true).await;
    let resumed = restarted.post("/v1/runs/r1/resume", json!({})).await;
    assert_eq!(resumed.status, 200, "{:?}", resumed.json());
    finish_after_call(&restarted, "r1", |event| {
        assert_eq!(event["value"], "deployed", "{event}");
    })
    .await;
    let reconciled = restarted.wait_event("r1", "effect.reconciled").await;
    assert_eq!(reconciled["outcome"], "applied", "{reconciled}");
    restarted.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lease_without_the_capability_is_unknown_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let store = sqlite(&dir);
    let server = Server::with(json!({}), json!({"store": store})).await;
    let listed = announce(&server, false).await;
    // The runtime lists the capability whatever the worker lists.
    assert!(
        listed
            .as_array()
            .unwrap()
            .contains(&json!("durable_leases")),
        "{listed}"
    );
    let call = leased_deploy(&server, "r1").await;
    server.stop().await;

    let restarted = Server::with(json!({}), json!({"store": store, "recover": true})).await;
    let renewed = restarted.on_lease(&id_of(&call), "renew", None).await;
    assert_eq!(
        outcome(&renewed),
        (410, "lease_expired".into(), json!("unknown"))
    );
    let replied = restarted
        .on_lease(&id_of(&call), "reply", deployed(&call))
        .await;
    assert_eq!(
        outcome(&replied),
        (410, "lease_expired".into(), json!("unknown"))
    );
    announce(&restarted, false).await;
    finish_after_call(&restarted, "r1", |event| {
        assert_eq!(event["error"]["code"], "unknown_outcome", "{event}");
    })
    .await;
    let reconciled = restarted.wait_event("r1", "effect.reconciled").await;
    assert_eq!(reconciled["outcome"], "unknown", "{reconciled}");
    restarted.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restored_lease_that_expires_or_fails_is_unknown() {
    // A restored lease that is not renewed expires `lease_ms` after the restart; an error reply
    // ends it too. Either way the reconciliation is `unknown` (section 11.6).
    let dir = tempfile::tempdir().unwrap();
    let store = sqlite(&dir);
    let server = Server::with(json!({}), json!({"store": store})).await;
    announce(&server, true).await;
    let expiring = leased_deploy(&server, "r1").await;
    let failing = leased_deploy(&server, "r2").await;
    server.stop().await;

    let restarted = Server::with(
        json!({"lease_ms": 300}),
        json!({"store": store, "recover": true}),
    )
    .await;
    let failed = restarted
        .on_lease(
            &id_of(&failing),
            "reply",
            Some(json!({"v": 1, "id": failing["request"]["id"],
                "error": {"code": "tool_failed", "message": "the deploy broke"}})),
        )
        .await;
    assert_eq!(failed.status, 200, "{:?}", failed.json());
    announce(&restarted, true).await;
    for run in ["r1", "r2"] {
        let reconciled = restarted.wait_event(run, "effect.reconciled").await;
        assert_eq!(reconciled["outcome"], "unknown", "{run}: {reconciled}");
    }
    let late = restarted
        .on_lease(&id_of(&expiring), "reply", deployed(&expiring))
        .await;
    assert_eq!(
        outcome(&late),
        (410, "lease_expired".into(), json!("expired"))
    );
    for _ in 0..2 {
        let next = restarted.leased().await;
        let run = next["request"]["run"].as_str().unwrap().to_owned();
        assert_eq!(
            next["request"]["event"]["error"]["code"], "unknown_outcome",
            "{next}"
        );
        let reply = restarted
            .on_lease(
                &id_of(&next),
                "reply",
                Some(decision(
                    &next["request"],
                    json!({"type": "finish", "output": "done"}),
                )),
            )
            .await;
        assert_eq!(reply.status, 200, "{:?}", reply.json());
        assert_eq!(restarted.settle(&run).await["status"], "completed");
    }
    restarted.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn restored_leases_are_bounded_by_leases_total() {
    // Two durable leases at the restart, and a runtime that holds one lease at most: one is
    // restored, the other is unknown, as without the capability.
    let dir = tempfile::tempdir().unwrap();
    let store = sqlite(&dir);
    let server = Server::with(json!({}), json!({"store": store})).await;
    announce(&server, true).await;
    let calls = [
        leased_deploy(&server, "r1").await,
        leased_deploy(&server, "r2").await,
    ];
    server.stop().await;

    let restarted = Server::with(
        json!({"limits": {"leases_total": 1}}),
        json!({"store": store}),
    )
    .await;
    let mut renewed = Vec::new();
    for call in &calls {
        let reply = restarted.on_lease(&id_of(call), "renew", None).await;
        renewed.push(outcome(&reply));
    }
    renewed.sort_by_key(|(status, _, _)| *status);
    assert_eq!(
        renewed,
        [
            (200, String::new(), Value::Null),
            (410, "lease_expired".into(), json!("unknown"))
        ]
    );
    restarted.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn another_principal_cannot_reply_to_a_restored_lease() {
    // The mark keeps the principal that held the lease: another principal that may serve the
    // same worker name learns nothing of the lease, and its reply changes nothing.
    let dir = tempfile::tempdir().unwrap();
    let store = sqlite(&dir);
    let server = Server::with(json!({}), json!({"store": store})).await;
    announce(&server, true).await;
    let call = leased_deploy(&server, "r1").await;
    server.stop().await;

    let tokens = tempfile::tempdir().unwrap();
    let other_token = fake_token("other");
    let file = tokens.path().join("other.token");
    std::fs::write(&file, &other_token).unwrap();
    let restarted = Server::with(
        json!({"principals": {"other": {"tokens": [{"file": file}], "workers": [WORKER]}}}),
        json!({"store": store}),
    )
    .await;
    let auth = format!("Bearer {other_token}");
    for (step, body) in [
        ("renew", None),
        ("reply", deployed(&call).map(|body| body.to_string())),
    ] {
        let target = format!("/v1/workers/{WORKER}/leases/{}/{step}", id_of(&call));
        let mut headers = vec![("Authorization", auth.as_str())];
        if body.is_some() {
            headers.push(("Content-Type", "application/json"));
        }
        let reply = send(
            restarted.address,
            "POST",
            &target,
            &headers,
            body.as_deref().map(str::as_bytes),
        )
        .await;
        assert_eq!(
            outcome(&reply),
            (410, "lease_expired".into(), json!("unknown")),
            "{step}"
        );
    }
    // The principal that holds it still can.
    let replied = restarted
        .on_lease(&id_of(&call), "reply", deployed(&call))
        .await;
    assert_eq!(replied.status, 200, "{:?}", replied.json());
    restarted.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restored_lease_of_a_run_cancelled_after_the_restart_closes_as_cancelled() {
    // The run is cancelled after the restart, before anything recovers it: its restored lease
    // closes as the lease of a cancelled run does before a restart, and the place it held is
    // given back.
    let dir = tempfile::tempdir().unwrap();
    let store = sqlite(&dir);
    let server = Server::with(json!({}), json!({"store": store})).await;
    announce(&server, true).await;
    let call = leased_deploy(&server, "r1").await;
    server.stop().await;

    let restarted = Server::with(
        json!({"limits": {"leases_total": 1}}),
        json!({"store": store}),
    )
    .await;
    let lease = id_of(&call);
    let renewed = restarted.on_lease(&lease, "renew", None).await;
    assert_eq!(renewed.status, 200, "{:?}", renewed.json());
    let cancelled = restarted.post("/v1/runs/r1/cancel", json!({})).await;
    assert_eq!(cancelled.status, 200, "{:?}", cancelled.json());
    assert_eq!(restarted.settle("r1").await["status"], "cancelled");
    for (step, body) in [("renew", None), ("reply", deployed(&call)), ("renew", None)] {
        let answered = restarted.on_lease(&lease, step, body).await;
        assert_eq!(
            outcome(&answered),
            (409, "cancelled".into(), Value::Null),
            "{step}: {:?}",
            answered.json()
        );
    }
    // The one lease the runtime holds is free again: the request of another run is leased.
    announce(&restarted, true).await;
    let started = restarted.post("/v1/runs", remote_run("r2", false)).await;
    assert_eq!(started.status, 200, "{:?}", started.json());
    let decide = restarted.leased().await;
    assert_eq!(decide["request"]["run"], "r2", "{decide}");
    restarted.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn renewals_never_extend_a_restored_lease_past_the_tool_deadline() {
    // Nothing reconciles the call (no recovery): a worker that renews its restored lease keeps
    // it up to the run's tool deadline and one lease after the restart, and no longer.
    let dir = tempfile::tempdir().unwrap();
    let store = sqlite(&dir);
    let server = Server::with(json!({}), json!({"store": store})).await;
    announce(&server, true).await;
    let call = leased_deploy_within(&server, "r1", 2_000).await;
    server.stop().await;

    let restarted = Server::with(json!({"lease_ms": 1_000}), json!({"store": store})).await;
    let began = Instant::now();
    let lease = id_of(&call);
    let mut least = u64::MAX;
    let ended = loop {
        let renewed = restarted.on_lease(&lease, "renew", None).await;
        if renewed.status != 200 {
            break outcome(&renewed);
        }
        let left = renewed.json()["expires_in_ms"]
            .as_u64()
            .expect("expires_in_ms");
        assert!(left <= 1_000, "{left}");
        least = least.min(left);
        assert!(
            began.elapsed() < Duration::from_secs(10),
            "renewals extend a restored lease without end"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(ended, (410, "lease_expired".into(), json!("expired")));
    assert!(least < 1_000, "no renewal was cut at the cap: {least}");
    assert!(
        began.elapsed() >= Duration::from_millis(2_000),
        "expired before its cap: {:?}",
        began.elapsed()
    );
    restarted.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn restored_leases_that_ended_are_forgotten_unless_their_reply_may_still_be_taken() {
    // Without recovery, nothing takes what a restored lease ends with at once. `r1` is never
    // renewed and expires; `r2` is answered and its run cancelled: both are forgotten. `r3` is
    // answered and its run still waits for a recovery: its reply is kept for it.
    let dir = tempfile::tempdir().unwrap();
    let store = sqlite(&dir);
    let server = Server::with(json!({}), json!({"store": store})).await;
    announce(&server, true).await;
    let calls = [
        leased_deploy(&server, "r1").await,
        leased_deploy(&server, "r2").await,
        leased_deploy(&server, "r3").await,
    ];
    server.stop().await;

    let restarted = Server::with(json!({"lease_ms": 500}), json!({"store": store})).await;
    let renewed = restarted.on_lease(&id_of(&calls[0]), "renew", None).await;
    assert_eq!(renewed.status, 200, "{:?}", renewed.json());
    for call in &calls[1..] {
        let replied = restarted
            .on_lease(&id_of(call), "reply", deployed(call))
            .await;
        assert_eq!(replied.status, 200, "{:?}", replied.json());
    }
    let cancelled = restarted.post("/v1/runs/r2/cancel", json!({})).await;
    assert_eq!(cancelled.status, 200, "{:?}", cancelled.json());
    let forgotten = (410, String::from("lease_expired"), json!("unknown"));
    let began = Instant::now();
    loop {
        let expired = restarted
            .on_lease(
                &id_of(&calls[0]),
                "delta",
                Some(json!({"v": 1, "id": calls[0]["request"]["id"], "delta": {}})),
            )
            .await;
        let answered = restarted
            .on_lease(&id_of(&calls[1]), "reply", deployed(&calls[1]))
            .await;
        let (expired, answered) = (outcome(&expired), outcome(&answered));
        if expired == forgotten && answered == forgotten {
            break;
        }
        assert!(
            began.elapsed() < Duration::from_secs(10),
            "never forgotten: {expired:?} {answered:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let kept = restarted
        .on_lease(&id_of(&calls[2]), "reply", deployed(&calls[2]))
        .await;
    assert_eq!(
        outcome(&kept),
        (410, "lease_expired".into(), json!("answered"))
    );
    announce(&restarted, true).await;
    let resumed = restarted.post("/v1/runs/r3/resume", json!({})).await;
    assert_eq!(resumed.status, 200, "{:?}", resumed.json());
    finish_after_call(&restarted, "r3", |event| {
        assert_eq!(event["value"], "deployed", "{event}");
    })
    .await;
    restarted.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restored_lease_closed_at_the_reconciliation_deadline_says_deadline_exceeded() {
    // The recovery reconciles the call with the run's tool deadline; when it stops waiting there,
    // the worker learns that the deadline passed, as for a live lease, not that it was cancelled.
    let dir = tempfile::tempdir().unwrap();
    let store = sqlite(&dir);
    let server = Server::with(json!({}), json!({"store": store})).await;
    announce(&server, true).await;
    let call = leased_deploy_within(&server, "r1", 2_000).await;
    server.stop().await;

    let restarted = Server::with(json!({}), json!({"store": store, "recover": true})).await;
    announce(&restarted, true).await;
    let lease = id_of(&call);
    let began = Instant::now();
    let closed = loop {
        let renewed = restarted.on_lease(&lease, "renew", None).await;
        if renewed.status != 200 {
            break renewed;
        }
        assert!(
            began.elapsed() < Duration::from_secs(10),
            "the reconciliation never stopped waiting"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(
        outcome(&closed),
        (504, "deadline_exceeded".into(), Value::Null),
        "{:?}",
        closed.json()
    );
    assert_eq!(closed.data()["deadline_ms"], 2_000, "{:?}", closed.json());
    let reconciled = restarted.wait_event("r1", "effect.reconciled").await;
    assert_eq!(reconciled["outcome"], "unknown", "{reconciled}");
    finish_after_call(&restarted, "r1", |event| {
        assert_eq!(event["error"]["code"], "unknown_outcome", "{event}");
    })
    .await;
    restarted.stop().await;
}

/// A runtime on `store` instead of the store its settings name.
async fn serve_on(store: Arc<dyn Store>, http: Value, extra: Value) -> Server {
    Server::with_options(http, extra, move |options| options.with_store(store)).await
}

/// The settings of the runtimes of the crash cases: a run's ownership lease of 300 ms, so that
/// the runtime that serves the store after the crash takes the run over soon.
fn crash_settings(recover: bool) -> Value {
    json!({"lease_ms": 300, "recover": recover})
}

/// The durable events of `run` of the type `kind` in `store`.
async fn stored(store: &MemoryStore, run: &str, kind: &str) -> Vec<Value> {
    let events = store
        .events(&run.parse().unwrap(), 0, 1000)
        .await
        .expect("the events of the run");
    events
        .into_iter()
        .map(|event| serde_json::to_value(event).unwrap())
        .filter(|event| event["type"] == kind)
        .collect()
}

/// Whether the mark `x-lease/<call>` of `run` is stored.
async fn marked(store: &MemoryStore, run: &str, call: &str) -> bool {
    store
        .artifact(&run.parse().unwrap(), &format!("x-lease/{call}"))
        .await
        .expect("the store answers")
        .is_some()
}

/// The number of store writes up to the mark `x-lease/<call>` of the call of `ci.deploy`
/// (inclusive), counted on a run that does not fail.
async fn writes_to_the_mark() -> usize {
    let inner = Arc::new(MemoryStore::new());
    let counting = Arc::new(FaultyStore::counting(inner.clone()));
    let server = serve_on(counting.clone(), json!({}), crash_settings(false)).await;
    announce(&server, true).await;
    let call = leased_deploy(&server, "r1").await;
    let writes = counting.writes();
    let id = call["request"]["id"].as_str().unwrap();
    assert!(
        marked(&inner, "r1", id).await,
        "no mark after {writes} writes"
    );
    server.stop().await;
    writes
}

/// After the crash, a second runtime serves the store and recovers the run: the call of
/// `ci.deploy` is never leased again, the run decides once more after it, and `check` sees the
/// event of that decide.
async fn recovered_once(inner: Arc<MemoryStore>, durable: bool, check: impl Fn(&Value)) {
    // The ownership lease of the runtime that crashed runs out.
    tokio::time::sleep(Duration::from_millis(400)).await;
    let restarted = serve_on(
        inner.clone(),
        json!({"lease_ms": 300}),
        crash_settings(true),
    )
    .await;
    announce(&restarted, durable).await;
    let next = restarted.leased().await;
    assert_eq!(
        next["request"]["op"], "decide",
        "the call was leased again: {next}"
    );
    check(&next["request"]["event"]);
    let reply = restarted
        .on_lease(
            &id_of(&next),
            "reply",
            Some(decision(
                &next["request"],
                json!({"type": "finish", "output": "done"}),
            )),
        )
        .await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    assert_eq!(restarted.settle("r1").await["status"], "completed");
    let started = stored(&inner, "r1", "tool.started").await;
    assert_eq!(started.len(), 1, "{started:?}");
    restarted.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_crash_after_the_mark_and_before_the_lease_is_unknown_and_never_executed_again() {
    // The mark is stored, then the process dies before the `Lease` reaches the worker: no worker
    // knows the lease. After the restart the call reconciles as `unknown` (a durable lease is
    // restored, nobody renews it, and it expires; without `durable_leases` the mark alone says
    // so), and it is never leased again.
    let mark = writes_to_the_mark().await;
    for durable in [false, true] {
        let inner = Arc::new(MemoryStore::new());
        let faulty = Arc::new(FaultyStore::new(inner.clone(), mark, Fault::Crash));
        let server = serve_on(faulty.clone(), json!({}), crash_settings(false)).await;
        announce(&server, durable).await;
        let started = server.post("/v1/runs", remote_run("r1", false)).await;
        assert_eq!(started.status, 200, "{:?}", started.json());
        let decide = server.leased().await;
        let reply = server
            .on_lease(
                &id_of(&decide),
                "reply",
                Some(decision(
                    &decide["request"],
                    json!({"type": "tool", "name": "ci.deploy", "args": {}}),
                )),
            )
            .await;
        assert_eq!(reply.status, 200, "{:?}", reply.json());
        // The worker asks for the call; the process dies once its mark is stored.
        let nothing = server.lease(1_000).await;
        assert_eq!(nothing.status, 204, "{durable}: {:?}", nothing.json());
        assert!(faulty.tripped(), "{durable}: the store did not fail");
        let call = stored(&inner, "r1", "tool.started").await[0]["call"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(marked(&inner, "r1", &call).await, "{durable}");
        server.stop().await;

        recovered_once(inner.clone(), durable, |event| {
            assert_eq!(event["error"]["code"], "unknown_outcome", "{event}");
        })
        .await;
        let reconciled = stored(&inner, "r1", "effect.reconciled").await;
        assert_eq!(reconciled.len(), 1, "{durable}: {reconciled:?}");
        assert_eq!(reconciled[0]["outcome"], "unknown", "{durable}");
        assert!(stored(&inner, "r1", "tool.completed").await.is_empty());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_crash_between_an_acknowledged_reply_and_its_commit_is_unknown_or_applied_once() {
    // The worker's reply is acknowledged (200), then the process dies at the commit of
    // `tool.completed`. When that commit is lost, the restored lease waits for a reply the worker
    // already sent, expires, and the call is `unknown`; when it took effect, the call completed
    // once. Either way the call is never leased again.
    let mark = writes_to_the_mark().await;
    for fault in [Fault::Fail, Fault::Crash] {
        let inner = Arc::new(MemoryStore::new());
        let faulty = Arc::new(FaultyStore::new(inner.clone(), mark + 1, fault));
        let server = serve_on(faulty.clone(), json!({}), crash_settings(false)).await;
        announce(&server, true).await;
        let call = leased_deploy(&server, "r1").await;
        let replied = server
            .on_lease(&id_of(&call), "reply", deployed(&call))
            .await;
        assert_eq!(replied.status, 200, "{fault:?}: {:?}", replied.json());
        let began = Instant::now();
        while !faulty.tripped() {
            assert!(began.elapsed() < Duration::from_secs(10), "{fault:?}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        server.stop().await;
        let completed = stored(&inner, "r1", "tool.completed").await;
        assert_eq!(
            completed.len(),
            usize::from(fault == Fault::Crash),
            "{fault:?}"
        );

        recovered_once(inner.clone(), true, |event| match fault {
            Fault::Fail => assert_eq!(event["error"]["code"], "unknown_outcome", "{event}"),
            Fault::Crash => assert_eq!(event["value"], "deployed", "{event}"),
        })
        .await;
        let reconciled = stored(&inner, "r1", "effect.reconciled").await;
        let completed = stored(&inner, "r1", "tool.completed").await;
        match fault {
            Fault::Fail => {
                assert_eq!(reconciled.len(), 1, "{reconciled:?}");
                assert_eq!(reconciled[0]["outcome"], "unknown");
                assert!(completed.is_empty(), "{completed:?}");
            }
            Fault::Crash => {
                assert!(reconciled.is_empty(), "{reconciled:?}");
                assert_eq!(completed.len(), 1, "{completed:?}");
            }
        }
    }
}

/// Announce [`WORKER`] with the worker capability `artifacts` (and not `durable_leases`).
async fn announce_artifacts(server: &Server) {
    let reply = server
        .worker_post(
            &format!("/v1/workers/{WORKER}/hello"),
            Some(json!({
                "protocol": {"min": 1, "max": 1},
                "worker": {"name": "test-worker", "version": "0.0.0"},
                "capabilities": ["model", "tool", "finish", "fail", "artifacts"],
                "provides": worker_provides(),
            })),
        )
        .await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
}

/// Start `run` and lease its call of `ci.run`, which is idempotent; the lease.
async fn leased_run_call(server: &Server, run: &str) -> Value {
    let started = server.post("/v1/runs", remote_run(run, false)).await;
    assert_eq!(started.status, 200, "{:?}", started.json());
    let decide = server.leased().await;
    let reply = server
        .on_lease(
            &id_of(&decide),
            "reply",
            Some(decision(
                &decide["request"],
                json!({"type": "tool", "name": "ci.run", "args": {"suite": "unit"}}),
            )),
        )
        .await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    let call = server.leased().await;
    assert_eq!(call["request"]["capability"], "tool:ci.run", "{call}");
    call
}

/// The report a leased call of `ci.run` puts (`artifact_put`, revision 1.4).
fn report() -> Value {
    json!({"kind": "text", "content": "412 cases, 2 failed"})
}

/// Put [`report`] with the lease of `call`.
async fn put_report(server: &Server, call: &Value) -> Reply {
    server
        .worker_post(
            &format!("/v1/workers/{WORKER}/leases/{}/artifacts", id_of(call)),
            Some(report()),
        )
        .await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_crash_at_the_artifact_put_of_a_leased_call_loses_nothing_the_worker_was_told() {
    // Plan section 4.6 for the store write of the lease step `artifact_put` (sections 7.10 and
    // 11.6, revision 1.4): the reply follows the durable write, so a put the store refused
    // (`Fail`) or whose process died after the write (`Crash`) is not answered with a reference.
    // After the restart the idempotent call is leased again, the same put gives the same
    // reference (content addressing), and the run completes with the artifact stored once.
    let (writes, reference) = {
        let inner = Arc::new(MemoryStore::new());
        let counting = Arc::new(FaultyStore::counting(inner.clone()));
        let server = serve_on(counting.clone(), json!({}), crash_settings(false)).await;
        announce_artifacts(&server).await;
        let call = leased_run_call(&server, "r1").await;
        let put = put_report(&server, &call).await;
        assert_eq!(put.status, 200, "{:?}", put.json());
        let writes = counting.writes();
        server.stop().await;
        (writes, put.json()["ref"].as_str().unwrap().to_owned())
    };
    for fault in [Fault::Fail, Fault::Crash] {
        let inner = Arc::new(MemoryStore::new());
        let faulty = Arc::new(FaultyStore::new(inner.clone(), writes, fault));
        let server = serve_on(faulty.clone(), json!({}), crash_settings(false)).await;
        announce_artifacts(&server).await;
        let call = leased_run_call(&server, "r1").await;
        let put = put_report(&server, &call).await;
        assert!(faulty.tripped(), "{fault:?}: the store did not fail");
        assert_eq!(
            (put.status, put.code()),
            (500, "internal".into()),
            "{fault:?}: {:?}",
            put.json()
        );
        let stored_report = inner
            .artifact(&"r1".parse().unwrap(), &reference)
            .await
            .unwrap();
        assert_eq!(stored_report.is_some(), fault == Fault::Crash, "{fault:?}");
        server.stop().await;

        // The ownership lease of the runtime that crashed runs out.
        tokio::time::sleep(Duration::from_millis(400)).await;
        let restarted = serve_on(
            inner.clone(),
            json!({"lease_ms": 300}),
            crash_settings(true),
        )
        .await;
        announce_artifacts(&restarted).await;
        let again = restarted.leased().await;
        assert_eq!(
            again["request"]["capability"], "tool:ci.run",
            "{fault:?}: {again}"
        );
        let put = put_report(&restarted, &again).await;
        assert_eq!(put.status, 200, "{fault:?}: {:?}", put.json());
        assert_eq!(put.json()["ref"], reference.as_str(), "{fault:?}");
        let reply = restarted
            .on_lease(
                &id_of(&again),
                "reply",
                Some(json!({"v": 1, "id": again["request"]["id"], "value": {"report": reference}})),
            )
            .await;
        assert_eq!(reply.status, 200, "{fault:?}: {:?}", reply.json());
        finish_after_call(&restarted, "r1", |event| {
            assert_eq!(event["value"]["report"], reference.as_str(), "{event}");
        })
        .await;
        let record = inner
            .artifact(&"r1".parse().unwrap(), &reference)
            .await
            .unwrap()
            .expect("the report is stored");
        assert_eq!(record.content, b"412 cases, 2 failed", "{fault:?}");
        restarted.stop().await;
    }
}
