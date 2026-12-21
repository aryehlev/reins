//! Input requests of modern servers (MCP 2026-07-28, multi round-trip requests): roots answered
//! inside the call, elicitation and sampling through the `input_required` failure and the
//! companion tool `mcp.<server>`, the bounds, and the legacy era, which keeps refusing them.

mod support;

use std::sync::Arc;
use std::time::Duration;

use reins_core::call::{CancelToken, DeltaSink};
use reins_core::tool::{Tool, ToolCall};
use reins_mcp::{companion_name, companion_server, McpCompanion};
use reins_protocol::common::ChatFeature;
use reins_protocol::common::WorkspaceHandle;
use reins_protocol::ident::{Id, RunId};
use reins_protocol::model::ChatRequest;
use reins_protocol::schema::CompiledSchema;
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::{json, Value};
use support::*;

/// Every input setting enabled: roots, elicitation and sampling on the role `helper`.
fn enabled() -> Value {
    json!({"roots": true, "elicitation": true, "sampling": {"role": "helper"}})
}

/// A started modern fixture with the input tools and `config`.
async fn input_server(config: Value, tweak: impl FnOnce(&mut reins_mcp::McpOptions)) -> Fx {
    let fx = server_with(&["--era", "modern", "--input"], config, tweak);
    fx.server.start().await.unwrap();
    fx
}

fn the_run() -> RunId {
    run()
}

fn other_run() -> RunId {
    RunId::new("run_other").unwrap()
}

/// A call of the tool `tool` of the fixture with `args` in the run `run`, whose workspace root
/// is `root`.
fn tool_call(fx: &Fx, tool: &str, args: Value, root: Option<&str>) -> ToolCall {
    let mut call = call(&fx.tool(tool), args, 30_000);
    if let Some(root) = root {
        call.handle = Some(WorkspaceHandle {
            id: Id::new("ws_1").unwrap(),
            kind: reins_protocol::common::WorkspaceKind::Local,
            root: Some(root.to_owned()),
            revision: Id::new("rev_1").unwrap(),
            grants: Vec::new(),
        });
    }
    call
}

async fn invoke_call(tool: &dyn Tool, call: ToolCall) -> Result<Value, ErrorObject> {
    tool.invoke(call, DeltaSink::discard(), CancelToken::new())
        .await
        .map(|output| output.value)
}

/// Continue `continuation` with `responses` through the companion tool, in `run`.
async fn resume(
    companion: &McpCompanion,
    continuation: &Value,
    responses: Value,
    run: RunId,
) -> Result<Value, ErrorObject> {
    let args = json!({"continuation": continuation, "responses": responses});
    let mut call = ToolCall::for_test(companion.spec().name, args.as_object().unwrap().clone());
    call.effect = Id::new("effect_2").unwrap();
    call.run = run;
    call.deadline_ms = 30_000;
    invoke_call(companion, call).await
}

fn companion(fx: &Fx) -> Arc<McpCompanion> {
    fx.server
        .companion()
        .expect("the server has a companion tool")
}

/// The text of the first content block of a value.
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

/// The `input_required` data of an error, checked against the published schema.
fn input_required(error: &ErrorObject) -> Value {
    assert_eq!(error.code, ErrorCode::ToolFailed, "{error:?}");
    assert_eq!(reason(error), "input_required", "{error:?}");
    let data = Value::Object(error.data.clone().unwrap());
    let schema: Value = serde_json::from_str(
        &std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("schema/input-required.schema.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let compiled = CompiledSchema::compile(&schema).unwrap();
    if let Err(issues) = compiled.validate(&data) {
        panic!("the input_required data {data} fails the schema: {issues:?}");
    }
    data
}

#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[tokio::test]
async fn capabilities_follow_settings() {
    if !python() {
        return;
    }
    let capabilities = |fx: &Fx| {
        fx.requests("tools/call")[0]["meta"]["io.modelcontextprotocol/clientCapabilities"].clone()
    };
    let fx = input_server(enabled(), |_| {}).await;
    invoke(&fx.tool("echo"), json!({"text": "x"}))
        .await
        .unwrap();
    assert_eq!(
        capabilities(&fx),
        json!({"roots": {}, "sampling": {}, "elicitation": {"form": {}, "url": {}}})
    );
    fx.server.stop().await;

    let fx = input_server(json!({"elicitation": true}), |_| {}).await;
    invoke(&fx.tool("echo"), json!({"text": "x"}))
        .await
        .unwrap();
    assert_eq!(
        capabilities(&fx),
        json!({"elicitation": {"form": {}, "url": {}}})
    );
    fx.server.stop().await;

    let fx = input_server(json!({}), |_| {}).await;
    invoke(&fx.tool("echo"), json!({"text": "x"}))
        .await
        .unwrap();
    assert_eq!(capabilities(&fx), json!({}));
    assert!(fx.server.companion().is_none());
    fx.server.stop().await;

    // A legacy server is told about roots only: it would send the other requests on the
    // connection, where this client does not serve them.
    let fx = server_with(&["--era", "legacy"], enabled(), |_| {});
    fx.server.start().await.unwrap();
    assert_eq!(
        fx.requests("initialize")[0]["params"]["capabilities"],
        json!({"roots": {}})
    );
    fx.server.stop().await;
}

#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[tokio::test]
async fn roots_only_is_answered_inside_the_call() {
    if !python() {
        return;
    }
    let fx = input_server(json!({"roots": true}), |_| {}).await;
    let root = tempfile::tempdir().unwrap();
    let root_path = root.path().to_str().unwrap();
    let value = invoke_call(
        fx.tool("where").as_ref(),
        tool_call(&fx, "where", json!({}), Some(root_path)),
    )
    .await
    .unwrap();
    let expected = url::Url::from_file_path(root.path()).unwrap();
    let roots: Value = serde_json::from_str(&text(&value)).unwrap();
    assert_eq!(
        roots,
        json!({"roots": [{"uri": expected.as_str(), "name": "workspace"}]})
    );
    // One invoke, two requests: the second carries the roots answer.
    let calls = fx.requests("tools/call");
    assert_eq!(calls.len(), 2);
    assert!(calls[0]["params"].get("inputResponses").is_none());
    assert_eq!(calls[1]["params"]["inputResponses"]["roots"], roots);

    // Without a workspace there are no roots to give.
    let value = invoke(&fx.tool("where"), json!({})).await.unwrap();
    assert_eq!(text(&value), r#"{"roots": []}"#);
    fx.server.stop().await;
}

#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[tokio::test]
async fn undeclared_input_is_a_protocol_violation() {
    if !python() {
        return;
    }
    // MRTR server rule 7: a server must not send a kind of input request the client did not
    // declare. The client fails the call rather than answering for the server.
    let fx = input_server(json!({}), |_| {}).await;
    for tool in ["where", "ask_name", "summarize"] {
        let error = invoke(&fx.tool(tool), json!({})).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::ToolFailed, "{tool}");
        assert_eq!(reason(&error), "undeclared_input", "{tool}: {error:?}");
    }
    // Elicitation declared, sampling not.
    let fx2 = input_server(json!({"elicitation": true}), |_| {}).await;
    let error = invoke(&fx2.tool("summarize"), json!({})).await.unwrap_err();
    assert_eq!(reason(&error), "undeclared_input");
    fx.server.stop().await;
    fx2.server.stop().await;
}

#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[tokio::test]
async fn elicitation_fails_with_the_structured_shape() {
    if !python() {
        return;
    }
    let fx = input_server(enabled(), |_| {}).await;
    let companion = companion(&fx);

    // A form.
    let error = invoke(&fx.tool("ask_name"), json!({})).await.unwrap_err();
    assert_eq!(
        error.message,
        "the MCP tool ask_name of the server fx needs input before it can complete"
    );
    let data = input_required(&error);
    assert_eq!(data["server"], "fx");
    assert_eq!(data["tool"], "ask_name");
    assert_eq!(data["expires_in_ms"], 86_400_000);
    let request = &data["input_requests"]["name"];
    assert_eq!(request["kind"], "elicitation");
    assert_eq!(request["mode"], "form");
    assert_eq!(
        request["prompt"],
        "The MCP server fx asks: What is your name?"
    );
    let accept = &request["schema"]["oneOf"][0];
    assert_eq!(
        accept["properties"]["content"]["properties"]["name"],
        json!({"type": "string", "minLength": 1})
    );
    let value = resume(
        &companion,
        &data["continuation"],
        json!({"name": {"action": "accept", "content": {"name": "Ada"}}}),
        the_run(),
    )
    .await
    .unwrap();
    assert_eq!(text(&value), "hello Ada");

    // A declined form: the server gets the action alone.
    let error = invoke(&fx.tool("ask_name"), json!({})).await.unwrap_err();
    let data = input_required(&error);
    let value = resume(
        &companion,
        &data["continuation"],
        json!({"name": {"action": "decline"}}),
        the_run(),
    )
    .await
    .unwrap();
    assert_eq!(text(&value), "name: decline");

    // A URL: the host is shown, the response is the action alone.
    let error = invoke(&fx.tool("open_link"), json!({})).await.unwrap_err();
    let data = input_required(&error);
    let request = &data["input_requests"]["link"];
    assert_eq!(request["mode"], "url");
    assert_eq!(request["url"], "https://example.com/verify?step=1");
    assert_eq!(request["host"], "example.com");
    assert_eq!(
        request["prompt"],
        "The MCP server fx asks you to open https://example.com/verify?step=1 (host example.com): Sign in to continue."
    );
    let refused = resume(
        &companion,
        &data["continuation"],
        json!({"link": {"action": "accept", "content": {"x": 1}}}),
        the_run(),
    )
    .await
    .unwrap_err();
    assert_eq!(refused.code, ErrorCode::ValidationFailed);
    let value = resume(
        &companion,
        &data["continuation"],
        json!({"link": {"action": "accept"}}),
        the_run(),
    )
    .await
    .unwrap();
    assert_eq!(text(&value), "link: accept");
    fx.server.stop().await;
}

#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[tokio::test]
async fn companion_retries_with_exact_request_state_and_a_new_id() {
    if !python() {
        return;
    }
    let fx = input_server(enabled(), |_| {}).await;
    let companion = companion(&fx);
    // Control characters and an escape sequence: echoed exactly, never shown.
    let state = "st\u{1}ate\u{1b}[31m\nsecret-ish\u{7f}";
    let error = invoke(&fx.tool("ask_name"), json!({"state": state}))
        .await
        .unwrap_err();
    let data = input_required(&error);
    let value = resume(
        &companion,
        &data["continuation"],
        json!({"name": {"action": "accept", "content": {"name": "Ada"}}}),
        the_run(),
    )
    .await
    .unwrap();
    assert_eq!(text(&value), "hello Ada");
    let calls = fx.requests("tools/call");
    assert_eq!(calls.len(), 2);
    assert!(calls[0]["params"].get("requestState").is_none());
    assert_eq!(calls[1]["params"]["requestState"], state);
    assert_eq!(
        calls[1]["params"]["inputResponses"],
        json!({"name": {"action": "accept", "content": {"name": "Ada"}}})
    );
    assert_eq!(calls[1]["params"]["arguments"], json!({"state": state}));
    assert_ne!(calls[0]["id"], calls[1]["id"]);
    assert!(!fx
        .events()
        .iter()
        .any(|event| event["event"] == "bad_state"));
    assert!(
        !fx.lines().iter().any(|line| line.contains("secret-ish")),
        "{:?}",
        fx.lines()
    );
    fx.server.stop().await;
}

#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[tokio::test]
async fn continuation_is_single_use_run_bound_and_validated() {
    if !python() {
        return;
    }
    let fx = input_server(enabled(), |_| {}).await;
    let companion = companion(&fx);
    let error = invoke(&fx.tool("ask_name"), json!({})).await.unwrap_err();
    let continuation = input_required(&error)["continuation"].clone();
    let answer = json!({"name": {"action": "accept", "content": {"name": "Ada"}}});

    // Another run cannot use it, and its attempt does not use it up.
    let error = resume(&companion, &continuation, answer.clone(), other_run())
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ToolFailed);
    assert_eq!(reason(&error), "continuation_unknown");
    assert_eq!(error.retryable, Some(false));
    assert!(error.message.contains("another run"), "{}", error.message);

    // An answer that does not satisfy the schema, or a key that was not asked for, is refused
    // and leaves the continuation usable.
    let error = resume(
        &companion,
        &continuation,
        json!({"name": {"action": "accept", "content": {"name": ""}}}),
        the_run(),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, ErrorCode::ValidationFailed);
    assert_eq!(error.data_member("stage").unwrap(), "input");
    assert!(
        error
            .data_member("path")
            .and_then(Value::as_str)
            .unwrap()
            .starts_with("/responses/name"),
        "{error:?}"
    );
    let error = resume(
        &companion,
        &continuation,
        json!({"other": {"action": "decline"}}),
        the_run(),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, ErrorCode::ValidationFailed);
    assert_eq!(error.data_member("path").unwrap(), "/responses/other");

    // Once.
    let value = resume(&companion, &continuation, answer.clone(), the_run())
        .await
        .unwrap();
    assert_eq!(text(&value), "hello Ada");
    let error = resume(&companion, &continuation, answer.clone(), the_run())
        .await
        .unwrap_err();
    assert_eq!(reason(&error), "continuation_unknown");

    // Guessed, or not a handle at all.
    for guessed in [json!(format!("mc_{}", "0".repeat(32))), json!("abc")] {
        let error = resume(&companion, &guessed, answer.clone(), the_run())
            .await
            .unwrap_err();
        assert_eq!(reason(&error), "continuation_unknown", "{guessed}");
    }
    // The server saw the first call and the one continued call only.
    assert_eq!(fx.requests("tools/call").len(), 2);
    fx.server.stop().await;
}

#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[tokio::test]
async fn continuations_expire() {
    if !python() {
        return;
    }
    let fx = input_server(enabled(), |options| options.continuation_ms = 1_000).await;
    let companion = companion(&fx);
    let error = invoke(&fx.tool("ask_name"), json!({})).await.unwrap_err();
    let data = input_required(&error);
    assert_eq!(data["expires_in_ms"], 1_000);
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    let error = resume(
        &companion,
        &data["continuation"],
        json!({"name": {"action": "decline"}}),
        the_run(),
    )
    .await
    .unwrap_err();
    assert_eq!(reason(&error), "continuation_unknown");
    assert!(error.message.contains("expired"), "{}", error.message);
    fx.server.stop().await;
}

#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[tokio::test]
async fn continuations_are_bounded_oldest_first() {
    if !python() {
        return;
    }
    let fx = input_server(enabled(), |options| options.continuations = 2).await;
    let companion = companion(&fx);
    let mut handles = Vec::new();
    for _ in 0..3 {
        let error = invoke(&fx.tool("ask_name"), json!({})).await.unwrap_err();
        handles.push(input_required(&error)["continuation"].clone());
    }
    let answer = json!({"name": {"action": "accept", "content": {"name": "Ada"}}});
    let error = resume(&companion, &handles[0], answer.clone(), the_run())
        .await
        .unwrap_err();
    assert_eq!(reason(&error), "continuation_unknown");
    for handle in &handles[1..] {
        let value = resume(&companion, handle, answer.clone(), the_run())
            .await
            .unwrap();
        assert_eq!(text(&value), "hello Ada");
    }
    fx.server.stop().await;
}

#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[tokio::test]
async fn sampling_maps_to_a_canonical_request_and_back() {
    if !python() {
        return;
    }
    let fx = input_server(enabled(), |_| {}).await;
    let companion = companion(&fx);
    let error = invoke(&fx.tool("summarize"), json!({"text": "the text"}))
        .await
        .unwrap_err();
    let data = input_required(&error);
    let request = &data["input_requests"]["summary"];
    assert_eq!(request["kind"], "sampling");
    assert_eq!(request["role"], "helper");
    // maxTokens 100000 is capped by sampling.max_tokens (4096 by default); the model
    // preferences and includeContext are dropped.
    assert_eq!(
        request["request"],
        json!({
            "system": "Be brief.",
            "messages": [{"role": "user", "content": "Summarize: the text"}],
            "max_tokens": 4096,
            "temperature": 0.25,
            "stop": ["END"]
        })
    );
    // A model action's value: text, no tool calls, a stop reason, usage.
    let output = json!({
        "text": "Short.",
        "tool_calls": [],
        "stop": "max_tokens",
        "usage": {"input_tokens": 3, "output_tokens": 2}
    });
    let value = resume(
        &companion,
        &data["continuation"],
        json!({"summary": output}),
        the_run(),
    )
    .await
    .unwrap();
    let result: Value = serde_json::from_str(&text(&value)).unwrap();
    assert_eq!(
        result,
        json!({
            "role": "assistant",
            "content": {"type": "text", "text": "Short."},
            "model": "reins:helper",
            "stopReason": "maxTokens"
        })
    );

    // A smaller request stays as asked; a larger cap does not raise it.
    let fx2 = input_server(
        json!({"sampling": {"role": "helper", "max_tokens": 50_000}}),
        |_| {},
    )
    .await;
    let error = invoke(&fx2.tool("summarize"), json!({"max_tokens": 100}))
        .await
        .unwrap_err();
    assert_eq!(
        input_required(&error)["input_requests"]["summary"]["request"]["max_tokens"],
        100
    );

    // An answer with tool calls is refused.
    let error = invoke(&fx.tool("summarize"), json!({})).await.unwrap_err();
    let data = input_required(&error);
    let refused = resume(
        &companion,
        &data["continuation"],
        json!({"summary": {"text": "", "tool_calls": [{"id": "c", "name": "t", "args": {}}], "stop": "tool_calls", "usage": {}}}),
        the_run(),
    )
    .await
    .unwrap_err();
    assert_eq!(refused.code, ErrorCode::ValidationFailed);
    assert_eq!(
        refused.data_member("path").unwrap(),
        "/responses/summary/tool_calls"
    );
    fx.server.stop().await;
    fx2.server.stop().await;
}

#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[tokio::test]
async fn sampling_with_images_asks_for_image_blocks() {
    if !python() {
        return;
    }
    let fx = input_server(enabled(), |_| {}).await;
    let error = invoke(
        &fx.tool("summarize"),
        json!({"text": "the chart", "image": true, "image_type": "image/webp"}),
    )
    .await
    .unwrap_err();
    let request = &input_required(&error)["input_requests"]["summary"]["request"];
    // The user message keeps its order: the text, then the image as a base64 source.
    assert_eq!(
        request["messages"],
        json!([{"role": "user", "content": [
            {"type": "text", "text": "Summarize: the chart"},
            {"type": "image", "source": {"type": "base64", "media_type": "image/webp", "data": "AAAA"}}
        ]}])
    );
    // It is a canonical request that uses the chat feature `image`.
    let canonical: ChatRequest = serde_json::from_value(request.clone()).unwrap();
    assert_eq!(
        canonical
            .media()
            .iter()
            .map(|media| media.feature)
            .collect::<Vec<_>>(),
        [ChatFeature::Image]
    );
    fx.server.stop().await;
}

#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[tokio::test]
async fn sampling_with_tools_audio_or_other_images_is_unsupported() {
    if !python() {
        return;
    }
    let fx = input_server(enabled(), |_| {}).await;
    for args in [
        json!({"with_tools": true}),
        json!({"audio": true}),
        // An assistant message carries text only.
        json!({"assistant_image": true}),
        // A media type a chat image does not accept.
        json!({"image": true, "image_type": "image/bmp"}),
    ] {
        let error = invoke(&fx.tool("summarize"), args.clone())
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::ToolFailed, "{args}");
        assert_eq!(reason(&error), "sampling_unsupported", "{args}: {error:?}");
    }
    // Image data that is not base64 is a malformed request.
    let error = invoke(
        &fx.tool("summarize"),
        json!({"image": true, "image_data": "@@not base64@@"}),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, ErrorCode::ToolFailed);
    assert_ne!(reason(&error), "sampling_unsupported", "{error:?}");
    assert!(error.message.contains("not base64"), "{error:?}");
    fx.server.stop().await;
}

#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[tokio::test]
async fn invalid_url_or_schema_is_declined_automatically() {
    if !python() {
        return;
    }
    let fx = input_server(enabled(), |_| {}).await;
    for url in [
        "http://example.com/verify",
        "https://user:secret@example.com/verify",
        "file:///etc/passwd",
        "javascript:alert(1)",
    ] {
        let value = invoke(&fx.tool("open_link"), json!({"url": url}))
            .await
            .unwrap();
        assert_eq!(text(&value), "link: decline", "{url}");
    }
    // Plain http to a loopback host is acceptable.
    let error = invoke(
        &fx.tool("open_link"),
        json!({"url": "http://127.0.0.1:8080/x"}),
    )
    .await
    .unwrap_err();
    assert_eq!(
        input_required(&error)["input_requests"]["link"]["host"],
        "127.0.0.1"
    );
    let value = invoke(&fx.tool("bad_schema"), json!({})).await.unwrap();
    assert_eq!(text(&value), "nested: decline");
    assert!(fx.said("declined the elicitation"), "{:?}", fx.lines());
    fx.server.stop().await;
}

#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[tokio::test]
async fn request_bounds_are_enforced() {
    if !python() {
        return;
    }
    let fx = input_server(enabled(), |_| {}).await;
    for tool in ["too_many", "big_state"] {
        let error = invoke(&fx.tool(tool), json!({})).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::ToolFailed, "{tool}");
        assert_eq!(
            reason(&error),
            "input_requests_too_large",
            "{tool}: {error:?}"
        );
    }
    fx.server.stop().await;
}

#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[tokio::test]
async fn rounds_the_adapter_answers_are_bounded() {
    if !python() {
        return;
    }
    let fx = input_server(json!({"roots": true, "input_rounds": 3}), |_| {}).await;
    let error = invoke(&fx.tool("forever_roots"), json!({}))
        .await
        .unwrap_err();
    assert_eq!(reason(&error), "input_rounds_exceeded");
    assert_eq!(error.data_member("limit").unwrap(), 3);
    assert_eq!(
        error.data_member("bound").unwrap(),
        "mcp.servers.fx.input_rounds"
    );
    // The first call and three retries.
    assert_eq!(fx.requests("tools/call").len(), 4);
    fx.server.stop().await;
}

#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[tokio::test]
async fn a_state_alone_is_echoed_and_missing_responses_are_asked_again() {
    if !python() {
        return;
    }
    let fx = input_server(enabled(), |_| {}).await;
    let companion = companion(&fx);
    // The first answer holds only a state, which is echoed at once; the second asks for a name.
    let error = invoke(&fx.tool("again"), json!({})).await.unwrap_err();
    let data = input_required(&error);
    let calls = fx.requests("tools/call");
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1]["params"]["requestState"], "again-1");
    assert!(calls[1]["params"].get("inputResponses").is_none());
    // No response: the server asks again, under a new continuation.
    let error = resume(&companion, &data["continuation"], json!({}), the_run())
        .await
        .unwrap_err();
    let again = input_required(&error);
    assert_ne!(again["continuation"], data["continuation"]);
    let value = resume(
        &companion,
        &again["continuation"],
        json!({"name": {"action": "accept", "content": {"name": "Ada"}}}),
        the_run(),
    )
    .await
    .unwrap();
    assert!(
        text(&value).starts_with("again: Ada after again-"),
        "{value}"
    );
    fx.server.stop().await;
}

#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[tokio::test]
async fn mixed_requests_are_split_between_the_adapter_and_the_controller() {
    if !python() {
        return;
    }
    let fx = input_server(enabled(), |_| {}).await;
    let companion = companion(&fx);
    let root = tempfile::tempdir().unwrap();
    let error = invoke_call(
        fx.tool("mixed").as_ref(),
        tool_call(&fx, "mixed", json!({"text": "t"}), root.path().to_str()),
    )
    .await
    .unwrap_err();
    let data = input_required(&error);
    let asked: Vec<&String> = data["input_requests"].as_object().unwrap().keys().collect();
    assert_eq!(asked, ["name", "summary"]);
    let value = resume(
        &companion,
        &data["continuation"],
        json!({
            "name": {"action": "accept", "content": {"name": "Ada"}},
            "summary": {"text": "S", "tool_calls": [], "stop": "end", "usage": {}}
        }),
        the_run(),
    )
    .await
    .unwrap();
    let responses: Value = serde_json::from_str(&text(&value)).unwrap();
    let uri = url::Url::from_file_path(root.path()).unwrap();
    assert_eq!(
        responses["roots"],
        json!({"roots": [{"uri": uri.as_str(), "name": "workspace"}]})
    );
    assert_eq!(responses["name"]["content"]["name"], "Ada");
    assert_eq!(responses["summary"]["model"], "reins:helper");
    fx.server.stop().await;
}

#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[tokio::test]
async fn legacy_sampling_and_elicitation_stay_method_not_found() {
    if !python() {
        return;
    }
    let fx = server_with(&["--era", "legacy"], enabled(), |_| {});
    fx.server.start().await.unwrap();
    let value = invoke(
        &fx.tool("server_request"),
        json!({"methods": ["elicitation/create", "sampling/createMessage", "roots/list"]}),
    )
    .await
    .unwrap();
    let answers: Value = serde_json::from_str(&text(&value)).unwrap();
    assert_eq!(answers["s1"]["error"]["code"], -32601);
    assert_eq!(answers["s2"]["error"]["code"], -32601);
    // Roots are served in a legacy session when enabled (no workspace: none).
    assert_eq!(answers["s3"]["result"], json!({"roots": []}));
    fx.server.stop().await;
}

#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[tokio::test]
async fn the_companion_is_described_like_any_tool() {
    if !python() {
        return;
    }
    let fx = server_with(
        &["--era", "modern", "--input"],
        json!({
            "elicitation": true,
            "effects": ["fs.read"],
            "tools": {"echo": {"effects": ["net"]}}
        }),
        |_| {},
    );
    let companion = companion(&fx);
    let spec = companion.spec();
    assert_eq!(spec.name.as_str(), "mcp.fx");
    assert_eq!(
        spec.description,
        "Continue a call of a tool of the MCP server fx that needed input."
    );
    assert!(!spec.idempotent);
    let mut effects: Vec<String> = spec
        .effects
        .iter()
        .map(|effect| {
            serde_json::to_value(effect)
                .unwrap()
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    effects.sort();
    assert_eq!(effects, ["fs.read", "net"]);
    assert!(companion.restricts_errors());
    assert_eq!(
        spec.input_schema.as_value()["required"],
        json!(["continuation", "responses"])
    );
    assert_eq!(companion_name("fx").unwrap().as_str(), "mcp.fx");
    assert_eq!(companion_server("mcp.fx"), Some("fx"));
    assert_eq!(companion_server("mcp.fx.echo"), None);
    assert_eq!(companion_server("mcp."), None);
    assert_eq!(companion_server("other.fx"), None);
}
