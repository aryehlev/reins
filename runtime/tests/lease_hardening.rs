//! Attacks on remote-worker leases (protocol section 11.6): answers that race the expiry of
//! their lease, concurrent and duplicate answers, workers that compete for one request,
//! answers on another worker's lease, the bounds of the lease table, and calls of tools that
//! are not idempotent, which must never be leased twice.

mod support;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use support::http::*;

/// Start `params`, which must succeed.
async fn start(server: &Server, params: Value) {
    let started = server.post("/v1/runs", params).await;
    assert_eq!(started.status, 200, "{:?}", started.json());
}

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

/// `(status, code, data.reason)` of a reply.
fn outcome(reply: &Reply) -> (u16, String, Value) {
    if reply.status == 200 {
        return (200, String::new(), Value::Null);
    }
    (reply.status, reply.code(), reply.data()["reason"].clone())
}

/// The number of events of `kind` in `run`.
async fn count(server: &Server, run: &str, kind: &str) -> usize {
    server
        .events(run)
        .await
        .iter()
        .filter(|event| event["type"] == kind)
        .count()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reply_at_the_moment_its_lease_expires_answers_once_or_not_at_all() {
    let server = Server::with(json!({"lease_ms": 100}), json!({})).await;
    server.announce(worker_provides()).await;
    let mut seen = BTreeSet::new();
    for attempt in 0..40u64 {
        let run = format!("x{attempt}");
        start(&server, remote_run(&run, false)).await;
        let lease = server.leased().await;
        assert_eq!(lease["request"]["run"], run.as_str());
        // Around the expiry: from a little before to a little after.
        tokio::time::sleep(Duration::from_millis(80 + (attempt % 8) * 7)).await;
        let finish = json!({"type": "finish", "output": attempt});
        let reply = answer(&server, &lease, finish.clone()).await;
        let (status, code, reason) = outcome(&reply);
        seen.insert(status);
        match status {
            200 => {
                // Answered: never offered again.
                let next = server.lease(0).await;
                assert_eq!(next.status, 204, "{run}: answered and leased again");
            }
            410 => {
                assert_eq!((code.as_str(), reason), ("lease_expired", json!("expired")));
                // Expired: offered again with its ID, and answered by the new lease.
                let again = server.leased().await;
                assert_eq!(again["request"]["id"], lease["request"]["id"], "{run}");
                let reply = answer(&server, &again, finish).await;
                assert_eq!(reply.status, 200, "{run}: {:?}", reply.json());
            }
            other => panic!("{run}: {other} {code} {reason}"),
        }
        let result = server.settle(&run).await;
        assert_eq!(result["status"], "completed", "{run}: {result}");
        assert_eq!(result["output"], json!(attempt));
        assert_eq!(count(&server, &run, "step.decided").await, 1, "{run}");
    }
    assert!(seen.contains(&200), "no answer beat the expiry: {seen:?}");
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_answers_to_one_lease_are_taken_once() {
    let server = Arc::new(Server::with(json!({"lease_ms": 60000}), json!({})).await);
    server.announce(worker_provides()).await;
    for attempt in 0..10 {
        let run = format!("c{attempt}");
        start(&server, remote_run(&run, false)).await;
        let lease = server.leased().await;
        let mut answers = Vec::new();
        for copy in 0..6 {
            let server = server.clone();
            let lease = lease.clone();
            answers.push(tokio::spawn(async move {
                let action = json!({"type": "finish", "output": copy});
                outcome(&answer(&server, &lease, action).await)
            }));
        }
        let mut outcomes = Vec::new();
        for answer in answers {
            outcomes.push(answer.await.unwrap());
        }
        let taken = outcomes.iter().filter(|outcome| outcome.0 == 200).count();
        assert_eq!(taken, 1, "{outcomes:?}");
        assert!(
            outcomes.iter().all(|outcome| outcome.0 == 200
                || *outcome == (410, "lease_expired".into(), json!("answered"))),
            "{outcomes:?}"
        );
        let result = server.settle(&run).await;
        assert_eq!(result["status"], "completed");
        assert_eq!(count(&server, &run, "step.decided").await, 1);
    }
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn workers_that_race_for_requests_each_get_a_different_one() {
    let server = Arc::new(Server::with(json!({"lease_ms": 60000}), json!({})).await);
    server.announce(worker_provides()).await;
    for round in 0..3 {
        // Twelve workers wait; five requests arrive at once.
        let mut waiting = Vec::new();
        for _ in 0..12 {
            let server = server.clone();
            waiting.push(tokio::spawn(async move { server.lease(3000).await }));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        let mut starts = Vec::new();
        for index in 0..5 {
            let server = server.clone();
            starts.push(tokio::spawn(async move {
                start(&server, remote_run(&format!("w{round}-{index}"), false)).await;
            }));
        }
        for started in starts {
            started.await.unwrap();
        }
        let mut granted = Vec::new();
        for lease in waiting {
            let reply = lease.await.unwrap();
            match reply.status {
                200 => granted.push(reply.json()),
                204 => {}
                other => panic!("lease answered {other}: {:?}", reply.json()),
            }
        }
        // Requests not leased by the waiting workers are leased now.
        while granted.len() < 5 {
            granted.push(server.leased().await);
        }
        let runs: BTreeSet<String> = granted
            .iter()
            .map(|lease| lease["request"]["run"].as_str().unwrap().to_owned())
            .collect();
        let leases: BTreeSet<String> = granted.iter().map(id_of).collect();
        assert_eq!(runs.len(), 5, "each request went to exactly one worker");
        assert_eq!(leases.len(), 5);
        assert_eq!(server.lease(0).await.status, 204, "nothing is left");
        for lease in &granted {
            let reply = answer(&server, lease, json!({"type": "finish", "output": null})).await;
            assert_eq!(reply.status, 200);
        }
    }
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lease_is_answered_only_under_its_worker_name() {
    let dir = tempfile::tempdir().unwrap();
    let token = fake_token("other");
    let file = dir.path().join("other.token");
    std::fs::write(&file, &token).unwrap();
    let server = Server::with(
        json!({"lease_ms": 60000, "principals": {"other": {"tokens": [{"file": file}],
            "workers": ["other-worker"]}}}),
        json!({}),
    )
    .await;
    server.announce(worker_provides()).await;
    let other_auth = format!("Bearer {token}");
    let other = |target: String, body: Option<Value>| {
        let auth = other_auth.clone();
        let address = server.address;
        async move {
            let body = body.map(|body| body.to_string());
            let mut headers = vec![("Authorization", auth.as_str())];
            if body.is_some() {
                headers.push(("Content-Type", "application/json"));
            }
            let reply = send(
                address,
                "POST",
                &target,
                &headers,
                body.as_deref().map(str::as_bytes),
            )
            .await;
            reply.assert_protocol();
            reply
        }
    };
    let announced = other(
        "/v1/workers/other-worker/hello".to_owned(),
        Some(json!({"protocol": {"min": 1, "max": 1},
            "worker": {"name": "other", "version": "0"}, "capabilities": [],
            "provides": worker_provides()})),
    )
    .await;
    assert_eq!(announced.status, 200, "{:?}", announced.json());
    start(&server, remote_run("o1", false)).await;
    let lease = server.leased().await;
    let lease_id = id_of(&lease);
    let reply = decision(
        &lease["request"],
        json!({"type": "finish", "output": "other"}),
    );
    // Under the other worker name the lease is unknown, for every step.
    for step in ["reply", "delta", "renew"] {
        let body = (step != "renew").then(|| reply.clone());
        let answered = other(
            format!("/v1/workers/other-worker/leases/{lease_id}/{step}"),
            body,
        )
        .await;
        assert_eq!(
            outcome(&answered),
            (410, "lease_expired".into(), json!("unknown")),
            "{step}"
        );
        // And the other principal may not use the lease's own worker name.
        let refused = other(
            format!("/v1/workers/{WORKER}/leases/{lease_id}/{step}"),
            (step != "renew").then(|| reply.clone()),
        )
        .await;
        assert_eq!(
            outcome(&refused),
            (401, "unauthorized".into(), json!("not_permitted")),
            "{step}"
        );
    }
    // The lease is still active and its worker answers it.
    let answered = answer(&server, &lease, json!({"type": "finish", "output": "mine"})).await;
    assert_eq!(answered.status, 200, "{:?}", answered.json());
    let result = server.settle("o1").await;
    assert_eq!(result["output"], "mine");
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_lease_table_is_bounded_in_total() {
    let dir = tempfile::tempdir().unwrap();
    let token = fake_token("second");
    let file = dir.path().join("second.token");
    std::fs::write(&file, &token).unwrap();
    let server = Server::with(
        json!({"lease_ms": 60000, "limits": {"leases_total": 2},
            "principals": {"second": {"tokens": [{"file": file}], "workers": [WORKER]}}}),
        json!({}),
    )
    .await;
    server.announce(worker_provides()).await;
    for index in 0..3 {
        start(&server, remote_run(&format!("t{index}"), false)).await;
    }
    let first = server.leased().await;
    let second = server.leased().await;
    // The other principal holds nothing, but the runtime holds as many leases as it may.
    let auth = format!("Bearer {token}");
    let busy = send(
        server.address,
        "POST",
        &format!("/v1/workers/{WORKER}/lease"),
        &[("Authorization", &auth)],
        None,
    )
    .await;
    assert_eq!(busy.status, 204);
    assert_eq!(busy.header("retry-after"), Some("1"));
    // An answer gives a place back.
    let reply = answer(&server, &first, json!({"type": "finish", "output": 1})).await;
    assert_eq!(reply.status, 200);
    let granted = send(
        server.address,
        "POST",
        &format!("/v1/workers/{WORKER}/lease"),
        &[("Authorization", &auth)],
        None,
    )
    .await;
    assert_eq!(granted.status, 200);
    let third = granted.json();
    for lease in [&second, &third] {
        let reply = answer(&server, lease, json!({"type": "finish", "output": 2})).await;
        assert_eq!(reply.status, 200);
    }
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_of_a_tool_that_is_not_idempotent_is_never_leased_twice() {
    // Renewals race the expiry of the lease of each call; whichever wins, the call is leased
    // once: kept by the renewal, or failed as unknown by the expiry.
    let server = Server::with(json!({"lease_ms": 100}), json!({})).await;
    server.announce(worker_provides()).await;
    let mut calls = BTreeSet::new();
    let mut kept = 0;
    for attempt in 0..30u64 {
        let run = format!("n{attempt}");
        start(&server, remote_run(&run, false)).await;
        let decide = server.leased().await;
        let reply = answer(
            &server,
            &decide,
            json!({"type": "tool", "name": "ci.deploy", "args": {"attempt": attempt}}),
        )
        .await;
        assert_eq!(reply.status, 200);
        let call = server.leased().await;
        assert_eq!(call["request"]["op"], "invoke", "{run}: {call}");
        assert!(
            calls.insert((
                run.clone(),
                call["request"]["id"].as_str().unwrap().to_owned()
            )),
            "{run}: the call was leased twice"
        );
        tokio::time::sleep(Duration::from_millis(80 + (attempt % 8) * 7)).await;
        let renewed = server.on_lease(&id_of(&call), "renew", None).await;
        if renewed.status == 200 {
            kept += 1;
            let reply = server
                .on_lease(
                    &id_of(&call),
                    "reply",
                    Some(json!({"v": 1, "id": call["request"]["id"], "value": "deployed"})),
                )
                .await;
            let (status, _, reason) = outcome(&reply);
            assert!(
                status == 200 || (status == 410 && reason == "expired"),
                "{:?}",
                reply.json()
            );
        } else {
            assert_eq!(
                outcome(&renewed),
                (410, "lease_expired".into(), json!("expired"))
            );
        }
        // Whatever happened, the controller is asked next, and never the call again.
        let next = server.leased().await;
        assert_eq!(next["request"]["op"], "decide", "{run}: {next}");
        assert_eq!(next["request"]["run"], run.as_str());
        let event = &next["request"]["event"];
        assert!(
            event["value"] == "deployed" || event["error"]["code"] == "unknown_outcome",
            "{event}"
        );
        let reply = answer(&server, &next, json!({"type": "finish", "output": null})).await;
        assert_eq!(reply.status, 200);
        server.settle(&run).await;
        let started = count(&server, &run, "tool.started").await;
        assert_eq!(started, 1, "{run}");
    }
    assert!(kept > 0, "no renewal beat the expiry");
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_too_large_for_a_lease_fails_and_is_never_leased() {
    // A decide reply of the largest size may name a tool call whose `invoke`, with its lease
    // around it, no longer fits in a body: as on a pipe, the call fails instead of being sent.
    let server = Server::start().await;
    server.announce(worker_provides()).await;
    start(&server, remote_run("huge", false)).await;
    let decide = server.leased().await;
    let max = reins_protocol::http::MAX_BODY_BYTES;
    let mut reply = decision(
        &decide["request"],
        json!({"type": "tool", "name": "ci.run", "args": {"log": ""}}),
    );
    let frame = reply.to_string().len();
    reply["action"]["args"]["log"] = json!("x".repeat(max - frame));
    assert_eq!(reply.to_string().len(), max);
    let answered = server.on_lease(&id_of(&decide), "reply", Some(reply)).await;
    assert_eq!(answered.status, 200, "{:?}", answered.json());
    // The next request leased is the controller's, told that the call failed; the call itself
    // is never offered (and so never offered again after an expiry).
    let mut leased = Vec::new();
    loop {
        let reply = server.lease(2000).await;
        assert!(
            reply.body.len() <= max,
            "a lease of {} bytes",
            reply.body.len()
        );
        match reply.status {
            200 => {
                let lease = reply.json();
                assert_eq!(
                    lease["request"]["op"], "decide",
                    "{}",
                    lease["request"]["op"]
                );
                leased.push(lease);
                break;
            }
            204 => {}
            other => panic!("lease answered {other}: {:?}", reply.json()),
        }
        assert!(leased.len() < 10, "nothing was leased");
    }
    let next = &leased[0];
    let event = &next["request"]["event"];
    assert_eq!(event["error"]["code"], "internal", "{event}");
    let reply = answer(
        &server,
        next,
        json!({"type": "finish", "output": "gave up"}),
    )
    .await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    let result = server.settle("huge").await;
    assert_eq!(result["status"], "completed", "{result}");
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restart_with_a_live_lease_and_stream_loses_and_repeats_nothing() {
    // A call of a tool that is not idempotent is leased and an event stream is open when the
    // runtime stops; a new process on the same store must not lease the call again, and the
    // stream resumed with `Last-Event-ID` must continue exactly where it stopped.
    let dir = tempfile::tempdir().unwrap();
    let store = format!("sqlite:{}", dir.path().join("runs.db").display());
    let server = Server::with(json!({}), json!({"store": store})).await;
    server.announce(worker_provides()).await;
    start(&server, remote_run("r", false)).await;
    let mut stream = server.stream("/v1/runs/r/events?after=0", &[]).await;
    let decide = server.leased().await;
    let reply = answer(
        &server,
        &decide,
        json!({"type": "tool", "name": "ci.deploy", "args": {}}),
    )
    .await;
    assert_eq!(reply.status, 200);
    let call = server.leased().await;
    assert_eq!(call["request"]["op"], "invoke");
    let mut ids = Vec::new();
    let mut started = false;
    for _ in 0..100 {
        let message = stream.next(EXCHANGE).await.expect("the call's events");
        if let Some(id) = message.id {
            ids.push(id.parse::<u64>().unwrap());
        }
        if message.event.as_deref() == Some("tool.started") {
            started = true;
            break;
        }
    }
    assert!(started, "the stream showed the call: {ids:?}");
    server.stop().await;
    let _ = stream.rest(EXCHANGE).await;
    assert!(stream.ended());

    let restarted = Server::with(json!({}), json!({"store": store, "recover": true})).await;
    let old = restarted
        .on_lease(
            &id_of(&call),
            "reply",
            Some(json!({"v": 1, "id": call["request"]["id"], "value": "deployed"})),
        )
        .await;
    assert_eq!(old.status, 410, "{:?}", old.json());
    restarted.announce(worker_provides()).await;
    let last = ids.last().copied().unwrap();
    let mut resumed = restarted
        .stream(
            "/v1/runs/r/events?after=0",
            &[("Last-Event-ID", &last.to_string())],
        )
        .await;
    let next = restarted.leased().await;
    assert_eq!(
        next["request"]["op"], "decide",
        "the call was leased again: {next}"
    );
    assert_eq!(
        next["request"]["event"]["error"]["code"], "unknown_outcome",
        "{}",
        next["request"]["event"]
    );
    let reply = answer(
        &restarted,
        &next,
        json!({"type": "finish", "output": "done"}),
    )
    .await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    for message in resumed.rest(EXCHANGE).await {
        if let Some(id) = message.id {
            ids.push(id.parse::<u64>().unwrap());
        }
    }
    assert!(resumed.ended());
    let logged: Vec<u64> = restarted
        .events("r")
        .await
        .iter()
        .filter(|event| event.get("ephemeral") != Some(&Value::Bool(true)))
        .map(|event| event["seq"].as_u64().unwrap())
        .collect();
    assert_eq!(ids, logged, "the stream across the restart");
    assert_eq!(count(&restarted, "r", "tool.started").await, 1);
    restarted.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_racing_a_reply_and_a_renewal_leaves_one_outcome() {
    let server = Arc::new(Server::start().await);
    server.announce(worker_provides()).await;
    for attempt in 0..20u64 {
        let run = format!("c{attempt}");
        start(&server, remote_run(&run, false)).await;
        let decide = server.leased().await;
        let reply = answer(
            &server,
            &decide,
            json!({"type": "tool", "name": "ci.run", "args": {}}),
        )
        .await;
        assert_eq!(reply.status, 200);
        let call = server.leased().await;
        assert_eq!(call["request"]["op"], "invoke");
        let lease = id_of(&call);
        let body = json!({"v": 1, "id": call["request"]["id"], "value": "green"});
        let (first, second, third) = (server.clone(), server.clone(), server.clone());
        let (cancel_run, reply_lease, renew_lease) = (run.clone(), lease.clone(), lease.clone());
        let cancelling = tokio::spawn(async move {
            first
                .post(
                    &format!("/v1/runs/{cancel_run}/cancel"),
                    json!({"reason": "race"}),
                )
                .await
        });
        let replying =
            tokio::spawn(async move { second.on_lease(&reply_lease, "reply", Some(body)).await });
        let renewing =
            tokio::spawn(async move { third.on_lease(&renew_lease, "renew", None).await });
        let cancelled = cancelling.await.unwrap();
        assert_eq!(cancelled.status, 200, "{:?}", cancelled.json());
        for step in [replying.await.unwrap(), renewing.await.unwrap()] {
            let (status, code, reason) = outcome(&step);
            let closed = status == 409 && code == "cancelled" && step.data()["lease"] == *lease;
            assert!(
                status == 200
                    || closed
                    || (status == 410 && code == "lease_expired" && reason == "answered"),
                "{run}: {status} {code} {:?}",
                step.json()
            );
        }
        // Whatever won, the lease is over and the run is cancelled, with at most one result of
        // the call.
        let after = server.on_lease(&lease, "renew", None).await;
        assert!(matches!(after.status, 409 | 410), "{:?}", after.json());
        assert_eq!(server.settle(&run).await["status"], "cancelled");
        assert!(count(&server, &run, "tool.completed").await <= 1);
        let next = server.lease(0).await;
        assert_eq!(
            next.status, 204,
            "{run}: a request of a cancelled run was leased"
        );
    }
    server.stop().await;
}
