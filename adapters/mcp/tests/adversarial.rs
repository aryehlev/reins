//! MCP servers that misbehave on purpose (`tests/fixtures/hostile_server.py`): crashes at every
//! stage, answers with wrong or repeated ids, requests and notifications nobody asked for, huge
//! or malformed output, cancellation ignored, listings that change, hostile schemas, endless
//! standard error, processes left holding the pipes, names with dots. The client must stay
//! bounded in time and memory, never confuse one call's answer with another's, and leave no
//! process behind.

mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use reins_core::call::{CancelToken, DeltaSink};
use reins_core::store::Store;
use reins_core::tool::Tool;
use reins_mcp::Era;
#[cfg(unix)]
use reins_mcp::{McpOptions, McpServer};
use reins_protocol::schema::CompiledSchema;
use reins_protocol::ErrorCode;
use serde_json::{json, Value};
use support::*;

fn text_of(value: &Value) -> &str {
    value["content"][0]["text"].as_str().unwrap()
}

/// The events of the fixture named `event`.
fn recorded(fx: &Fx, event: &str) -> Vec<Value> {
    fx.events()
        .into_iter()
        .filter(|recorded| recorded["event"] == event)
        .collect()
}

/// A call of `echo` works (on whatever process is running now, or a new one).
async fn still_works(fx: &Fx) {
    let value = invoke(&fx.tool("echo"), json!({"text": "still here"}))
        .await
        .unwrap();
    assert_eq!(text_of(&value), "still here");
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn servers_that_crash_while_starting() {
    if !python() {
        return;
    }
    let status = if cfg!(windows) {
        "exit code"
    } else {
        "exit status"
    };
    // At initialize (a legacy server).
    let fx = hostile(&["--legacy", "--crash-at", "initialize"]);
    let error = fx.server.start().await.unwrap_err();
    assert!(
        error
            .message
            .contains(&format!("exited during initialize ({status}: 9); ")),
        "{error}"
    );
    assert_eq!(fx.server.starts(), 1);
    assert!(fx.server.tools().is_empty());

    // At tools/list.
    let fx = hostile(&["--crash-at", "tools/list"]);
    let error = fx.server.start().await.unwrap_err();
    assert!(
        error
            .message
            .contains(&format!("exited during tools/list ({status}: 9); ")),
        "{error}"
    );

    // At the version probe: started again, as a legacy server, which then works.
    let fx = hostile(&["--crash-at", "server/discover"]);
    fx.server.start().await.unwrap();
    assert_eq!(fx.server.info().unwrap().era, Era::Legacy);
    assert_eq!(fx.server.starts(), 2);
    still_works(&fx).await;
    fx.server.stop().await;

    // Only when it is started again, after a crash in the middle of a call: the call fails with
    // unknown_outcome, and the next one, which needs a new process, says it cannot be started.
    let fx = hostile(&["--crash-at", "tools/list", "--crash-from", "2"]);
    fx.server.start().await.unwrap();
    let error = invoke(&fx.tool("crash"), json!({})).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::UnknownOutcome);
    let error = invoke(&fx.tool("echo"), json!({"text": "x"}))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ToolFailed);
    assert_eq!(error.data_member("reason").unwrap(), "server_unavailable");
    assert!(error.is_retryable());
    assert!(error.message.contains("tools/list"), "{}", error.message);
    fx.server.stop().await;
}

/// A wrong path or argument in a configuration makes the server exit at once. The error said only
/// that it exited: not how, and not where its own message went.
#[cfg(unix)]
#[tokio::test]
async fn a_server_that_exits_while_starting_says_how_and_where_its_output_is() {
    let start = |script: &str, options: McpOptions| {
        let command = json!({"command": ["sh", "-c", script]});
        let config = serde_json::from_value(command).unwrap();
        let server = McpServer::new("t", config, options).unwrap();
        async move { server.start().await.unwrap_err().message }
    };
    let fail = "echo 'no module s3cret' >&2; exit 3";
    let lines = Arc::new(Mutex::new(Vec::new()));
    assert_eq!(
        start(fail, options(&lines)).await,
        "the MCP server t exited during initialize (exit status: 3); its standard error went to \
         the diagnostics"
    );
    let said = "[the MCP server t] stderr: no module s3cret";
    assert!(lines.lock().unwrap().iter().any(|line| line == said));
    assert_eq!(
        start(fail, McpOptions::default()).await,
        "the MCP server t exited during initialize (exit status: 3); its standard error was \
         discarded, because diagnostics are off"
    );
    for (script, how) in [
        ("kill -KILL $$", "(signal: 9 (SIGKILL))"),
        // It answers the version probe, and its closed input is noticed before it exits.
        (
            "read probe; exec <&-; echo '{\"jsonrpc\": \"2.0\", \"id\": 1, \"error\": {\"code\": \
             -32601, \"message\": \"no\"}}'; i=0; while [ $i -lt 9999 ]; do i=$((i+1)); done; exit 4",
            "(exit status: 4)",
        ),
    ] {
        let message = start(script, McpOptions::default()).await;
        assert!(
            message.contains(&format!("exited during initialize {how}; ")),
            "{message}"
        );
    }
    // It closes its output and stays: how it ends after that is the client's doing.
    let message = start("exec >&-; sleep 30", options(&lines)).await;
    assert!(!message.contains("signal"), "{message}");
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn answers_with_wrong_or_repeated_ids_reach_no_other_call() {
    if !python() {
        return;
    }
    let fx = hostile(&[]);
    fx.server.start().await.unwrap();

    // Answered three times: the first answer counts, the others are dropped and reported, and
    // the next call gets its own answer.
    let value = invoke(&fx.tool("dup_reply"), json!({})).await.unwrap();
    assert_eq!(text_of(&value), "first");
    still_works(&fx).await;
    eventually("the repeated answers are reported", || {
        fx.lines()
            .iter()
            .filter(|line| line.contains("which no request is waiting for"))
            .count()
            >= 2
    })
    .await;

    // Answered with the id as a string, or with a null id: no answer for the call, which ends
    // at its deadline with notifications/cancelled.
    for tool in ["string_id", "null_id_error"] {
        let began = Instant::now();
        let error = invoke_within(&fx.tool(tool), json!({}), 400)
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::DeadlineExceeded, "{tool}");
        assert!(began.elapsed() < Duration::from_secs(5));
        let call = recorded(&fx, "call")
            .into_iter()
            .rfind(|call| call["name"] == tool)
            .unwrap();
        eventually("the call is cancelled at the server", || {
            fx.events().iter().any(|event| {
                event["event"] == "notification"
                    && event["method"] == "notifications/cancelled"
                    && event["params"]["requestId"] == call["id"]
            })
        })
        .await;
    }
    still_works(&fx).await;
    assert_eq!(fx.server.starts(), 1);

    // An id that is not an integer or a string is not JSON-RPC: the server is stopped, the call
    // is in doubt, and the next call starts a new process.
    let error = invoke(&fx.tool("float_id"), json!({})).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::UnknownOutcome);
    assert!(
        error.message.contains("not a JSON-RPC message"),
        "{}",
        error.message
    );
    still_works(&fx).await;
    assert_eq!(fx.server.starts(), 2);
    fx.server.stop().await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn requests_and_notifications_nobody_asked_for() {
    if !python() {
        return;
    }
    for legacy in [true, false] {
        let fx = hostile(if legacy { &["--legacy"] } else { &[] });
        unasked_for(&fx, legacy).await;
    }
}

/// The server's `unexpected` tool sends requests and notifications nobody asked for: in a
/// legacy session the requests are answered, in a modern one (where the client MUST NOT write
/// responses on stdio) they are not.
async fn unasked_for(fx: &Fx, legacy: bool) {
    fx.server.start().await.unwrap();
    let era = if legacy { Era::Legacy } else { Era::Modern };
    assert_eq!(fx.server.info().unwrap().era, era);
    let sink_deltas = Arc::new(Mutex::new(Vec::new()));
    let deltas = sink_deltas.clone();
    let tool = fx.tool("unexpected");
    // The tool waits for six answers, for at most `answer_wait` seconds.
    let wait = if legacy { 10 } else { 2 };
    let value = tool
        .invoke(
            call(
                &tool,
                json!({"method_bytes": 1 << 20, "answer_wait": wait}),
                30_000,
            ),
            DeltaSink::new(move |delta| deltas.lock().unwrap().push(delta)),
            CancelToken::new(),
        )
        .await
        .unwrap()
        .value;
    let answers: BTreeMap<String, Value> = serde_json::from_str(text_of(&value)).unwrap();
    if legacy {
        // ping is answered; every other request, a tools/call from the server included, is
        // refused with "method not found" (the client declares no capabilities).
        assert_eq!(answers["u5"]["result"], json!({}));
        for id in ["u1", "u2", "u3", "u4", "77"] {
            assert_eq!(
                answers[id]["error"]["code"], -32601,
                "{id}: {}",
                answers[id]
            );
        }
        // The answer to a request with a method of a megabyte does not repeat it.
        let refusal = answers["u4"]["error"]["message"].as_str().unwrap();
        assert!(refusal.len() < 1024, "{} bytes", refusal.len());
    } else {
        // Nothing is answered, not even ping (which MCP 2026-07-28 removed).
        assert!(answers.is_empty(), "{answers:?}");
        assert!(fx.said("sent the request \"ping\" outside a legacy session; it is ignored"));
        assert!(fx.said("sent the request \"roots/list\" outside a legacy session"));
    }
    // A progress notification without a number, or with parameters that are not an object,
    // reaches nobody.
    assert!(sink_deltas.lock().unwrap().is_empty());
    // Every diagnostic line stays short.
    eventually("the log notification is reported", || fx.said("log error")).await;
    for line in fx.lines() {
        assert!(
            line.len() <= 9 * 1024,
            "a diagnostic of {} bytes",
            line.len()
        );
    }
    still_works(fx).await;
    assert_eq!(fx.server.starts(), 1);
    fx.server.stop().await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn a_server_that_sends_requests_but_never_reads_the_answers_is_stopped() {
    if !python() {
        return;
    }
    // Only a legacy session answers requests from the server.
    let fx = hostile(&["--legacy"]);
    fx.server.start().await.unwrap();
    #[cfg(target_os = "linux")]
    let first = fx.server.pid().await.unwrap();
    let began = Instant::now();
    let error = invoke_within(
        &fx.tool("flood_requests"),
        json!({"count": 200_000}),
        60_000,
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, ErrorCode::UnknownOutcome, "{}", error.message);
    assert!(error.message.contains("still unread"), "{}", error.message);
    assert!(
        began.elapsed() < Duration::from_secs(30),
        "it took {:?}",
        began.elapsed()
    );
    #[cfg(target_os = "linux")]
    eventually("the flooding server is killed", || gone(first)).await;
    still_works(&fx).await;
    fx.server.stop().await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn lines_too_long_too_deep_or_not_utf8_end_the_connection() {
    if !python() {
        return;
    }
    let fx = hostile(&[]);
    fx.server.start().await.unwrap();
    for (tool, args, says) in [
        ("huge_line", json!({}), "at most 16777216 bytes"),
        ("deep", json!({"depth": 300}), "not JSON"),
        ("bad_utf8", json!({}), "not JSON"),
    ] {
        let starts = fx.server.starts();
        let error = invoke(&fx.tool(tool), args).await.unwrap_err();
        assert_eq!(
            error.code,
            ErrorCode::UnknownOutcome,
            "{tool}: {}",
            error.message
        );
        assert!(error.message.contains(says), "{tool}: {}", error.message);
        still_works(&fx).await;
        assert_eq!(fx.server.starts(), starts + 1, "{tool}");
    }
    // Half a line, then an exit: the call is in doubt, and the rest of the line is reported.
    let error = invoke(&fx.tool("partial_exit"), json!({}))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::UnknownOutcome);
    eventually("the cut line is reported", || {
        fx.said("ended its output in the middle of a line")
    })
    .await;
    still_works(&fx).await;
    fx.server.stop().await;
}

/// The serialized length of a value.
fn size(value: &Value) -> usize {
    value.to_string().len()
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[allow(deprecated)] // the store fallback of `McpOptions::artifacts`
async fn the_inline_value_stays_bounded_whatever_the_server_returns() {
    if !python() {
        return;
    }
    let store = store_with_run().await;
    let artifacts: Arc<dyn Store> = store.clone();
    let fx = hostile_named("fx", &[], json!({}), |options| {
        options.artifacts = Some(artifacts);
        options.max_inline_bytes = 4096;
    });
    fx.server.start().await.unwrap();
    for (tool, count) in [
        ("many_blocks", 100_000),
        ("many_links", 20_000),
        ("annotated", 5000),
    ] {
        let value = invoke(&fx.tool(tool), json!({"count": count}))
            .await
            .unwrap();
        assert!(
            size(&value) < 16 * 1024,
            "{tool}: {} bytes inline",
            size(&value)
        );
        let inline = value["content"].as_array().unwrap();
        let referenced: Vec<&Value> = inline
            .iter()
            .filter(|block| block.get("artifact").is_some())
            .collect();
        assert_eq!(referenced.len(), 16, "{tool}");
        let more = &value["more_content"];
        let rest = more["blocks"].as_u64().unwrap() as usize;
        assert_eq!(
            inline.len() + rest,
            count,
            "{tool}: every block is accounted for"
        );
        // The rest is readable as one artifact holding the converted blocks.
        let reference: reins_protocol::common::ArtifactRef =
            serde_json::from_value(more["artifact"].clone()).unwrap();
        let stored = store
            .artifact(&run(), reference.reference.as_str())
            .await
            .unwrap()
            .unwrap();
        let blocks: Vec<Value> = serde_json::from_slice(&stored.content).unwrap();
        assert_eq!(blocks.len(), rest, "{tool}");
        assert_eq!(blocks[0]["type"], inline[0]["type"], "{tool}");
    }
    // Without a store, nothing can go elsewhere: the content stays inline, as documented.
    let fx = hostile(&[]);
    fx.server.start().await.unwrap();
    let value = invoke(&fx.tool("many_blocks"), json!({"count": 1000}))
        .await
        .unwrap();
    assert_eq!(value["content"].as_array().unwrap().len(), 1000);
    fx.server.stop().await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[allow(deprecated)] // the store fallback of `McpOptions::artifacts`
async fn huge_errors_and_progress_are_cut() {
    if !python() {
        return;
    }
    let store = store_with_run().await;
    let artifacts: Arc<dyn Store> = store.clone();
    let fx = hostile_named("fx", &[], json!({}), |options| {
        options.artifacts = Some(artifacts);
        options.max_inline_bytes = 4096;
    });
    fx.server.start().await.unwrap();
    // A JSON-RPC error of megabytes: the message is cut, the data goes behind an artifact.
    let error = invoke(&fx.tool("huge_rpc_error"), json!({"bytes": 1 << 20}))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ToolFailed);
    let serialized = serde_json::to_string(&error).unwrap();
    assert!(serialized.len() < 16 * 1024, "{} bytes", serialized.len());
    let rpc_error = error.data_member("rpc_error").unwrap();
    assert_eq!(rpc_error["code"], -32000);
    assert!(rpc_error.get("data").is_none());
    let reference: reins_protocol::common::ArtifactRef =
        serde_json::from_value(rpc_error["data_artifact"].clone()).unwrap();
    let stored = store
        .artifact(&run(), reference.reference.as_str())
        .await
        .unwrap()
        .unwrap();
    let data: Value = serde_json::from_slice(&stored.content).unwrap();
    assert_eq!(data["blob"].as_str().unwrap().len(), 1 << 20);

    // A progress message of a megabyte is cut; ten thousand progress notifications arrive in
    // order.
    let deltas = Arc::new(Mutex::new(Vec::new()));
    let sink = {
        let deltas = deltas.clone();
        DeltaSink::new(move |delta| deltas.lock().unwrap().push(delta))
    };
    let tool = fx.tool("huge_progress");
    tool.invoke(
        call(&tool, json!({"bytes": 1 << 20}), 30_000),
        sink.clone(),
        CancelToken::new(),
    )
    .await
    .unwrap();
    let message = deltas.lock().unwrap()[0]["message"].as_str().unwrap().len();
    assert!(message <= 1024, "a progress message of {message} bytes");
    deltas.lock().unwrap().clear();
    let tool = fx.tool("progress_flood");
    tool.invoke(
        call(&tool, json!({"count": 10_000}), 30_000),
        sink,
        CancelToken::new(),
    )
    .await
    .unwrap();
    let progress: Vec<u64> = deltas
        .lock()
        .unwrap()
        .iter()
        .map(|delta| delta["progress"].as_u64().unwrap())
        .collect();
    assert_eq!(progress, (0..10_000).collect::<Vec<u64>>());
    fx.server.stop().await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn deadlines_and_cancellation_hold_against_a_server_that_ignores_them() {
    if !python() {
        return;
    }
    let fx = hostile(&[]);
    fx.server.start().await.unwrap();
    // The server ignores notifications/cancelled and answers late anyway.
    let began = Instant::now();
    let error = invoke_within(&fx.tool("ignore_cancel"), json!({"ms": 1500}), 300)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::DeadlineExceeded);
    assert!(began.elapsed() < Duration::from_millis(1200));
    eventually("the late answer arrives and is dropped", || {
        !recorded(&fx, "answered_late").is_empty() && fx.said("which no request is waiting for")
    })
    .await;
    still_works(&fx).await;

    // Cancelled by the engine while the server ignores it.
    let tool = fx.tool("ignore_cancel");
    let cancel = CancelToken::new();
    let calling = {
        let (tool, cancel) = (tool.clone(), cancel.clone());
        tokio::spawn(async move {
            tool.invoke(
                call(&tool, json!({"ms": 2000}), 30_000),
                DeltaSink::discard(),
                cancel,
            )
            .await
        })
    };
    eventually("the call reaches the server", || {
        recorded(&fx, "call")
            .iter()
            .filter(|call| call["name"] == "ignore_cancel")
            .count()
            == 2
    })
    .await;
    let began = Instant::now();
    cancel.cancel();
    let error = calling.await.unwrap().unwrap_err();
    assert_eq!(error.code, ErrorCode::Cancelled);
    assert!(began.elapsed() < Duration::from_millis(1000));
    fx.server.stop().await;

    // Cancelled while the server is still starting: nothing is left running.
    let fx = hostile(&["--start-delay-ms", "30000"]);
    let tool_server = fx.server.clone();
    let cancel = CancelToken::new();
    let calling = {
        let cancel = cancel.clone();
        tokio::spawn(async move { tool_server.start().await.map(|()| cancel) })
    };
    eventually("the process starts", || !recorded(&fx, "start").is_empty()).await;
    let pid = recorded(&fx, "start")[0]["pid"].as_u64().unwrap() as u32;
    calling.abort();
    let _ = calling.await;
    #[cfg(target_os = "linux")]
    eventually("the process of the abandoned start is killed", || gone(pid)).await;
    let _ = pid;
    fx.server.stop().await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn a_server_that_exits_while_a_child_holds_its_pipes() {
    if !python() {
        return;
    }
    let fx = hostile(&[]);
    fx.server.start().await.unwrap();
    let began = Instant::now();
    let error = invoke_within(&fx.tool("orphan"), json!({}), 60_000)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::UnknownOutcome, "{}", error.message);
    assert!(error.message.contains("exited"), "{}", error.message);
    assert!(
        began.elapsed() < Duration::from_secs(10),
        "the call waited {:?} for a server that had exited",
        began.elapsed()
    );
    let child = recorded(&fx, "orphan")[0]["child"].as_u64().unwrap() as u32;
    #[cfg(target_os = "linux")]
    eventually("the child holding the pipes is killed", || gone(child)).await;
    let _ = child;
    still_works(&fx).await;
    fx.server.stop().await;
}

/// The child has a session of its own, so killing the server's group does not reach it and its
/// copies of the pipes stay open: the calls end all the same, soon after the server did.
#[cfg(unix)]
#[tokio::test]
async fn a_server_that_exits_while_a_detached_child_holds_its_pipes() {
    if !python() {
        return;
    }
    let fx = hostile(&[]);
    fx.server.start().await.unwrap();
    let began = Instant::now();
    let error = invoke_within(&fx.tool("orphan"), json!({"detached": true}), 60_000)
        .await
        .unwrap_err();
    let child = recorded(&fx, "orphan")[0]["child"].as_u64().unwrap();
    let ended = std::process::Command::new("kill")
        .args(["-KILL", &child.to_string()])
        .status()
        .unwrap();
    assert!(ended.success(), "the detached child was still running");
    assert_eq!(error.code, ErrorCode::UnknownOutcome, "{}", error.message);
    assert!(error.message.contains("exited"), "{}", error.message);
    assert!(
        began.elapsed() < Duration::from_secs(10),
        "the call waited {:?} for a server that had exited",
        began.elapsed()
    );
    assert!(fx.said("a process it started still holds its output"));
    still_works(&fx).await;
    fx.server.stop().await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn a_server_that_closes_its_input_fails_its_calls_at_once() {
    if !python() {
        return;
    }
    let fx = hostile(&["--close-stdin-after-list"]);
    fx.server.start().await.unwrap();
    eventually("the server closed its input", || {
        !recorded(&fx, "closed_stdin").is_empty()
    })
    .await;
    #[cfg(target_os = "linux")]
    let first = fx.server.pid().await.unwrap();
    let began = Instant::now();
    let error = invoke_within(&fx.tool("echo"), json!({"text": "x"}), 60_000)
        .await
        .unwrap_err();
    assert!(
        began.elapsed() < Duration::from_secs(10),
        "the call waited {:?}",
        began.elapsed()
    );
    assert!(
        error.message.contains("stopped reading its input"),
        "{}",
        error.message
    );
    #[cfg(target_os = "linux")]
    eventually("the server is stopped", || gone(first)).await;
    fx.server.stop().await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn the_tool_list_can_change_from_one_process_to_the_next() {
    if !python() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let tool =
        |name: &str| json!({"name": name, "description": name, "inputSchema": {"type": "object"}});
    let file = listing(
        dir.path(),
        &json!([tool("echo"), tool("crash"), tool("list_changed")]),
    );
    let fx = hostile(&["--tools", &file]);
    fx.server.start().await.unwrap();
    let names = |fx: &Fx| -> BTreeSet<String> {
        fx.server
            .tools()
            .iter()
            .map(|tool| tool.mcp_name().to_owned())
            .collect()
    };
    assert_eq!(
        names(&fx),
        BTreeSet::from(["echo".into(), "crash".into(), "list_changed".into()])
    );
    let echo = fx.tool("echo");
    // A change notification changes nothing until a new process lists the tools.
    invoke(&fx.tool("list_changed"), json!({})).await.unwrap();
    invoke(&echo, json!({"text": "x"})).await.unwrap();
    listing(
        dir.path(),
        &json!([tool("pid"), tool("crash"), {"name": "list_changed", "inputSchema": {"type": "string"}}]),
    );
    assert_eq!(names(&fx).len(), 3);
    assert!(fx.server.tool("pid").is_none());
    // The next process lists other tools: they are what the server offers from now on.
    invoke(&fx.tool("crash"), json!({})).await.unwrap_err();
    fx.server.start().await.unwrap();
    assert_eq!(fx.server.starts(), 2);
    assert_eq!(names(&fx), BTreeSet::from(["pid".into(), "crash".into()]));
    assert!(fx.server.tool("echo").is_none());
    assert_eq!(
        fx.server
            .skipped()
            .iter()
            .map(|skipped| skipped.name.as_str())
            .collect::<Vec<_>>(),
        ["list_changed"]
    );
    // A handle from the earlier listing still names its tool; the server no longer knows it.
    let error = invoke(&echo, json!({"text": "x"})).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::ValidationFailed, "{}", error.message);
    assert!(error.message.contains("Unknown tool"), "{}", error.message);
    let value = invoke(&fx.tool("pid"), json!({})).await.unwrap();
    assert!(text_of(&value).contains("\"start\": 2"));
    fx.server.stop().await;
}

/// `levels` definitions, each an `anyOf` of two references to the next.
fn doubling(levels: usize) -> Value {
    let mut defs = serde_json::Map::new();
    for level in 0..levels {
        let next = format!("#/$defs/a{}", level + 1);
        defs.insert(
            format!("a{level}"),
            json!({"anyOf": [{"$ref": next}, {"$ref": next}]}),
        );
    }
    defs.insert(
        format!("a{levels}"),
        json!({"type": "string", "minLength": 5}),
    );
    json!({"type": "object", "$defs": defs, "properties": {"x": {"$ref": "#/$defs/a0"}}})
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn hostile_schemas_are_not_offered() {
    if !python() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    // Deeper than 64 levels, though not beyond what a message may nest (128).
    let mut deep = json!({"type": "string"});
    for _ in 0..35 {
        deep = json!({"type": "object", "properties": {"d": deep}});
    }
    let tools = json!([
        {"name": "echo", "inputSchema": {"type": "object"}},
        {"name": "doubling", "inputSchema": doubling(40)},
        {"name": "recursive_twice", "inputSchema": {"type": "object", "$defs": {"n": {"anyOf": [
            {"type": "object", "properties": {"c": {"$ref": "#/$defs/n"}}},
            {"type": "object", "properties": {"c": {"$ref": "#/$defs/n"}}}
        ]}}, "properties": {"x": {"$ref": "#/$defs/n"}}}},
        {"name": "self_loop", "inputSchema": {"type": "object", "properties": {"x": {"$ref": "#/$defs/a"}}, "$defs": {"a": {"anyOf": [{"type": "string"}, {"$ref": "#/$defs/a"}]}}}},
        {"name": "file_ref", "inputSchema": {"type": "object", "properties": {"x": {"$ref": "file:///etc/passwd"}}}},
        {"name": "too_deep", "inputSchema": deep},
        {"name": "too_big", "inputSchema": {"type": "object", "description": "x".repeat(300 * 1024)}},
        {"name": "output_doubling", "inputSchema": {"type": "object"}, "outputSchema": doubling(40)},
        {"name": "long_description", "description": "d".repeat(1 << 20), "inputSchema": {"type": "object"}},
        // Recursive schemas a server may legitimately declare.
        {"name": "tree", "inputSchema": {"type": "object", "$defs": {"node": {"type": "object", "properties": {"name": {"type": "string"}, "children": {"type": "array", "items": {"$ref": "#/$defs/node"}}}, "required": ["name"]}}, "properties": {"root": {"$ref": "#/$defs/node"}}}},
        {"name": "json_value", "inputSchema": {"type": "object", "$defs": {"v": {"anyOf": [{"type": "string"}, {"type": "number"}, {"type": "boolean"}, {"type": "null"}, {"type": "array", "items": {"$ref": "#/$defs/v"}}, {"type": "object", "additionalProperties": {"$ref": "#/$defs/v"}}]}}, "properties": {"value": {"$ref": "#/$defs/v"}}}},
    ]);
    let file = listing(dir.path(), &tools);
    let fx = hostile(&["--tools", &file]);
    let began = Instant::now();
    fx.server.start().await.unwrap();
    assert!(
        began.elapsed() < Duration::from_secs(10),
        "{:?}",
        began.elapsed()
    );
    let skipped: BTreeMap<String, String> = fx
        .server
        .skipped()
        .into_iter()
        .map(|skipped| (skipped.name, skipped.reason))
        .collect();
    let expect = [
        ("doubling", "more than 4096 times"),
        ("recursive_twice", "more than 4096 times"),
        ("self_loop", "refers to itself"),
        ("file_ref", "cannot be used"),
        ("too_deep", "levels deep"),
        ("too_big", "bytes long"),
        ("output_doubling", "outputSchema"),
    ];
    assert_eq!(
        skipped.keys().map(String::as_str).collect::<BTreeSet<_>>(),
        expect
            .iter()
            .map(|(name, _)| *name)
            .collect::<BTreeSet<_>>()
    );
    for (name, reason) in expect {
        assert!(skipped[name].contains(reason), "{name}: {}", skipped[name]);
    }
    let offered: BTreeSet<String> = fx
        .server
        .tools()
        .iter()
        .map(|tool| tool.mcp_name().to_owned())
        .collect();
    assert_eq!(
        offered,
        BTreeSet::from([
            "echo".into(),
            "tree".into(),
            "json_value".into(),
            "long_description".into()
        ])
    );
    let description = fx.tool("long_description").spec().description;
    assert!(
        description.len() <= 8 * 1024 + 4,
        "{} bytes",
        description.len()
    );
    assert!(fx.said("the description of the tool long_description is 1048576 bytes long"));
    // What is offered, the engine can check arguments against quickly, however wrong they are
    // (the engine reports every error, which is what grows exponentially).
    let mut wrong = json!(1);
    for _ in 0..100 {
        wrong = json!({"c": wrong, "name": 1, "children": [{"children": [2]}, 2]});
    }
    let args = json!({"x": wrong, "root": wrong, "value": wrong});
    for tool in fx.server.tools() {
        let schema = CompiledSchema::compile(tool.spec().input_schema.as_value()).unwrap();
        let began = Instant::now();
        let _ = schema.validate(&args);
        assert!(
            began.elapsed() < Duration::from_secs(2),
            "{}: {:?}",
            tool.mcp_name(),
            began.elapsed()
        );
    }
    fx.server.stop().await;

    // A listing nested deeper than a message may be is not JSON-RPC: the start fails at once.
    let mut deeper = json!({"type": "string"});
    for _ in 0..70 {
        deeper = json!({"type": "object", "properties": {"d": deeper}});
    }
    let file = listing(
        dir.path(),
        &json!([{"name": "deeper", "inputSchema": deeper}]),
    );
    let fx = hostile(&["--tools", &file]);
    let error = fx.server.start().await.unwrap_err();
    assert!(error.message.contains("recursion limit"), "{error}");
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn floods_of_standard_error_never_block_the_server() {
    if !python() {
        return;
    }
    // With diagnostics, and without (the stream is drained either way).
    for diagnostics in [true, false] {
        let fx = hostile_named("fx", &["--stderr-at-start", "16"], json!({}), |options| {
            if !diagnostics {
                options.diagnostics = None;
            }
        });
        fx.server.start().await.unwrap();
        for lines in [true, false] {
            let began = Instant::now();
            let value = invoke(&fx.tool("stderr_flood"), json!({"mib": 64, "lines": lines}))
                .await
                .unwrap();
            assert_eq!(text_of(&value), "flooded stderr");
            assert!(
                began.elapsed() < Duration::from_secs(30),
                "{:?}",
                began.elapsed()
            );
        }
        fx.server.stop().await;
        for line in fx.lines() {
            assert!(
                line.len() <= 9 * 1024,
                "a diagnostic of {} bytes",
                line.len()
            );
        }
        if diagnostics {
            // A line without an end is passed on, cut, once the stream ends.
            assert!(fx.said("more bytes)"), "a line without an end is cut");
        }
    }
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn calls_in_flight_when_the_server_crashes_all_end() {
    if !python() {
        return;
    }
    let fx = hostile(&[]);
    fx.server.start().await.unwrap();
    let mut calls = Vec::new();
    for _ in 0..20 {
        let slow = fx.tool("slow");
        calls.push(tokio::spawn(async move {
            invoke_within(&slow, json!({"ms": 60_000}), 60_000).await
        }));
    }
    eventually("every call reaches the server", || {
        recorded(&fx, "call").len() == 20
    })
    .await;
    let began = Instant::now();
    invoke(&fx.tool("crash"), json!({})).await.unwrap_err();
    for call in calls {
        let error = call.await.unwrap().unwrap_err();
        assert_eq!(error.code, ErrorCode::UnknownOutcome);
    }
    assert!(began.elapsed() < Duration::from_secs(10));
    still_works(&fx).await;
    fx.server.stop().await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn names_with_dots_cases_and_lengths() {
    if !python() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let longest = "l".repeat(128 - "mcp.fx.".len());
    let too_long = "l".repeat(129 - "mcp.fx.".len());
    let names = [
        "echo",
        "Echo",
        "a.b",
        "a..b",
        ".",
        "x.",
        ".hidden",
        "-dash",
        "fy.echo",
        &longest,
        &too_long,
        "a/b",
        "",
        "ünicode",
        "has space",
    ];
    let tools: Vec<Value> = names
        .iter()
        .map(|name| json!({"name": name, "inputSchema": {"type": "object"}}))
        .collect();
    let file = listing(dir.path(), &Value::Array(tools));
    let fx = hostile_named("fx", &["--tools", &file], json!({}), |_| {});
    let fy = hostile_named("fy", &["--tools", &file], json!({}), |_| {});
    fx.server.start().await.unwrap();
    fy.server.start().await.unwrap();
    let offered = [
        "echo", "Echo", "a.b", "a..b", ".", "x.", ".hidden", "-dash", "fy.echo", &longest,
    ];
    let mut every = BTreeSet::new();
    for fixture in [&fx, &fy] {
        let server = fixture.server.name().to_owned();
        let tools = fixture.server.tools();
        assert_eq!(tools.len(), offered.len(), "{server}");
        for name in offered {
            let tool = fixture.tool(name);
            let reins = tool.spec().name.as_str().to_owned();
            assert_eq!(reins, format!("mcp.{server}.{name}"));
            assert_eq!(
                reins_mcp::split_tool_name(&reins),
                Some((server.as_str(), name))
            );
            assert!(every.insert(reins), "two tools share a name");
        }
        let skipped: BTreeSet<String> = fixture
            .server
            .skipped()
            .into_iter()
            .map(|skipped| skipped.name)
            .collect();
        assert_eq!(
            skipped,
            BTreeSet::from([
                too_long.clone(),
                "a/b".into(),
                "".into(),
                "ünicode".into(),
                "has space".into()
            ]),
            "{server}"
        );
    }
    // mcp.fx.fy.echo is the tool "fy.echo" of fx, never the tool "echo" of fy.
    assert!(every.contains("mcp.fx.fy.echo") && every.contains("mcp.fy.echo"));
    // Each call goes to the tool it names.
    for name in ["Echo", "a..b", ".", "fy.echo"] {
        let error = invoke(&fx.tool(name), json!({})).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::ValidationFailed, "{name}");
        let call = recorded(&fx, "call").pop().unwrap();
        assert_eq!(call["name"], name);
    }
    fx.server.stop().await;
    fy.server.stop().await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn stopping_a_server_while_it_starts_is_prompt() {
    if !python() {
        return;
    }
    // The server takes 30 seconds to answer anything; starting may take 15.
    let fx = hostile(&["--start-delay-ms", "30000"]);
    let starting = {
        let server = fx.server.clone();
        tokio::spawn(async move { server.start().await })
    };
    eventually("the process starts", || !recorded(&fx, "start").is_empty()).await;
    let pid = recorded(&fx, "start")[0]["pid"].as_u64().unwrap() as u32;
    let began = Instant::now();
    fx.server.stop().await;
    assert!(
        began.elapsed() < Duration::from_secs(3),
        "stopping waited {:?} for the start",
        began.elapsed()
    );
    let error = starting.await.unwrap().unwrap_err();
    assert!(error.message.contains("was stopped"), "{error}");
    #[cfg(target_os = "linux")]
    eventually("the starting process is killed", || gone(pid)).await;
    let _ = pid;
    // Stopped for good: no call starts it again.
    let error = fx.server.start().await.unwrap_err();
    assert!(error.message.contains("was stopped"), "{error}");
    assert_eq!(fx.server.starts(), 1);
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn a_modern_server_that_floods_requests_gets_no_answers() {
    if !python() {
        return;
    }
    // In MCP 2026-07-28 the client writes no responses on stdio: a flood of requests is
    // dropped as it arrives (nothing piles up), and only the first few are reported.
    let fx = hostile(&[]);
    fx.server.start().await.unwrap();
    let error = invoke_within(&fx.tool("flood_requests"), json!({"count": 200_000}), 3_000)
        .await
        .unwrap_err();
    // The flooding tool never answers; the call ends at its deadline, not for unread answers.
    assert_eq!(error.code, ErrorCode::DeadlineExceeded, "{}", error.message);
    eventually("the flood is read", || {
        fx.said("further requests from the server are ignored without a diagnostic")
    })
    .await;
    let reported = fx
        .lines()
        .iter()
        .filter(|line| line.contains("outside a legacy session"))
        .count();
    assert_eq!(reported, 8, "{:?}", fx.lines());
    assert!(!fx.said("still unread"));
    fx.server.stop().await;
}

/// `count` tools named `t<index>`, each with a description of `description` bytes.
fn many_tools(count: usize, description: usize) -> Value {
    Value::Array(
        (0..count)
            .map(|index| {
                json!({
                    "name": format!("t{index}"),
                    "description": "d".repeat(description),
                    "inputSchema": {"type": "object"},
                })
            })
            .collect(),
    )
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn listings_with_too_many_tools_or_bytes_do_not_start() {
    if !python() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    // 1024 tools are accepted, on one page or on many.
    let file = listing(dir.path(), &many_tools(1024, 8));
    for args in [
        vec!["--tools", &file],
        vec!["--tools", &file, "--page-size", "100"],
    ] {
        let fx = hostile(&args);
        fx.server.start().await.unwrap();
        assert_eq!(fx.server.tools().len(), 1024);
        fx.server.stop().await;
    }
    // 1025 are not, wherever the page breaks fall.
    let file = listing(dir.path(), &many_tools(1025, 8));
    for args in [
        vec!["--tools", &file],
        vec!["--tools", &file, "--page-size", "100"],
    ] {
        let fx = hostile(&args);
        let error = fx.server.start().await.unwrap_err();
        assert!(
            error.message.contains("lists more than 1024 tools"),
            "{error}"
        );
        fx.server.stop().await;
    }
    // Nor are more than 16 MiB of tools, even in pages of one tool well under the line limit.
    let file = listing(dir.path(), &many_tools(17, 1 << 20));
    let fx = hostile(&["--tools", &file, "--page-size", "1"]);
    let error = fx.server.start().await.unwrap_err();
    assert!(
        error
            .message
            .contains("lists tools of more than 16777216 bytes"),
        "{error}"
    );
    assert!(fx.server.tools().is_empty());
    fx.server.stop().await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn defining_the_tools_of_a_listing_is_bounded_by_init_ms() {
    if !python() {
        return;
    }
    // Each tool of this listing takes a tenth of a second to define (its description is cut,
    // and the diagnostic that says so blocks): a hundred take ten seconds, more than init_ms.
    let dir = tempfile::tempdir().unwrap();
    let file = listing(dir.path(), &many_tools(100, 9 * 1024));
    let lines = Arc::new(Mutex::new(Vec::new()));
    let fx = hostile_named("fx", &["--tools", &file], json!({}), |options| {
        let lines = lines.clone();
        *options = options.clone().with_diagnostics(move |line| {
            if line.contains("it is cut at") {
                std::thread::sleep(Duration::from_millis(100));
            }
            lines.lock().unwrap().push(line.to_owned());
        });
        options.init_ms = 3_000;
    });
    let began = Instant::now();
    let error = fx.server.start().await.unwrap_err();
    assert!(
        error.message.contains("did not start within 3000 ms"),
        "{error}"
    );
    assert!(
        began.elapsed() < Duration::from_secs(8),
        "the start took {:?}",
        began.elapsed()
    );
    // It gave up half-way through the listing.
    let cut = lines
        .lock()
        .unwrap()
        .iter()
        .filter(|line| line.contains("it is cut at"))
        .count();
    assert!(cut < 100, "{cut} descriptions were cut");
    fx.server.stop().await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn stopping_never_waits_for_a_start_that_holds_on() {
    if !python() {
        return;
    }
    // A start that is not driven any more (its task is busy, or its future is kept but not
    // polled) must not keep `stop` waiting.
    let fx = hostile(&["--start-delay-ms", "30000"]);
    let mut start = Box::pin(fx.server.start());
    tokio::select! {
        result = &mut start => panic!("the start ended: {result:?}"),
        () = eventually("the process starts", || !recorded(&fx, "start").is_empty()) => {}
    }
    let pid = recorded(&fx, "start")[0]["pid"].as_u64().unwrap() as u32;
    let stopped = tokio::time::timeout(Duration::from_secs(5), fx.server.stop()).await;
    assert!(stopped.is_ok(), "stop waited for the start");
    // Once driven again, the start sees that the server was stopped and kills its process.
    let error = start.await.unwrap_err();
    assert!(error.message.contains("was stopped"), "{error}");
    #[cfg(target_os = "linux")]
    eventually("the starting process is killed", || gone(pid)).await;
    let _ = pid;
    let error = fx.server.start().await.unwrap_err();
    assert!(error.message.contains("was stopped"), "{error}");
    assert_eq!(fx.server.starts(), 1);
}
