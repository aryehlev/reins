//! The HTTP binding (protocol section 11) end to end over loopback: every host operation, the
//! status table, authentication, the limits, long polls and event streams. Remote workers have
//! their own file, `tests/remote_workers.rs`.

mod support;

use std::sync::Arc;
#[allow(unused_imports)]
use std::time::{Duration, Instant};

use reins_core::store::{ArtifactRecord, MemoryStore, Store};
use reins_protocol::common::ArtifactKind;
use serde_json::{json, Value};
use support::http::*;
use support::wire::run_id;
use tokio::io::AsyncReadExt;

/// A run with a remote controller that is waiting for its first decision, with nothing leased.
async fn idle_run(server: &Server, run: &str) {
    server.announce(worker_provides()).await;
    let started = server.post("/v1/runs", remote_run(run, true)).await;
    assert_eq!(started.status, 200, "{:?}", started.json());
}

/// Lease the next request and answer the decide request with `action`.
async fn decide(server: &Server, action: Value) -> Value {
    let lease = server.leased().await;
    let request = &lease["request"];
    assert_eq!(request["op"], "decide", "{lease}");
    let reply = server
        .on_lease(
            lease["lease"].as_str().unwrap(),
            "reply",
            Some(decision(request, action)),
        )
        .await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    assert_eq!(reply.json(), json!({}));
    lease
}

#[tokio::test(flavor = "multi_thread")]
async fn every_host_operation_answers_over_http() {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let shared = store.clone();
    let server = Server::with_options(json!({}), json!({}), move |options| {
        options.with_store(shared)
    })
    .await;
    server.announce(worker_provides()).await;

    // start, and start again.
    let started = server.post("/v1/runs", remote_run("r1", true)).await;
    assert_eq!(started.status, 200, "{:?}", started.json());
    assert_eq!(started.json()["run"], "r1");
    let again = server.post("/v1/runs", remote_run("r1", true)).await;
    assert_eq!((again.status, again.code()), (409, "conflict".into()));
    assert_eq!(again.data()["reason"], "run_exists");

    // The controller calls a tool, which the policy defers to an approval.
    decide(
        &server,
        json!({"type": "tool", "name": "ci.run", "args": {"suite": "unit"}}),
    )
    .await;
    let approval = server.wait_event("r1", "approval.requested").await;
    let request = approval["id"].as_str().unwrap().to_owned();
    let result = server.settle("r1").await;
    assert_eq!(result["status"], "awaiting_approval", "{result}");

    // signal.
    let signal = server
        .post("/v1/runs/r1/signal", json!({"input": {"note": "be brief"}}))
        .await;
    assert_eq!(signal.status, 200, "{:?}", signal.json());
    let with_run = server
        .post("/v1/runs/r1/signal", json!({"run": "r1", "input": {}}))
        .await;
    assert_eq!(with_run.data()["path"], "/run", "{:?}", with_run.json());

    // resolve: the identity is the principal's.
    let target = format!("/v1/runs/r1/requests/{request}/resolve");
    let wrong = server
        .post(&target, json!({"response": {"value": {"branch": "main"}}}))
        .await;
    assert_eq!(wrong.status, 422, "{:?}", wrong.json());
    assert_eq!(wrong.data()["stage"], "response");
    let resolved = server
        .post(&target, json!({"response": {"decision": "allow"}}))
        .await;
    assert_eq!(resolved.status, 200, "{:?}", resolved.json());
    assert_eq!(resolved.json()["request"], request.as_str());
    let twice = server
        .post(&target, json!({"response": {"decision": "allow"}}))
        .await;
    assert_eq!(twice.code(), "already_resolved", "{:?}", twice.json());
    let otherwise = server
        .post(&target, json!({"response": {"decision": "deny"}}))
        .await;
    assert_eq!(
        otherwise.code(),
        "request_not_pending",
        "{:?}",
        otherwise.json()
    );
    assert_eq!(otherwise.data()["state"], "resolved");
    let unknown = server
        .post(
            "/v1/runs/r1/requests/req_99/resolve",
            json!({"response": {"decision": "deny"}}),
        )
        .await;
    assert_eq!(unknown.status, 404, "{:?}", unknown.json());
    let recorded = server.wait_event("r1", "approval.resolved").await;
    assert_eq!(recorded["identity"], "host", "{recorded}");

    // The tool call is leased to the worker and answered.
    let lease = server.leased().await;
    let invoke = &lease["request"];
    assert_eq!(invoke["op"], "invoke", "{lease}");
    assert_eq!(invoke["capability"], "tool:ci.run", "{lease}");
    let reply = server
        .on_lease(
            lease["lease"].as_str().unwrap(),
            "reply",
            Some(json!({"v": 1, "id": invoke["id"], "value": {"passed": true}})),
        )
        .await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());

    // The next decision sees the tool's value and the signal, and finishes.
    let lease = decide(&server, json!({"type": "finish", "output": "done"})).await;
    assert_eq!(lease["request"]["event"]["type"], "tool", "{lease}");
    assert_eq!(
        lease["request"]["signals"][0]["input"],
        json!({"note": "be brief"}),
        "{lease}"
    );
    let result = server.settle("r1").await;
    assert_eq!(result["status"], "completed", "{result}");
    assert_eq!(result["output"], "done", "{result}");

    // events: pages and their cursor.
    let page = server.get("/v1/runs/r1/events?after=0&limit=1").await;
    let page = page.json();
    assert_eq!(page["events"].as_array().unwrap().len(), 1, "{page}");
    assert_eq!(page["events"][0]["type"], "run.started", "{page}");
    let next = page["next"].as_u64().unwrap();
    let rest = server
        .get(&format!("/v1/runs/r1/events?after={next}&limit=1000"))
        .await
        .json();
    assert!(rest["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|event| event["type"] == "run.completed"));
    let missing = server.get("/v1/runs/r1/events").await;
    assert_eq!(missing.data()["path"], "/after");

    // resume, signal and cancel of a final run.
    let resumed = server.post("/v1/runs/r1/resume", json!({})).await;
    assert_eq!(resumed.status, 200, "{:?}", resumed.json());
    assert_eq!(resumed.json()["status"], "completed");
    let late = server
        .post("/v1/runs/r1/signal", json!({"input": {}}))
        .await;
    assert_eq!(late.status, 409, "{:?}", late.json());
    assert_eq!(late.data()["reason"], "run_final");
    let cancel = server.post("/v1/runs/r1/cancel", json!({})).await;
    assert_eq!(cancel.status, 200, "{:?}", cancel.json());
    assert_eq!(
        cancel.json()["status"],
        "completed",
        "a final run stays as it is"
    );

    // cancel of a running run, with and without a body.
    idle_run(&server, "r2").await;
    let owned = server.post("/v1/runs/r2/resume", json!({})).await;
    // This process drives r2 already: resume returns its snapshot (`run_owned` is for a run
    // another process drives).
    assert_eq!(owned.status, 200, "{:?}", owned.json());
    assert_eq!(owned.json()["status"], "running");
    let auth = server.host_auth();
    let cancelled = send(
        server.address,
        "POST",
        "/v1/runs/r2/cancel",
        &[("Authorization", &auth)],
        None,
    )
    .await;
    cancelled.assert_protocol();
    assert_eq!(cancelled.status, 200, "{:?}", cancelled.json());
    assert_eq!(server.settle("r2").await["status"], "cancelled");
    let nobody = server.post("/v1/runs/r404/cancel", json!({})).await;
    assert_eq!(nobody.status, 404);
    assert_eq!(nobody.data()["run"], "r404");

    // artifact.
    let artifact = ArtifactRecord::new(ArtifactKind::Text, None, b"0123456789".to_vec());
    let reference = artifact.descriptor.reference.as_str().to_owned();
    store.put_artifact(&run_id("r1"), artifact).await.unwrap();
    let chunk = server
        .get(&format!("/v1/runs/r1/artifacts/{reference}"))
        .await;
    assert_eq!(chunk.status, 200, "{:?}", chunk.json());
    assert_eq!(chunk.json()["content"], "0123456789");
    assert_eq!(chunk.json()["eof"], true);
    let part = server
        .get(&format!(
            "/v1/runs/r1/artifacts/{reference}?offset=2&limit=3"
        ))
        .await
        .json();
    assert_eq!(
        (part["content"].clone(), part["next"].clone()),
        (json!("234"), json!(5))
    );
    let beyond = server
        .get(&format!("/v1/runs/r1/artifacts/{reference}?offset=11"))
        .await;
    assert_eq!(beyond.data()["path"], "/offset", "{:?}", beyond.json());
    let other_run = server
        .get(&format!("/v1/runs/r2/artifacts/{reference}"))
        .await;
    assert_eq!(other_run.status, 404, "{:?}", other_run.json());
    server.stop().await;
}

/// The `WWW-Authenticate` value and `data.reason` of a 401.
fn refusal(reply: &Reply) -> (String, String) {
    assert_eq!(
        reply.status,
        401,
        "{:?}",
        String::from_utf8_lossy(&reply.body)
    );
    reply.assert_protocol();
    (
        reply
            .header("www-authenticate")
            .unwrap_or_default()
            .to_owned(),
        reply.data()["reason"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn authentication_fails_without_a_token_with_a_wrong_one_and_for_another_principal() {
    let server = Server::start().await;
    let address = server.address;
    let host = server.host_auth();
    let worker = server.worker_auth();
    let target = "/v1/runs/r1/result";
    let missing = (
        r#"Bearer realm="reins""#.to_owned(),
        "token_missing".to_owned(),
    );

    // No token, another scheme, a malformed header, a token in the query.
    let none = send(address, "GET", target, &[], None).await;
    assert_eq!(refusal(&none), missing);
    let basic = send(
        address,
        "GET",
        target,
        &[("Authorization", "Basic dXNlcjpwYXNz")],
        None,
    )
    .await;
    assert_eq!(refusal(&basic), missing);
    let two_spaces = format!("Bearer  {}", server.host_token);
    let spaced = send(
        address,
        "GET",
        target,
        &[("Authorization", &two_spaces)],
        None,
    )
    .await;
    assert_eq!(refusal(&spaced), missing);
    let short = send(
        address,
        "GET",
        target,
        &[("Authorization", "Bearer short")],
        None,
    )
    .await;
    assert_eq!(refusal(&short), missing);
    let query = format!("{target}?access_token={}", server.host_token);
    let in_query = send(address, "GET", &query, &[], None).await;
    assert_eq!(refusal(&in_query), missing);
    // Two Authorization headers are a malformed header, whatever they hold.
    let valid = server.host_auth();
    for second in [valid.as_str(), "Bearer short", "Basic dXNlcjpwYXNz"] {
        let doubled = send(
            address,
            "GET",
            target,
            &[("Authorization", &valid), ("Authorization", second)],
            None,
        )
        .await;
        assert_eq!(refusal(&doubled), missing, "{second}");
    }
    // The scheme is case-insensitive.
    let lower = format!("bearer {}", server.host_token);
    let accepted = send(address, "GET", target, &[("Authorization", &lower)], None).await;
    assert_eq!(accepted.status, 404, "{:?}", accepted.json());

    // A token no principal has: a fake one, and the host's with one character changed.
    let mut altered = server.host_token.clone().into_bytes();
    let last = altered.len() - 1;
    altered[last] = if altered[last] == b'0' { b'1' } else { b'0' };
    let altered = format!("Bearer {}", String::from_utf8(altered).unwrap());
    let fake = format!("Bearer {}", fake_token("nobody"));
    for token in [&altered, &fake] {
        let wrong = send(address, "GET", target, &[("Authorization", token)], None).await;
        assert_eq!(
            refusal(&wrong),
            (
                r#"Bearer realm="reins", error="invalid_token""#.to_owned(),
                "token_invalid".to_owned()
            )
        );
        let text = String::from_utf8_lossy(&wrong.body).into_owned();
        assert!(!text.contains(&token[7..]), "the error repeats the token");
    }

    // Authentication comes before everything else: a body too large, another version.
    let huge = send(
        address,
        "POST",
        "/v1/runs",
        &[
            ("Content-Type", "application/json"),
            ("Content-Length", "99999999"),
        ],
        Some(b"{}"),
    )
    .await;
    assert_eq!(refusal(&huge).1, "token_missing");

    // Another principal: the worker on a host operation, the host on a worker operation, the
    // worker on a worker name it does not serve.
    let scope = r#"Bearer realm="reins", error="insufficient_scope""#.to_owned();
    let not_permitted = (scope.clone(), "not_permitted".to_owned());
    let as_worker = send(address, "GET", target, &[("Authorization", &worker)], None).await;
    assert_eq!(refusal(&as_worker), not_permitted);
    let as_host = send(
        address,
        "POST",
        &format!("/v1/workers/{WORKER}/lease"),
        &[("Authorization", &host)],
        None,
    )
    .await;
    assert_eq!(refusal(&as_host), not_permitted);
    let other_name = send(
        address,
        "POST",
        "/v1/workers/gpu-box/lease",
        &[("Authorization", &worker)],
        None,
    )
    .await;
    assert_eq!(refusal(&other_name), not_permitted);
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn resolve_records_the_principal_and_refuses_another_identity_unless_trusted() {
    let dir = tempfile::tempdir().unwrap();
    let trusted_token = fake_token("trusted");
    let trusted_file = dir.path().join("trusted.token");
    std::fs::write(&trusted_file, &trusted_token).unwrap();
    let server = Server::with(
        json!({"principals": {
            "desk": {"tokens": [{"file": trusted_file}], "host": true, "act_for_others": true}
        }}),
        json!({}),
    )
    .await;
    idle_run(&server, "r1").await;
    decide(
        &server,
        json!({"type": "tool", "name": "ci.run", "args": {}}),
    )
    .await;
    let approval = server.wait_event("r1", "approval.requested").await;
    let target = format!(
        "/v1/runs/r1/requests/{}/resolve",
        approval["id"].as_str().unwrap()
    );

    // The host principal may not name another identity; nothing is recorded.
    let refused = server
        .post(
            &target,
            json!({"response": {"decision": "allow", "identity": "user:dana"}}),
        )
        .await;
    assert_eq!(
        refusal(&refused),
        (
            r#"Bearer realm="reins", error="insufficient_scope""#.to_owned(),
            "identity_not_allowed".to_owned()
        )
    );
    assert!(!server
        .events("r1")
        .await
        .iter()
        .any(|event| event["type"] == "approval.resolved"));
    // Its own name is accepted as it is.
    let own = server
        .post(
            &target,
            json!({"response": {"decision": "deny", "identity": "host", "reason": "no"}}),
        )
        .await;
    assert_eq!(own.status, 200, "{:?}", own.json());
    let recorded = server.wait_event("r1", "approval.resolved").await;
    assert_eq!(recorded["identity"], "host");

    // A principal trusted to act for others names the identity it resolves for.
    decide(
        &server,
        json!({"type": "tool", "name": "ci.run", "args": {"again": true}}),
    )
    .await;
    let mut second = None;
    for _ in 0..50 {
        let approvals: Vec<Value> = server
            .events("r1")
            .await
            .into_iter()
            .filter(|event| event["type"] == "approval.requested")
            .collect();
        if approvals.len() == 2 {
            second = Some(approvals[1].clone());
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let second = second.expect("a second approval");
    let auth = format!("Bearer {trusted_token}");
    let body = json!({"response": {"decision": "allow", "identity": "user:dana"}}).to_string();
    let trusted = send(
        server.address,
        "POST",
        &format!(
            "/v1/runs/r1/requests/{}/resolve",
            second["id"].as_str().unwrap()
        ),
        &[
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
        ],
        Some(body.as_bytes()),
    )
    .await;
    trusted.assert_protocol();
    assert_eq!(trusted.status, 200, "{:?}", trusted.json());
    let resolved: Vec<Value> = server
        .events("r1")
        .await
        .into_iter()
        .filter(|event| event["type"] == "approval.resolved")
        .collect();
    assert_eq!(resolved.len(), 2);
    assert_eq!(resolved[1]["identity"], "user:dana");
    server.stop().await;
}

/// A `POST` of the host principal with a raw body and headers of the test's choice.
async fn raw_post(server: &Server, target: &str, headers: &[(&str, &str)], body: &[u8]) -> Reply {
    let auth = server.host_auth();
    let mut all = vec![("Authorization", auth.as_str())];
    all.extend_from_slice(headers);
    let reply = send(server.address, "POST", target, &all, Some(body)).await;
    reply.assert_protocol();
    reply
}

/// A chunked body of `length` bytes, a JSON object.
fn chunked(length: usize) -> Vec<u8> {
    let mut object = b"{\"pad\":\"".to_vec();
    object.resize(length - 2, b'x');
    object.extend_from_slice(b"\"}");
    let mut body = Vec::new();
    for chunk in object.chunks(1 << 20) {
        body.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
        body.extend_from_slice(chunk);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(b"0\r\n\r\n");
    body
}

#[tokio::test(flavor = "multi_thread")]
async fn bodies_are_limited_typed_and_parsed() {
    let server = Server::start().await;
    let json_type = ("Content-Type", "application/json");
    let max = reins_protocol::http::MAX_BODY_BYTES;

    // 16 MiB is accepted (and fails as params: `pad` is no member of start), one more byte is
    // refused, declared or not, and the connection is closed.
    let largest = chunked(max);
    let accepted = raw_post(
        &server,
        "/v1/runs",
        &[json_type, ("Transfer-Encoding", "chunked")],
        &largest,
    )
    .await;
    assert_eq!(accepted.code(), "invalid_message", "{:?}", accepted.json());
    assert_ne!(accepted.data()["reason"], "too_large");
    let larger = chunked(max + 1);
    let refused = raw_post(
        &server,
        "/v1/runs",
        &[json_type, ("Transfer-Encoding", "chunked")],
        &larger,
    )
    .await;
    assert_eq!(
        refused.data(),
        json!({"path": "", "reason": "too_large", "limit": max}),
        "{:?}",
        refused.json()
    );
    assert_eq!(refused.header("connection"), Some("close"));

    // The type: none, another, JSON with a charset, a content coding.
    for (headers, reason) in [
        (vec![], Some("content_type")),
        (vec![("Content-Type", "text/plain")], Some("content_type")),
        (
            vec![("Content-Type", "application/json; charset=latin1")],
            Some("content_type"),
        ),
        (
            vec![json_type, ("Content-Encoding", "gzip")],
            Some("content_type"),
        ),
        (
            vec![("Content-Type", "Application/JSON; charset=UTF-8")],
            None,
        ),
    ] {
        let reply = raw_post(&server, "/v1/runs/r404/cancel", &headers, b"{}").await;
        match reason {
            Some(reason) => assert_eq!(
                reply.data()["reason"],
                reason,
                "{headers:?}: {:?}",
                reply.json()
            ),
            None => assert_eq!(reply.status, 404, "{headers:?}: {:?}", reply.json()),
        }
    }

    // Not a JSON object: text, an array, two objects, a byte-order mark, broken UTF-8.
    for body in [
        &b"task=hello"[..],
        b"[]",
        b"{} {}",
        b"\xef\xbb\xbf{}",
        b"{\"reason\": \"\xff\"}",
    ] {
        let reply = raw_post(&server, "/v1/runs/r404/cancel", &[json_type], body).await;
        assert_eq!(
            reply.data(),
            json!({"path": "", "reason": "not_json"}),
            "{body:?}: {:?}",
            reply.json()
        );
    }
    // A JSON body may span lines; an empty body is no body.
    let lines = raw_post(
        &server,
        "/v1/runs/r404/cancel",
        &[json_type],
        b"{\n  \"reason\": \"x\"\n}\n",
    )
    .await;
    assert_eq!(lines.status, 404, "{:?}", lines.json());
    let empty = raw_post(&server, "/v1/runs/r404/cancel", &[], b"").await;
    assert_eq!(empty.status, 404, "{:?}", empty.json());

    // An unpaired surrogate escape is examined as on a pipe: the message is invalid, the
    // connection is fine.
    let surrogate = raw_post(
        &server,
        "/v1/runs/r404/cancel",
        &[json_type],
        br#"{"reason": "\ud800"}"#,
    )
    .await;
    assert_eq!(
        surrogate.code(),
        "invalid_message",
        "{:?}",
        surrogate.json()
    );

    // A GET has no body.
    let auth = server.host_auth();
    let get = send(
        server.address,
        "GET",
        "/v1/runs/r404/result",
        &[("Authorization", &auth), json_type],
        Some(b"{}"),
    )
    .await;
    get.assert_protocol();
    assert_eq!(
        (get.code(), get.data()["path"].clone()),
        ("invalid_message".into(), json!(""))
    );

    // A member of the path or the query in the body is unknown there.
    let in_body = raw_post(
        &server,
        "/v1/runs/r404/cancel",
        &[json_type],
        br#"{"run": "r404"}"#,
    )
    .await;
    assert_eq!(in_body.data()["path"], "/run", "{:?}", in_body.json());
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn paths_queries_and_versions_are_examined_in_order() {
    let server = Server::start().await;
    let auth = server.host_auth();
    let address = server.address;
    let get = |target: String| {
        let auth = auth.clone();
        async move {
            let reply = send(address, "GET", &target, &[("Authorization", &auth)], None).await;
            reply.assert_protocol();
            reply
        }
    };

    // Routes: another method, an unknown path, HEAD, OPTIONS without CORS, a trailing slash.
    for (method, target) in [
        ("DELETE", "/v1/runs/r1"),
        ("GET", "/v1/runs/r1/logs"),
        ("PUT", "/v1/runs"),
        ("OPTIONS", "/v1/runs"),
        ("GET", "/v1/runs/r1/result/"),
        ("GET", "/v1/runs//result"),
        ("POST", "/v1/runs/r1/events"),
    ] {
        let reply = send(address, method, target, &[("Authorization", &auth)], None).await;
        reply.assert_protocol();
        assert_eq!(reply.code(), "unsupported_op", "{method} {target}");
        assert_eq!(reply.data()["op"], format!("{method} {target}"));
    }
    let head = send(
        address,
        "HEAD",
        "/v1/runs/r1/result",
        &[("Authorization", &auth)],
        None,
    )
    .await;
    assert_eq!(head.status, 400);
    assert_eq!(head.header("cache-control"), Some("no-store"));

    // Versions: another version before the route, a path without one is no operation.
    let v2 = get("/v2/anything/at/all".into()).await;
    assert_eq!(v2.code(), "unsupported_version");
    assert_eq!(v2.data()["received"], 2);
    let v0 = get("/v0/runs/r1/result".into()).await;
    assert_eq!(v0.data()["received"], 0);
    let none = get("/runs/r1/result".into()).await;
    assert_eq!(none.code(), "unsupported_op");

    // Path parameters are decoded once and checked.
    let encoded = get("/v1/runs/nightly%2F2026-12-15/result".into()).await;
    assert_eq!(encoded.status, 404, "{:?}", encoded.json());
    assert_eq!(encoded.data()["run"], "nightly/2026-12-15");
    // A run ID made only of dots is a run ID: encoded completely (protocol 1.3) or not, the
    // server routes the path as it receives it and removes no dot segments.
    let dots = reins_protocol::http::Operation::RESULT.path_for(&[".."]);
    assert_eq!(dots, "/v1/runs/%2E%2E/result");
    for target in [dots.as_str(), "/v1/runs/../result", "/v1/runs/./result"] {
        let reply = get(target.into()).await;
        assert_eq!(reply.status, 404, "{target}: {:?}", reply.json());
        let run = if target.contains("/./") { "." } else { ".." };
        assert_eq!(reply.data()["run"], run, "{target}");
    }
    for (target, path) in [
        ("/v1/runs/%ZZ/result", "/run"),
        ("/v1/runs/%00/result", "/run"),
        ("/v1/runs/r1/requests/%2E%2E%FF/resolve", "/request"),
        ("/v1/runs/r1/artifacts/%C0%AF", "/ref"),
    ] {
        let method = if target.ends_with("resolve") {
            "POST"
        } else {
            "GET"
        };
        let reply = send(address, method, target, &[("Authorization", &auth)], None).await;
        reply.assert_protocol();
        assert_eq!(
            reply.code(),
            "invalid_message",
            "{target}: {:?}",
            reply.json()
        );
        assert_eq!(reply.data()["path"], path, "{target}");
    }
    // A segment is decoded exactly once: `%252F` is `%2F`, not `/`.
    let once = get("/v1/runs/a%252Fb/result".into()).await;
    assert_eq!(once.data()["run"], "a%2Fb", "{:?}", once.json());

    // Queries: only the operation's names, once each, integers without sign or leading zeros.
    for (query, path) in [
        ("after=-1", "/after"),
        ("after=01", "/after"),
        ("after=1.0", "/after"),
        ("after=", "/after"),
        ("after=9007199254740992", "/after"),
        ("after=0&after=1", "/after"),
        ("after=0&cursor=5", "/cursor"),
        ("after=0&wait_ms=30s", "/wait_ms"),
        ("after=0&limit=x", "/limit"),
    ] {
        let reply = get(format!("/v1/runs/r1/events?{query}")).await;
        assert_eq!(reply.code(), "invalid_message", "{query}");
        assert_eq!(reply.data()["path"], path, "{query}");
    }
    let largest = get("/v1/runs/r1/events?after=9007199254740991".into()).await;
    assert_eq!(largest.status, 404, "{:?}", largest.json());
    let unknown = get("/v1/runs/r1/result?after=0".into()).await;
    assert_eq!(unknown.data()["path"], "/after");
    let cancel_query = send(
        address,
        "POST",
        "/v1/runs/r1/cancel?force=1",
        &[("Authorization", &auth)],
        None,
    )
    .await;
    assert_eq!(cancel_query.data()["path"], "/force");

    // The HTTP layer's limits: a long target, a large header section; no protocol body.
    let long = format!("/v1/runs/{}/result", "r".repeat(9000));
    let reply = send(address, "GET", &long, &[("Authorization", &auth)], None).await;
    assert_eq!(reply.status, 414);
    let big = "x".repeat(40_000);
    let reply = send(
        address,
        "GET",
        "/v1/runs/r1/result",
        &[("Authorization", &auth), ("X-Padding", &big)],
        None,
    )
    .await;
    assert_eq!(reply.status, 431);
    // The limits the protocol asks for are accepted.
    let target = format!("/v1/runs/{}/result", "r".repeat(4000));
    let reply = send(address, "GET", &target, &[("Authorization", &auth)], None).await;
    assert_ne!(reply.status, 414);
    let padding = "x".repeat(16_000);
    let reply = send(
        address,
        "GET",
        "/v1/runs/r1/result",
        &[("Authorization", &auth), ("X-Padding", &padding)],
        None,
    )
    .await;
    assert_eq!(reply.status, 404);
    server.stop().await;
}

/// The durable event IDs of `messages`, as numbers.
fn ids(messages: &[Message]) -> Vec<u64> {
    messages
        .iter()
        .filter_map(|message| message.id.as_ref())
        .map(|id| id.parse().unwrap())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn event_streams_follow_a_run_end_after_its_last_event_and_resume_with_last_event_id() {
    let server = Server::start().await;
    idle_run(&server, "r1").await;

    let mut stream = server.stream("/v1/runs/r1/events?after=0", &[]).await;
    assert_eq!(stream.status, 200);
    assert_eq!(stream.header("content-type"), Some("text/event-stream"));
    assert_eq!(stream.header("cache-control"), Some("no-store"));
    let first = stream.next(EXCHANGE).await.expect("a first message");
    assert_eq!(first.retry, Some(1000), "{first:?}");
    let started = stream.next(EXCHANGE).await.expect("run.started");
    assert_eq!(
        (started.id.as_deref(), started.event.as_deref()),
        (Some("1"), Some("run.started"))
    );
    assert_eq!(started.data.as_ref().unwrap()["seq"], 1);

    // The run goes on and ends: the stream carries every event and closes after the last.
    decide(&server, json!({"type": "finish", "output": "done"})).await;
    let rest = stream.rest(EXCHANGE).await;
    assert!(stream.ended(), "the stream closes after the final event");
    let last = rest.last().expect("events");
    assert_eq!(last.event.as_deref(), Some("run.completed"), "{rest:?}");
    for message in &rest {
        let data = message.data.as_ref().expect("data");
        assert_eq!(message.event.as_deref(), data["type"].as_str());
        assert_eq!(message.id, Some(data["seq"].to_string()));
    }
    let all = server.events("r1").await;
    let mut seen = vec![1];
    seen.extend(ids(&rest));
    assert_eq!(seen, (1..=all.len() as u64).collect::<Vec<_>>());

    // Reconnect: Last-Event-ID wins over `after`, and the stream of a final run replays the
    // rest and closes.
    let mut again = server
        .stream("/v1/runs/r1/events?after=0", &[("Last-Event-ID", "2")])
        .await;
    let replayed = again.rest(EXCHANGE).await;
    assert!(again.ended());
    assert_eq!(ids(&replayed), (3..=all.len() as u64).collect::<Vec<_>>());
    let without_after = server
        .stream("/v1/runs/r1/events", &[("Last-Event-ID", "3")])
        .await;
    assert_eq!(without_after.status, 200);
    let mut at_end = server
        .stream(&format!("/v1/runs/r1/events?after={}", all.len()), &[])
        .await;
    let nothing = at_end.rest(EXCHANGE).await;
    assert!(at_end.ended());
    assert!(ids(&nothing).is_empty(), "{nothing:?}");

    // What a stream does not take.
    let auth = server.host_auth();
    for (target, header, path) in [
        ("/v1/runs/r1/events?after=0&limit=10", None, "/limit"),
        ("/v1/runs/r1/events?after=0&wait_ms=10", None, "/wait_ms"),
        ("/v1/runs/r1/events?after=0", Some("abc"), "/after"),
        ("/v1/runs/r1/events?after=0", Some("-1"), "/after"),
        ("/v1/runs/r1/events?after=0", Some("01"), "/after"),
        ("/v1/runs/r1/events", None, "/after"),
    ] {
        let mut headers = vec![
            ("Authorization", auth.as_str()),
            ("Accept", "text/event-stream"),
        ];
        headers.extend(header.map(|id| ("Last-Event-ID", id)));
        let reply = send(server.address, "GET", target, &headers, None).await;
        reply.assert_protocol();
        assert_eq!(reply.code(), "invalid_message", "{target} {header:?}");
        assert_eq!(reply.data()["path"], path, "{target} {header:?}");
    }
    // `Accept` with a quality of zero is a page, not a stream.
    let page = send(
        server.address,
        "GET",
        "/v1/runs/r1/events?after=0",
        &[
            ("Authorization", &server.host_auth()),
            ("Accept", "text/event-stream;q=0, application/json"),
        ],
        None,
    )
    .await;
    assert_eq!(page.header("content-type"), Some("application/json"));
    assert!(page.json()["events"].is_array());
    let missing = server.stream("/v1/runs/r404/events?after=0", &[]).await;
    assert_eq!(missing.status, 404);
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_idle_stream_carries_heartbeats() {
    let server = Server::with(json!({"heartbeat_ms": 100}), json!({})).await;
    idle_run(&server, "r1").await;
    let mut stream = server.stream("/v1/runs/r1/events?after=1", &[]).await;
    let first = stream.next(EXCHANGE).await.unwrap();
    assert_eq!(first.retry, Some(1000));
    let heartbeat = stream
        .next(Duration::from_secs(5))
        .await
        .expect("a heartbeat");
    assert!(heartbeat.comment && heartbeat.id.is_none(), "{heartbeat:?}");
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_principal_with_as_many_streams_as_it_may_gets_a_retry_and_nothing_else() {
    let server = Server::with(
        json!({"heartbeat_ms": 50, "limits": {"streams_per_principal": 16}}),
        json!({}),
    )
    .await;
    idle_run(&server, "r1").await;
    let mut streams = Vec::new();
    for _ in 0..16 {
        let mut stream = server.stream("/v1/runs/r1/events?after=0", &[]).await;
        assert_eq!(stream.next(EXCHANGE).await.unwrap().retry, Some(1000));
        streams.push(stream);
    }
    let mut busy = server.stream("/v1/runs/r1/events?after=0", &[]).await;
    assert_eq!(busy.status, 200);
    assert_eq!(busy.header("retry-after"), Some("5"));
    assert_eq!(busy.header("content-type"), Some("text/event-stream"));
    let messages = busy.rest(EXCHANGE).await;
    assert!(busy.ended());
    assert_eq!(
        messages,
        vec![Message {
            retry: Some(5000),
            ..Message::default()
        }]
    );
    // Other principals are not limited by this one's streams.
    let worker = server.worker_auth();
    let other = stream(
        server.address,
        "/v1/runs/r1/events?after=0",
        &[("Authorization", &worker)],
    )
    .await;
    assert_eq!(other.status, 401, "the worker principal is no host");

    // A stream that closes frees its place.
    drop(streams.pop());
    let mut freed = None;
    for _ in 0..100 {
        let mut stream = server.stream("/v1/runs/r1/events?after=0", &[]).await;
        if stream.header("retry-after").is_none() {
            assert_eq!(stream.next(EXCHANGE).await.unwrap().retry, Some(1000));
            freed = Some(stream);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(freed.is_some(), "the place of a closed stream is freed");
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_slow_reader_is_disconnected_and_loses_nothing_when_it_resumes() {
    let server = Server::with(
        json!({"limits": {"stream_queue": 1, "stream_stall_ms": 200}}),
        json!({}),
    )
    .await;
    idle_run(&server, "r1").await;
    let auth = server.host_auth();
    let mut slow = stream_with(
        server.address,
        "/v1/runs/r1/events?after=0",
        &[("Authorization", &auth)],
        Some(4096),
    )
    .await;
    assert_eq!(slow.status, 200);
    assert_eq!(slow.next(EXCHANGE).await.unwrap().retry, Some(1000));

    // The controller emits 320 events of 32 KiB each (more than the socket buffers hold) and
    // asks for input; the reader reads nothing meanwhile.
    let lease = server.leased().await;
    let request = &lease["request"];
    let payload = "x".repeat(32 * 1024);
    let items: Vec<Value> = (0..320)
        .map(|index| json!({"name": "progress", "data": {"index": index, "payload": payload}}))
        .collect();
    let reply = server
        .on_lease(
            lease["lease"].as_str().unwrap(),
            "reply",
            Some(
                json!({"v": 1, "id": request["id"], "state": {}, "emit": items,
                "action": {"type": "input", "prompt": "Go on?"}}),
            ),
        )
        .await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    let asked = server.wait_event("r1", "input.requested").await;
    let last = asked["seq"].as_u64().unwrap();
    tokio::time::sleep(Duration::from_millis(1000)).await;

    // The server closed the stream: what it had written arrives, then the end.
    // (Heartbeats are 15 s apart: a wait of 5 s sees the end, not one.)
    let received = slow.rest(Duration::from_secs(5)).await;
    assert!(
        slow.ended(),
        "a reader that does not keep up is disconnected"
    );
    let mut seen = ids(&received);
    let resume_from = *seen.last().expect("some events arrived");
    assert!(
        resume_from < last,
        "the stream ended before the run's events did"
    );

    // Resuming from the last ID received delivers the rest, without a gap.
    let from = resume_from.to_string();
    let mut resumed = server
        .stream("/v1/runs/r1/events?after=0", &[("Last-Event-ID", &from)])
        .await;
    while seen.last() != Some(&last) {
        let message = resumed
            .next(EXCHANGE)
            .await
            .expect("the rest of the events");
        if let Some(id) = message.id {
            seen.push(id.parse().unwrap());
        }
    }
    assert_eq!(seen, (1..=last).collect::<Vec<_>>());
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn long_polls_wait_wake_and_answer_a_busy_principal_at_once() {
    let server =
        Arc::new(Server::with(json!({"limits": {"waits_per_principal": 16}}), json!({})).await);
    idle_run(&server, "r1").await;

    // Nothing happens: the page is empty when the wait is over (200, never 204).
    let begun = Instant::now();
    let empty = server.get("/v1/runs/r1/events?after=1&wait_ms=300").await;
    assert_eq!(empty.status, 200);
    assert_eq!(empty.json()["events"], json!([]));
    assert_eq!(empty.json()["next"], 1);
    assert!(begun.elapsed() >= Duration::from_millis(300));

    // An event ends the wait at once.
    let waiting = {
        let server = server.clone();
        tokio::spawn(async move { server.get("/v1/runs/r1/events?after=1&wait_ms=20000").await })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    let begun = Instant::now();
    server
        .post("/v1/runs/r1/signal", json!({"input": {}}))
        .await;
    let woken = waiting.await.unwrap();
    assert!(begun.elapsed() < Duration::from_secs(10));
    assert_eq!(
        woken.json()["events"][0]["type"],
        "signal.accepted",
        "{:?}",
        woken.json()
    );

    // 16 waits of the host principal: the 17th is answered at once, with Retry-After.
    let after = woken.json()["next"].as_u64().unwrap();
    let mut waits = Vec::new();
    for _ in 0..16 {
        let server = server.clone();
        waits.push(tokio::spawn(async move {
            server
                .get(&format!("/v1/runs/r1/events?after={after}&wait_ms=60000"))
                .await
        }));
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let begun = Instant::now();
    let busy = server
        .get(&format!("/v1/runs/r1/events?after={after}&wait_ms=60000"))
        .await;
    assert!(begun.elapsed() < Duration::from_secs(5));
    assert_eq!(busy.status, 200);
    assert_eq!(busy.header("retry-after"), Some("1"));
    assert_eq!(busy.json()["events"], json!([]));
    let busy = server.get("/v1/runs/r1/result?wait_ms=60000").await;
    assert_eq!(busy.header("retry-after"), Some("1"));
    assert_eq!(busy.json()["status"], "running");
    // A read that does not wait takes no place.
    let quick = server
        .get(&format!("/v1/runs/r1/events?after={after}"))
        .await;
    assert_eq!(quick.header("retry-after"), None);

    // The shutdown ends every wait with what there is.
    let begun = Instant::now();
    server.stop().await;
    for wait in waits {
        let reply = wait.await.unwrap();
        assert_eq!(reply.status, 200, "{:?}", reply.json());
        assert_eq!(reply.json()["events"], json!([]));
    }
    assert!(
        begun.elapsed() < Duration::from_secs(10),
        "{:?}",
        begun.elapsed()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_in_flight_and_connections_are_limited() {
    let server = Arc::new(
        Server::with(
            json!({"limits": {"requests_in_flight": 1, "connections": 3}}),
            json!({}),
        )
        .await,
    );
    idle_run(&server, "r1").await;
    let waiting = {
        let server = server.clone();
        tokio::spawn(async move { server.get("/v1/runs/r1/events?after=1&wait_ms=3000").await })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    let refused = server.get("/v1/runs/r1/result").await;
    assert_eq!(refused.status, 500);
    assert_eq!(refused.code(), "internal");
    assert_eq!(refused.data()["reason"], "too_many_requests");
    assert_eq!(refused.json()["error"]["retryable"], true);
    assert_eq!(refused.header("retry-after"), Some("1"));
    assert_eq!(waiting.await.unwrap().status, 200);
    assert_eq!(server.get("/v1/runs/r1/result").await.status, 200);

    // Three idle connections take every place; a fourth is closed without an answer. The
    // connection of the last request may still hold a place, and then one of the three is closed
    // instead: only one that stays open counts.
    let mut idle = Vec::new();
    for _ in 0..100 {
        let mut connection = tokio::net::TcpStream::connect(server.address)
            .await
            .unwrap();
        let closed = connection.read_u8();
        let closed = tokio::time::timeout(Duration::from_millis(200), closed).await;
        if closed.is_err() {
            idle.push(connection);
        }
        if idle.len() == 3 {
            break;
        }
    }
    assert_eq!(idle.len(), 3);
    let refused = send(
        server.address,
        "GET",
        "/v1/runs/r1/result",
        &[("Authorization", &server.host_auth())],
        None,
    )
    .await;
    assert_eq!(refused.status, 0, "the connection is closed");
    idle.clear();
    let mut answered = false;
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let reply = send(
            server.address,
            "GET",
            "/v1/runs/r1/result",
            &[("Authorization", &server.host_auth())],
            None,
        )
        .await;
        if reply.status == 200 {
            answered = true;
            break;
        }
    }
    assert!(answered, "closed connections free their places");
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cors_headers_are_sent_only_when_configured_and_only_to_listed_origins() {
    let origin = "https://console.example";
    let plain = Server::start().await;
    let auth = plain.host_auth();
    let reply = send(
        plain.address,
        "GET",
        "/v1/runs/r1/result",
        &[("Authorization", &auth), ("Origin", origin)],
        None,
    )
    .await;
    assert_eq!(reply.status, 404);
    assert!(reply
        .headers
        .iter()
        .all(|(name, _)| !name.to_ascii_lowercase().starts_with("access-control")));
    let preflight = send(
        plain.address,
        "OPTIONS",
        "/v1/runs",
        &[("Origin", origin)],
        None,
    )
    .await;
    assert_eq!(
        preflight.status, 401,
        "OPTIONS is no operation without CORS"
    );
    plain.stop().await;

    let server = Server::with(json!({"cors": {"origins": [origin]}}), json!({})).await;
    let auth = server.host_auth();
    let preflight = send(
        server.address,
        "OPTIONS",
        "/v1/runs",
        &[
            ("Origin", origin),
            ("Access-Control-Request-Method", "POST"),
        ],
        None,
    )
    .await;
    assert_eq!(preflight.status, 204);
    assert_eq!(
        preflight.header("access-control-allow-origin"),
        Some(origin)
    );
    assert!(preflight
        .header("access-control-allow-headers")
        .unwrap()
        .contains("Authorization"));
    let reply = send(
        server.address,
        "GET",
        "/v1/runs/r1/result",
        &[("Authorization", &auth), ("Origin", origin)],
        None,
    )
    .await;
    assert_eq!(reply.status, 404);
    assert_eq!(reply.header("access-control-allow-origin"), Some(origin));
    assert_eq!(reply.header("vary"), Some("Origin"));
    let unauthenticated = send(
        server.address,
        "GET",
        "/v1/runs/r1/result",
        &[("Origin", origin)],
        None,
    )
    .await;
    assert_eq!(unauthenticated.status, 401);
    assert_eq!(
        unauthenticated.header("access-control-allow-origin"),
        Some(origin)
    );
    let other = send(
        server.address,
        "GET",
        "/v1/runs/r1/result",
        &[
            ("Authorization", &auth),
            ("Origin", "https://elsewhere.example"),
        ],
        None,
    )
    .await;
    assert_eq!(other.status, 404);
    assert_eq!(other.header("access-control-allow-origin"), None);
    let other = send(
        server.address,
        "OPTIONS",
        "/v1/runs",
        &[("Origin", "https://elsewhere.example")],
        None,
    )
    .await;
    assert_eq!(other.header("access-control-allow-origin"), None);
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn idle_and_slow_connections_are_closed() {
    let server = Server::with(
        json!({"limits": {"header_read_ms": 300, "body_read_ms": 300}}),
        json!({}),
    )
    .await;
    // A connection that sends nothing, and one that sends half a head.
    for opening in [&b""[..], b"GET /v1/runs/r1/result HTTP/1.1\r\nHost: x\r\n"] {
        let mut connection = tokio::net::TcpStream::connect(server.address)
            .await
            .unwrap();
        tokio::io::AsyncWriteExt::write_all(&mut connection, opening)
            .await
            .unwrap();
        let begun = Instant::now();
        let mut buffer = Vec::new();
        let read = tokio::time::timeout(
            EXCHANGE,
            tokio::io::AsyncReadExt::read_to_end(&mut connection, &mut buffer),
        )
        .await
        .expect("the server closes the connection");
        assert!(read.is_ok() || buffer.is_empty());
        assert!(begun.elapsed() < Duration::from_secs(10));
    }
    // A body that stops halfway: the connection is closed without an answer.
    let auth = server.host_auth();
    let begun = Instant::now();
    let reply = send(
        server.address,
        "POST",
        "/v1/runs/r1/cancel",
        &[
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
            ("Content-Length", "100"),
        ],
        Some(b"{\"reason\": "),
    )
    .await;
    assert_eq!(
        reply.status,
        0,
        "{:?}",
        String::from_utf8_lossy(&reply.body)
    );
    assert!(begun.elapsed() < Duration::from_secs(10));
    // A keep-alive connection that idles after an exchange is closed too.
    let mut connection = tokio::net::TcpStream::connect(server.address)
        .await
        .unwrap();
    let request =
        format!("GET /v1/runs/r1/result HTTP/1.1\r\nHost: x\r\nAuthorization: {auth}\r\n\r\n");
    tokio::io::AsyncWriteExt::write_all(&mut connection, request.as_bytes())
        .await
        .unwrap();
    let mut buffer = Vec::new();
    tokio::time::timeout(
        EXCHANGE,
        tokio::io::AsyncReadExt::read_to_end(&mut connection, &mut buffer),
    )
    .await
    .expect("the idle connection is closed")
    .unwrap();
    assert!(String::from_utf8_lossy(&buffer).starts_with("HTTP/1.1 404"));
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_shutdown_ends_streams_and_refuses_new_connections() {
    let server = Server::start().await;
    idle_run(&server, "r1").await;
    let mut stream = server.stream("/v1/runs/r1/events?after=0", &[]).await;
    assert_eq!(stream.next(EXCHANGE).await.unwrap().retry, Some(1000));
    let address = server.address;
    let begun = Instant::now();
    server.stop().await;
    let rest = stream.rest(EXCHANGE).await;
    assert!(stream.ended(), "{rest:?}");
    assert!(begun.elapsed() < Duration::from_secs(10));
    assert!(
        tokio::net::TcpStream::connect(address).await.is_err(),
        "the listener is closed"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_signal_needs_the_capability_the_controller_negotiated() {
    let server = Server::start().await;
    let announced = server
        .worker_post(
            &format!("/v1/workers/{WORKER}/hello"),
            Some(
                json!({"protocol": {"min": 1, "max": 1}, "worker": {"name": "w", "version": "1"},
                "capabilities": ["tool", "finish"], "provides": worker_provides()}),
            ),
        )
        .await;
    assert_eq!(announced.status, 200);
    server.post("/v1/runs", remote_run("r1", false)).await;
    let refused = server
        .post("/v1/runs/r1/signal", json!({"input": {}}))
        .await;
    assert_eq!(refused.status, 400, "{:?}", refused.json());
    assert_eq!(refused.code(), "unsupported_capability");
    assert_eq!(refused.data()["capability"], "signal");
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_listener_that_is_not_on_loopback_is_refused() {
    // `RuntimeOptions::with_http_listener` hands over a socket that is already bound: the
    // endpoint, plain HTTP with bearer tokens, refuses one that is not on loopback, as it refuses
    // such an `http.listen` (section 12, rule 10).
    let dir = tempfile::tempdir().unwrap();
    let settings = settings_json(
        dir.path(),
        &fake_token("host"),
        &fake_token("worker"),
        json!({}),
        json!({}),
    );
    let settings = reins_runtime::Settings::from_json(&settings.to_string()).unwrap();
    let listener = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let options = reins_runtime::RuntimeOptions::new(settings).with_http_listener(listener);
    let outcome = tokio::time::timeout(
        Duration::from_secs(20),
        reins_runtime::serve_http_until(options, std::future::pending::<()>()),
    )
    .await
    .expect("refused at once");
    match outcome {
        Err(reins_runtime::RuntimeError::Setup(message)) => {
            assert!(message.contains("not a loopback address"), "{message}")
        }
        other => panic!("served on 0.0.0.0: {other:?}"),
    }
    assert!(
        std::net::TcpStream::connect(("127.0.0.1", port)).is_err(),
        "nothing listens any more"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_start_the_settings_do_not_allow_is_denied_naming_the_settings_as_its_source() {
    // The host principal of the test settings may not start process workers: the refusal
    // names its source, its reason and the worker's entry (protocol section 6.5, revision
    // 1.4), and no run is created.
    let server = Server::start().await;
    server.announce(worker_provides()).await;
    let mut params = remote_run("r1", false);
    params["config"]["workers"]["local"] = json!({"command": ["a-worker-that-is-never-started"]});
    let refused = server.post("/v1/runs", params).await;
    assert_eq!(
        refused.status,
        reins_protocol::ErrorCode::Denied.http_status(),
        "{:?}",
        refused.json()
    );
    assert_eq!(refused.code(), "denied");
    let data = refused.data();
    assert_eq!(data["source"], "settings", "{data}");
    assert_eq!(data["reason"], "process_workers_not_allowed", "{data}");
    assert_eq!(data["path"], "/config/workers/local", "{data}");
    let result = server.get("/v1/runs/r1/result").await;
    assert_eq!(result.status, 404, "{:?}", result.json());
    server.stop().await;
}

/// A host that uses HTTP serves nothing (section 11.4): a start that names a controller or a
/// policy of kind `host` is refused at that member, and the message names what works instead.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_that_needs_a_serving_host_is_refused_with_what_works_instead() {
    let server = Server::start().await;
    server.announce(worker_provides()).await;
    for (member, instead) in [
        ("controller", ["a remote worker", "a built-in controller"]),
        ("policy", ["a static policy", "served by a remote worker"]),
    ] {
        let mut params = remote_run("r1", false);
        params["config"][member] = json!({"kind": "host", "name": "mine"});
        let refused = server.post("/v1/runs", params).await;
        assert_eq!(refused.code(), "validation_failed", "{:?}", refused.json());
        let data = refused.data();
        assert_eq!(data["stage"], "config", "{data}");
        assert_eq!(data["path"], format!("/config/{member}/kind"), "{data}");
        let body = refused.json();
        let message = body["error"]["message"].as_str().unwrap();
        for way in instead {
            assert!(message.contains(way), "{way}: {message}");
        }
        assert_eq!(server.get("/v1/runs/r1/result").await.status, 404);
    }
    server.stop().await;
}

/// A client that gives up on a slow `start` (its own time limit, a lost network) and closes the
/// connection leaves nothing half done: the operation runs to its end, as it does over pipes, so
/// the run exists, a repeated `start` is told so, and no worker is left without a run.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_whose_client_disconnects_is_finished() {
    let state = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("notes.txt"), "keep\n").unwrap();
    let server = Server::with(json!({}), json!({"state_dir": state.path()})).await;
    server.announce(worker_provides()).await;
    let mut params = remote_run("slow", true);
    params["config"]["grants"] = json!(["net", "fs.read"]);
    params["task"]["workspace"] =
        json!({"kind": "disposable", "root": root.path(), "grants": ["fs.read"]});

    // The copy of the workspace waits for the lock that one open of a workspace holds at a time.
    let opening = state.path().join("workspaces/runs/slow/opening");
    std::fs::create_dir_all(&opening).unwrap();
    let held = std::fs::File::create(opening.join("ws_1")).unwrap();
    held.lock().unwrap();
    let impatient = server.post("/v1/runs", params.clone());
    let answered = tokio::time::timeout(Duration::from_millis(500), impatient).await;
    assert!(answered.is_err(), "the start did not wait for the lock");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(server.get("/v1/runs/slow/result").await.status, 404);
    // On Windows the lock is the open file itself.
    held.unlock().unwrap();
    drop(held);

    let again = server.post("/v1/runs", params).await;
    assert_eq!((again.status, again.code()), (409, "conflict".into()));
    assert_eq!(again.data()["reason"], "run_exists");
    let lease = decide(&server, json!({"type": "finish", "output": "done"})).await;
    assert_eq!(lease["request"]["run"], "slow", "{lease}");
    assert_eq!(server.settle("slow").await["status"], "completed");
    server.stop().await;
}
