//! The Streamable HTTP transport against a local fixture server (`fixtures/http_server.py`),
//! which each test starts on 127.0.0.1 with a port the system picks and kills at the end: the
//! standard headers, `x-mcp-header`, JSON and SSE answers, cancellation, the bounds, redirects,
//! the token, the legacy session and the transports that are refused.

#![cfg(feature = "http")]

mod support;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reins_core::call::{CancelToken, DeltaSink};
use reins_core::tool::Tool;
use reins_mcp::{McpOptions, McpServer, ServerConfig, Transport};
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::{json, Value};
use support::*;
use tempfile::TempDir;

/// The fixture server process, killed (by its PID) when dropped.
struct HttpFixture {
    child: Child,
    port: u16,
    dir: TempDir,
}

impl Drop for HttpFixture {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn http_fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/http_server.py")
}

fn read_port(path: &Path) -> Option<u16> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

impl HttpFixture {
    fn start(args: &[&str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let port_file = dir.path().join("port");
        let trap_file = dir.path().join("trap-port");
        let child = Command::new("python3")
            .arg(http_fixture())
            .arg("--port-file")
            .arg(&port_file)
            .arg("--trap-port-file")
            .arg(&trap_file)
            .arg("--record")
            .arg(dir.path())
            .args(args)
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        let mut fixture = Self {
            child,
            port: 0,
            dir,
        };
        for _ in 0..1000 {
            if let (Some(port), Some(_)) = (read_port(&port_file), read_port(&trap_file)) {
                fixture.port = port;
                return fixture;
            }
            if let Ok(Some(status)) = fixture.child.try_wait() {
                panic!("the HTTP fixture exited with {status}");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("the HTTP fixture did not start within ten seconds");
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}/mcp", self.port)
    }

    fn events(&self) -> Vec<Value> {
        events(self.dir.path())
    }

    fn requests(&self, method: &str) -> Vec<Value> {
        self.events()
            .into_iter()
            .filter(|event| event["event"] == "request" && event["method"] == method)
            .collect()
    }

    fn of_kind(&self, kind: &str) -> Vec<Value> {
        self.events()
            .into_iter()
            .filter(|event| event["event"] == kind)
            .collect()
    }

    /// What the trap listener (the target of the redirect) received.
    fn trapped(&self) -> Vec<Value> {
        std::fs::read_to_string(self.dir.path().join("trap.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}

/// A server `fx` at the fixture's URL; `config` is merged into its configuration.
fn connect(
    fixture: &HttpFixture,
    config: Value,
    tweak: impl FnOnce(&mut McpOptions),
) -> (Arc<McpServer>, Arc<Mutex<Vec<String>>>) {
    let mut value = json!({"url": fixture.url()});
    if let Value::Object(extra) = config {
        for (key, member) in extra {
            value[key] = member;
        }
    }
    let config: ServerConfig = serde_json::from_value(value).unwrap();
    let lines = Arc::new(Mutex::new(Vec::new()));
    let mut options = options(&lines);
    tweak(&mut options);
    let server = McpServer::new("fx", config, options).unwrap();
    (server, lines)
}

async fn started(fixture: &HttpFixture) -> (Arc<McpServer>, Arc<Mutex<Vec<String>>>) {
    let (server, lines) = connect(fixture, json!({}), |_| {});
    server.start().await.unwrap();
    (server, lines)
}

async fn call(server: &Arc<McpServer>, tool: &str, args: Value) -> Result<Value, ErrorObject> {
    let tool = server
        .tool(tool)
        .unwrap_or_else(|| panic!("no tool {tool}"));
    invoke(&tool, args).await
}

fn text(value: &Value) -> String {
    value["content"][0]["text"].as_str().unwrap().to_owned()
}

fn reason(error: &ErrorObject) -> String {
    error
        .data_member("reason")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn said(lines: &Arc<Mutex<Vec<String>>>, text: &str) -> bool {
    lines.lock().unwrap().iter().any(|line| line.contains(text))
}

#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[tokio::test]
async fn modern_server_tools_are_called_over_json_and_sse() {
    if !python() {
        return;
    }
    let fixture = HttpFixture::start(&[]);
    let (server, lines) = started(&fixture).await;
    assert_eq!(server.transport(), Transport::StreamableHttp);
    assert_eq!(server.pid().await, None);
    let info = server.info().unwrap();
    assert_eq!(info.era, reins_mcp::Era::Modern);
    let value = call(&server, "echo", json!({"text": "over json"}))
        .await
        .unwrap();
    assert_eq!(text(&value), "over json");
    let value = call(&server, "echo_sse", json!({"text": "x"}))
        .await
        .unwrap();
    assert_eq!(text(&value), "sse x");
    assert!(said(&lines, "streaming"), "{:?}", lines.lock().unwrap());
    // The MRTR round trip works over HTTP too.
    let config = json!({"elicitation": true});
    let (asking, _) = connect(&fixture, config, |_| {});
    asking.start().await.unwrap();
    let error = call(&asking, "ask_name", json!({})).await.unwrap_err();
    assert_eq!(reason(&error), "input_required");
    let companion = asking.companion().unwrap();
    let args = json!({
        "continuation": error.data_member("continuation").unwrap(),
        "responses": {"name": {"action": "accept", "content": {"name": "Ada"}}}
    });
    let mut companion_call = reins_core::tool::ToolCall::for_test(
        companion.spec().name,
        args.as_object().unwrap().clone(),
    );
    companion_call.run = run();
    let value = companion
        .invoke(companion_call, DeltaSink::discard(), CancelToken::new())
        .await
        .unwrap()
        .value;
    assert_eq!(text(&value), "hello Ada");
    server.stop().await;
    asking.stop().await;
}

#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[tokio::test]
async fn headers_mirror_the_body() {
    if !python() {
        return;
    }
    let fixture = HttpFixture::start(&[]);
    let (server, _) = started(&fixture).await;
    call(&server, "echo", json!({"text": "a"})).await.unwrap();
    assert!(
        fixture.of_kind("mismatch").is_empty(),
        "{:?}",
        fixture.events()
    );
    let discover = &fixture.requests("server/discover")[0]["headers"];
    assert_eq!(discover["mcp-method"], "server/discover");
    assert_eq!(discover["mcp-protocol-version"], "2026-07-28");
    assert_eq!(discover["accept"], "application/json, text/event-stream");
    assert_eq!(discover["content-type"], "application/json");
    assert!(discover.get("mcp-name").is_none());
    let call_headers = &fixture.requests("tools/call")[0]["headers"];
    assert_eq!(call_headers["mcp-method"], "tools/call");
    assert_eq!(call_headers["mcp-name"], "echo");
    assert_eq!(call_headers["mcp-protocol-version"], "2026-07-28");
    // No session in a modern exchange.
    assert!(call_headers.get("mcp-session-id").is_none());
    server.stop().await;
}

#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[tokio::test]
async fn param_headers_follow_x_mcp_header_and_encode_unsafe_values() {
    if !python() {
        return;
    }
    let fixture = HttpFixture::start(&[]);
    let (server, _) = started(&fixture).await;
    let cases = [
        json!({"region": "us-west1", "count": 42, "flag": true, "note": "not mirrored"}),
        json!({"region": "Hello, 世界", "count": -7, "flag": false}),
        json!({"region": " padded "}),
        json!({"region": "=?base64?abc?="}),
        json!({"region": "line\nbreak"}),
        json!({"count": 9_007_199_254_740_991_i64}),
        json!({}),
    ];
    for args in cases {
        let value = call(&server, "region", args.clone())
            .await
            .unwrap_or_else(|error| panic!("{args}: {error:?}"));
        let seen: Value = serde_json::from_str(&text(&value)).unwrap();
        let expected = |member: &str| match args.get(member) {
            None => Value::Null,
            Some(Value::Bool(flag)) => json!(flag.to_string()),
            Some(Value::String(text)) => json!(text),
            Some(other) => json!(other.to_string()),
        };
        assert_eq!(seen["Region"], expected("region"), "{args}");
        assert_eq!(seen["Count"], expected("count"), "{args}");
        assert_eq!(seen["Flag"], expected("flag"), "{args}");
    }
    assert!(fixture.of_kind("mismatch").is_empty());
    // An integer beyond 2^53 - 1 cannot be mirrored: refused before anything is sent.
    let before = fixture.requests("tools/call").len();
    let error = call(
        &server,
        "region",
        json!({"count": 9_007_199_254_740_992_i64}),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, ErrorCode::ValidationFailed);
    assert_eq!(error.data_member("path").unwrap(), "/count");
    assert_eq!(fixture.requests("tools/call").len(), before);
    server.stop().await;
}

#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[tokio::test]
async fn invalid_x_mcp_header_tools_are_skipped() {
    if !python() {
        return;
    }
    let fixture = HttpFixture::start(&[]);
    let (server, _) = started(&fixture).await;
    let skipped: Vec<String> = server.skipped().into_iter().map(|tool| tool.name).collect();
    for name in [
        "items_header",
        "number_header",
        "dup_header",
        "bad_token_header",
    ] {
        assert!(skipped.contains(&name.to_owned()), "{name} in {skipped:?}");
        assert!(server.tool(name).is_none(), "{name}");
    }
    assert!(server.tool("region").is_some());
    server.stop().await;
}

#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[tokio::test]
async fn progress_on_sse_reaches_the_sink() {
    if !python() {
        return;
    }
    let fixture = HttpFixture::start(&[]);
    let (server, _) = started(&fixture).await;
    let tool = server.tool("progress").unwrap();
    let deltas = Arc::new(Mutex::new(Vec::new()));
    let sink = {
        let deltas = deltas.clone();
        DeltaSink::new(move |delta| deltas.lock().unwrap().push(delta))
    };
    let value = tool
        .invoke(
            support::call(&tool, json!({}), 30_000),
            sink,
            CancelToken::new(),
        )
        .await
        .unwrap()
        .value;
    assert_eq!(text(&value), "progressed");
    let deltas = deltas.lock().unwrap().clone();
    assert_eq!(deltas.len(), 3, "{deltas:?}");
    assert_eq!(deltas[2], json!({"progress": 3, "total": 3}));
    server.stop().await;
}

#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[tokio::test]
async fn cancel_closes_the_stream_and_the_fixture_sees_the_disconnect() {
    if !python() {
        return;
    }
    let fixture = HttpFixture::start(&[]);
    let (server, _) = started(&fixture).await;
    let tool = server.tool("slow").unwrap();
    let cancel = CancelToken::new();
    let pending = {
        let tool = tool.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move {
            tool.invoke(
                support::call(&tool, json!({"ms": 20_000}), 60_000),
                DeltaSink::discard(),
                cancel,
            )
            .await
        })
    };
    eventually("the call reaches the fixture", || {
        !fixture.of_kind("active").is_empty()
    })
    .await;
    let cancelled_at = std::time::Instant::now();
    cancel.cancel();
    let error = pending.await.unwrap().unwrap_err();
    assert_eq!(error.code, ErrorCode::Cancelled);
    eventually("the fixture sees the disconnect", || {
        !fixture.of_kind("disconnect").is_empty()
    })
    .await;
    assert!(cancelled_at.elapsed() < Duration::from_secs(2));
    // Closing the stream is the cancellation: no notifications/cancelled over HTTP.
    assert!(fixture.of_kind("notification").is_empty());
    server.stop().await;
}

#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[tokio::test]
async fn deadline_closes_the_stream() {
    if !python() {
        return;
    }
    let fixture = HttpFixture::start(&[]);
    let (server, _) = started(&fixture).await;
    let tool = server.tool("slow").unwrap();
    let error = invoke_within(&tool, json!({"ms": 20_000}), 500)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::DeadlineExceeded);
    eventually("the fixture sees the disconnect", || {
        !fixture.of_kind("disconnect").is_empty()
    })
    .await;
    server.stop().await;
}

#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[tokio::test]
async fn endless_sse_is_bounded_by_the_deadline() {
    if !python() {
        return;
    }
    let fixture = HttpFixture::start(&[]);
    let (server, _) = started(&fixture).await;
    let tool = server.tool("endless").unwrap();
    let error = invoke_within(&tool, json!({}), 500).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::DeadlineExceeded);
    server.stop().await;
}

#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[tokio::test]
async fn redirect_is_not_followed_and_the_token_never_leaves() {
    if !python() {
        return;
    }
    let token_dir = tempfile::tempdir().unwrap();
    let token_file = token_dir.path().join("token");
    std::fs::write(&token_file, "fixture-bearer-value\n").unwrap();
    let fixture = HttpFixture::start(&["--token-file", token_file.to_str().unwrap()]);
    let (server, _) = connect(
        &fixture,
        json!({"token": {"file": token_file.to_str().unwrap()}}),
        |_| {},
    );
    server.start().await.unwrap();
    assert!(fixture
        .requests("server/discover")
        .iter()
        .all(|request| request["authorization"] == "present"));
    let error = call(&server, "redirect", json!({})).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::ToolFailed);
    assert_eq!(reason(&error), "http_status");
    assert_eq!(error.data_member("status").unwrap(), 302);
    assert!(
        error.message.contains("redirects are not followed"),
        "{}",
        error.message
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(fixture.trapped().is_empty(), "{:?}", fixture.trapped());
    server.stop().await;
}

#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[tokio::test]
async fn oversized_body_fails_with_response_too_large() {
    if !python() {
        return;
    }
    let fixture = HttpFixture::start(&[]);
    let (server, _) = connect(&fixture, json!({}), |options| {
        options.http.max_response_bytes = 4096;
    });
    server.start().await.unwrap();
    for tool in ["big", "big_unsized", "big_event"] {
        let error = call(&server, tool, json!({"bytes": 10_000}))
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::ToolFailed, "{tool}");
        assert_eq!(reason(&error), "response_too_large", "{tool}");
        assert_eq!(error.data_member("limit").unwrap(), 4096, "{tool}");
        assert_eq!(
            error.data_member("bound").unwrap(),
            "mcp.http.max_response_bytes"
        );
    }
    // Within the bound.
    for tool in ["big", "big_unsized", "big_event"] {
        let value = call(&server, tool, json!({"bytes": 1000})).await.unwrap();
        assert_eq!(text(&value).len(), 1000, "{tool}");
    }
    server.stop().await;
}

#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[tokio::test]
async fn server_request_on_a_modern_stream_is_ignored_and_reported() {
    if !python() {
        return;
    }
    let fixture = HttpFixture::start(&[]);
    let (server, lines) = started(&fixture).await;
    let value = call(&server, "server_request", json!({})).await.unwrap();
    assert_eq!(text(&value), "answered");
    assert!(
        said(
            &lines,
            "on the response stream of a modern request; it is ignored"
        ),
        "{:?}",
        lines.lock().unwrap()
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(fixture.of_kind("answer").is_empty());
    server.stop().await;
}

#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[tokio::test]
async fn unauthorized_is_reported_without_the_token() {
    if !python() {
        return;
    }
    let token_dir = tempfile::tempdir().unwrap();
    let right = token_dir.path().join("right");
    let wrong = token_dir.path().join("wrong");
    std::fs::write(&right, "right-token-text").unwrap();
    std::fs::write(&wrong, "wrong-token-text").unwrap();
    let fixture = HttpFixture::start(&["--token-file", right.to_str().unwrap()]);

    // Without a token, and with the wrong one.
    for config in [
        json!({}),
        json!({"token": {"file": wrong.to_str().unwrap()}}),
    ] {
        let (server, lines) = connect(&fixture, config.clone(), |_| {});
        let error = server.start().await.unwrap_err();
        let shown = format!(
            "{error} {error:?} {:?} {:?}",
            server.config(),
            lines.lock().unwrap()
        );
        assert!(shown.contains("401"), "{shown}");
        assert!(!shown.contains("wrong-token-text"), "{shown}");
        assert!(!shown.contains("right-token-text"), "{shown}");
        server.stop().await;
    }

    // A call answered with 401 later.
    let (server, lines) = connect(
        &fixture,
        json!({"token": {"file": right.to_str().unwrap()}}),
        |_| {},
    );
    server.start().await.unwrap();
    let error = call(&server, "unauthorized", json!({})).await.unwrap_err();
    assert_eq!(reason(&error), "unauthorized");
    assert_eq!(error.data_member("status").unwrap(), 401);
    let shown = format!("{error:?} {:?}", lines.lock().unwrap());
    assert!(!shown.contains("right-token-text"), "{shown}");

    // A 5xx is retryable only for an idempotent tool; this one is not.
    let error = call(&server, "fail_500", json!({})).await.unwrap_err();
    assert_eq!(reason(&error), "http_status");
    assert_eq!(error.retryable, Some(false));
    server.stop().await;
}

#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[tokio::test]
async fn legacy_streamable_http_session_ping_and_delete() {
    if !python() {
        return;
    }
    let fixture = HttpFixture::start(&["--mode", "legacy"]);
    let (server, lines) = started(&fixture).await;
    assert_eq!(server.info().unwrap().era, reins_mcp::Era::Legacy);
    let value = call(&server, "echo", json!({"text": "legacy"}))
        .await
        .unwrap();
    assert_eq!(text(&value), "legacy");
    // initialize carries no session; everything after it carries the one the server set and
    // the negotiated version.
    let initialize = &fixture.requests("initialize")[0]["headers"];
    assert!(initialize.get("mcp-session-id").is_none());
    let call_headers = &fixture.requests("tools/call")[0]["headers"];
    assert_eq!(call_headers["mcp-session-id"], "sess-1");
    assert_eq!(call_headers["mcp-protocol-version"], "2025-11-25");
    assert!(!fixture.of_kind("notification").is_empty());
    // The ping on the response stream is answered with a POST in the session.
    eventually("the ping is answered", || {
        fixture
            .of_kind("answer")
            .iter()
            .any(|answer| answer["id"] == "ping-3" || answer["message"]["result"] == json!({}))
    })
    .await;
    let answer = &fixture.of_kind("answer")[0];
    assert_eq!(answer["headers"]["mcp-session-id"], "sess-1");
    server.stop().await;
    eventually("the session is ended with DELETE", || {
        !fixture.of_kind("delete").is_empty()
    })
    .await;
    assert_eq!(fixture.of_kind("delete")[0]["session"], "sess-1");
    assert!(said(&lines, "legacy server"), "{:?}", lines.lock().unwrap());
}

#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[tokio::test]
async fn legacy_session_expired_404_reopens() {
    if !python() {
        return;
    }
    let fixture = HttpFixture::start(&["--mode", "legacy", "--expire-after", "1"]);
    let (server, _) = started(&fixture).await;
    assert_eq!(
        text(&call(&server, "echo", json!({"text": "one"})).await.unwrap()),
        "one"
    );
    // The server forgets the session: the next call meets 404 and goes to a new session.
    assert_eq!(
        text(&call(&server, "echo", json!({"text": "two"})).await.unwrap()),
        "two"
    );
    assert_eq!(fixture.requests("initialize").len(), 2);
    let calls = fixture.requests("tools/call");
    assert_eq!(calls.last().unwrap()["headers"]["mcp-session-id"], "sess-2");
    assert_eq!(server.starts(), 2);
    server.stop().await;
}

#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[tokio::test]
async fn legacy_session_ids_must_be_visible_ascii() {
    if !python() {
        return;
    }
    let fixture = HttpFixture::start(&["--mode", "legacy", "--bad-session"]);
    let (server, _) = connect(&fixture, json!({}), |_| {});
    let error = server.start().await.unwrap_err();
    assert!(error.to_string().contains("session ID"), "{error}");
    server.stop().await;
}

#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[tokio::test]
async fn http_sse_2024_transport_is_refused() {
    if !python() {
        return;
    }
    let fixture = HttpFixture::start(&["--mode", "sse2024"]);
    let (server, _) = connect(&fixture, json!({}), |_| {});
    let error = server.start().await.unwrap_err();
    assert!(
        error.to_string().contains(
            "the HTTP+SSE transport of 2024-11-05 is not supported; use stdio or Streamable HTTP"
        ),
        "{error}"
    );
    server.stop().await;
}

#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[tokio::test]
async fn a_modern_server_without_discover_is_still_modern() {
    if !python() {
        return;
    }
    let fixture = HttpFixture::start(&["--no-discover"]);
    let (server, _) = started(&fixture).await;
    assert_eq!(server.info().unwrap().era, reins_mcp::Era::Modern);
    assert!(fixture.requests("initialize").is_empty());
    assert_eq!(
        text(&call(&server, "echo", json!({"text": "m"})).await.unwrap()),
        "m"
    );
    server.stop().await;
}

#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[tokio::test]
async fn wrong_content_type_is_invalid_message() {
    if !python() {
        return;
    }
    let fixture = HttpFixture::start(&[]);
    let (server, _) = started(&fixture).await;
    let error = call(&server, "html", json!({})).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::ToolFailed);
    assert_eq!(error.cause().unwrap().code, ErrorCode::InvalidMessage);
    // A stream that ends without the response: the outcome is unknown (the tool is not
    // idempotent).
    let error = call(&server, "early_close", json!({})).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::UnknownOutcome, "{error:?}");
    server.stop().await;
}

#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[tokio::test]
async fn concurrency_is_bounded() {
    if !python() {
        return;
    }
    let fixture = HttpFixture::start(&[]);
    let (server, _) = connect(&fixture, json!({}), |options| {
        options.http.max_concurrent = 4;
    });
    server.start().await.unwrap();
    let tool = server.tool("slow").unwrap();
    let calls: Vec<_> = (0..6)
        .map(|_| {
            let tool = tool.clone();
            tokio::spawn(async move { invoke(&tool, json!({"ms": 400})).await })
        })
        .collect();
    for call in calls {
        assert_eq!(text(&call.await.unwrap().unwrap()), "slept");
    }
    let peak = fixture
        .of_kind("active")
        .iter()
        .map(|event| event["active"].as_u64().unwrap())
        .max()
        .unwrap();
    assert_eq!(peak, 4);
    server.stop().await;
}

/// A legacy server that sends many requests on its response streams does not get more answers
/// in flight at once than `max_concurrent`: each stream posts its answers one at a time before it
/// is read further, and every message without a response waits for one of the
/// `max_concurrent` turns.
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[tokio::test]
async fn answers_to_a_legacy_server_are_bounded() {
    if !python() {
        return;
    }
    let fixture = HttpFixture::start(&["--mode", "legacy", "--answer-hold-ms", "100"]);
    let (server, _) = connect(&fixture, json!({}), |options| {
        options.http.max_concurrent = 2;
    });
    server.start().await.unwrap();
    let tool = server.tool("echo").unwrap();
    let calls: Vec<_> = (0..3)
        .map(|n| {
            let tool = tool.clone();
            tokio::spawn(async move {
                invoke(&tool, json!({"text": format!("t{n}"), "pings": 8})).await
            })
        })
        .collect();
    for (n, call) in calls.into_iter().enumerate() {
        assert_eq!(text(&call.await.unwrap().unwrap()), format!("t{n}"));
    }
    let at_results = fixture.of_kind("answer").len();
    eventually("every ping is answered", || {
        fixture.of_kind("answer").len() == 24
    })
    .await;
    let peak = fixture
        .of_kind("answer")
        .iter()
        .map(|event| event["answering"].as_u64().unwrap())
        .max()
        .unwrap();
    assert!(peak <= 2, "{peak} answers were in flight at once");
    // The answers of a stream are posted before its result is read.
    assert_eq!(at_results, 24);
    server.stop().await;
}

#[tokio::test]
async fn an_unreachable_server_is_unavailable_and_retryable() {
    // A port nothing listens on: bind one, then let it go.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let config: ServerConfig =
        serde_json::from_value(json!({"url": format!("http://127.0.0.1:{port}/mcp")})).unwrap();
    let lines = Arc::new(Mutex::new(Vec::new()));
    let server = McpServer::new("fx", config, options(&lines)).unwrap();
    let error = server.start().await.unwrap_err();
    assert!(error.to_string().contains("cannot be reached"), "{error}");
}
