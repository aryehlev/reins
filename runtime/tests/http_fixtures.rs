//! The HTTP fixtures of `protocol/fixtures/http` that need no earlier state, replayed against a
//! fresh runtime: the status, the headers the fixture lists, the error code and every member of
//! `error.data` the fixture shows. The fixtures that need a run, a request or a lease are
//! exercised by the scenarios of `tests/http.rs` and `tests/remote_workers.rs`.

mod support;

use std::path::Path;

use serde_json::{json, Value};
use support::http::{send, Server};

/// The fixtures a fresh runtime answers as shown, in an order that keeps them so: the
/// announcement comes last (`lease/hello-required` and `start/remote-worker-not-announced` need
/// none).
const STATELESS: &[&str] = &[
    "cancel/not-found",
    "events/bad-query",
    "events/missing-after",
    "events/not-found",
    "events/unknown-query",
    "lease/hello-required",
    "lease/query-parameter",
    "renew/unknown-lease",
    "reply/other-worker",
    "resolve/identity-refused",
    "result/bad-wait",
    "signal/with-run",
    "start/content-type",
    "start/denied-by-settings",
    "start/host-controller",
    "start/invalid-config",
    "start/invalid-token",
    "start/missing-token",
    "start/remote-worker-not-announced",
    "start/too-large",
    "subscribe/not-found",
    "subscribe/with-limit",
    "unrouted/unknown-path",
    "unrouted/version-2",
    "unrouted/version-2-without-token",
    "unrouted/wrong-method",
    "announce/not-permitted",
    "announce/provides-policies",
    "announce/version-mismatch",
    "announce/accepted",
];

fn fixture(name: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../protocol/fixtures/http")
        .join(format!("{name}.json"));
    serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap()
}

/// Whether every member of `expected` is in `actual` with the same value.
fn contains(actual: &Value, expected: &Value) -> bool {
    match (actual, expected) {
        (Value::Object(actual), Value::Object(expected)) => expected
            .iter()
            .all(|(key, value)| actual.get(key).is_some_and(|got| contains(got, value))),
        _ => actual == expected,
    }
}

async fn replay(server: &Server, name: &str) {
    let fixture = fixture(name);
    let request = &fixture["request"];
    let mut headers: Vec<(String, String)> = Vec::new();
    for (header, value) in request["headers"].as_object().cloned().unwrap_or_default() {
        let value = value.as_str().unwrap().to_owned();
        let value = match value.as_str() {
            "Bearer example-host-token-not-a-real-secret" => server.host_auth(),
            "Bearer example-worker-token-not-a-real-secret" => server.worker_auth(),
            // A token of a valid form that no principal has.
            "Bearer example-revoked-token-not-a-real-secret" => {
                format!("Bearer {}", support::http::fake_token("revoked"))
            }
            other => {
                assert!(!other.starts_with("Bearer"), "{name}: an unknown token");
                other.to_owned()
            }
        };
        headers.push((header, value));
    }
    let body: Option<Vec<u8>> = if let Some(raw) = request["raw"].as_str() {
        Some(raw.as_bytes().to_vec())
    } else if request.get("omitted").is_some() {
        // The one omitted body: a JSON object of exactly the declared length.
        let length: usize = request["headers"]["content-length"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        let mut body = b"{\"pad\":\"".to_vec();
        body.resize(length - 2, b'x');
        body.extend_from_slice(b"\"}");
        Some(body)
    } else {
        request
            .get("body")
            .map(|body| body.to_string().into_bytes())
    };
    let header_refs: Vec<(&str, &str)> = headers
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    let reply = send(
        server.address,
        request["method"].as_str().unwrap(),
        request["target"].as_str().unwrap(),
        &header_refs,
        body.as_deref(),
    )
    .await;
    let expected = &fixture["response"];
    assert_eq!(
        u64::from(reply.status),
        expected["status"].as_u64().unwrap(),
        "{name}: {:?}",
        String::from_utf8_lossy(&reply.body)
    );
    reply.assert_protocol();
    for (header, value) in expected["headers"].as_object().cloned().unwrap_or_default() {
        assert_eq!(
            reply.header(&header),
            Some(value.as_str().unwrap()),
            "{name}: {header}"
        );
    }
    let Some(body) = expected.get("body") else {
        return;
    };
    let actual = reply.json();
    if let Some(error) = body.get("error") {
        assert_eq!(actual["error"]["code"], error["code"], "{name}: {actual}");
        let data = error.get("data").cloned().unwrap_or(json!({}));
        assert!(
            contains(&actual["error"]["data"], &data),
            "{name}: data {} does not show {data}",
            actual["error"]["data"]
        );
        if let Some(retryable) = error.get("retryable") {
            assert_eq!(&actual["error"]["retryable"], retryable, "{name}");
        }
        // An error never repeats a presented token.
        let text = String::from_utf8_lossy(&reply.body);
        for (_, value) in &headers {
            if let Some(token) = value.strip_prefix("Bearer ") {
                assert!(!text.contains(token), "{name}: the error repeats the token");
            }
        }
    } else if name == "announce/accepted" {
        assert_eq!(actual["protocol"], body["protocol"], "{name}");
        // The runtime's name is the one its pipe `hello` gives; the fixture's is illustrative.
        assert!(actual["runtime"]["name"].is_string(), "{name}");
        let capabilities: Vec<&Value> = actual["capabilities"].as_array().unwrap().iter().collect();
        for capability in ["model", "tool", "finish", "fail", "workspaces"] {
            assert!(
                capabilities.contains(&&json!(capability)),
                "{name}: {actual}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_fixtures_that_need_no_state_are_answered_as_shown() {
    // The worker principal serves ci-runner and gpu-box (reply/other-worker).
    let server = Server::with(
        json!({"principals": {"runner": {"workers": ["ci-runner", "gpu-box"]}}}),
        json!({}),
    )
    .await;
    for name in STATELESS {
        replay(&server, name).await;
    }
    server.stop().await;
}

#[test]
fn the_listed_fixtures_exist() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../protocol/fixtures/http");
    for name in STATELESS {
        assert!(dir.join(format!("{name}.json")).is_file(), "{name}");
    }
}
