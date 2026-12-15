//! The OpenAI-compatible adapter against a local mock server.

mod support;

use std::sync::Arc;
use std::time::Duration;

use reins_core::call::{CancelToken, DeltaSink};
use reins_core::model::{ModelCall, ModelProvider};
use reins_core::time::ManualClock;
use reins_models::chat::assistant_message;
use reins_models::openai::OpenAiProvider;
use reins_models::{Env, Price};
use reins_protocol::model::{ChatOutput, StopReason};
use reins_protocol::schema::Definition;
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::{json, Map, Value};
use support::{
    client, collecting_sink, sse_data, MockResponse, MockServer, Part, RecordingSleeper,
};

const TOKEN: &str = "test-token-9876543210-not-real";

fn object(value: Value) -> Map<String, Value> {
    value.as_object().expect("an object").clone()
}

fn call_with(args: Value, model: Option<&str>, options: Option<Value>) -> ModelCall {
    ModelCall {
        call: "call_1".parse().unwrap(),
        effect: "r/0".parse().unwrap(),
        run: "r".parse().unwrap(),
        role: "coder".parse().unwrap(),
        provider: "openai".parse().unwrap(),
        model: model.map(str::to_owned),
        args: object(args),
        options: options.map(object),
        deadline_ms: 60_000,
        attempt: 1,
    }
}

fn call(args: Value) -> ModelCall {
    call_with(
        args,
        Some("test-model"),
        Some(json!({"api_key_env": "TEST_OPENAI_TOKEN"})),
    )
}

fn hello() -> Value {
    json!({"messages": [{"role": "user", "content": "Hello"}]})
}

fn mock_provider(server: &MockServer) -> (OpenAiProvider, Arc<RecordingSleeper>) {
    let sleeper = Arc::new(RecordingSleeper::default());
    let provider = OpenAiProvider::new()
        .client(client())
        .base_url(format!("{}/v1", server.url()))
        .env(Env::from_pairs([("TEST_OPENAI_TOKEN", TOKEN)]))
        .sleeper(sleeper.clone());
    (provider, sleeper)
}

fn chunk(delta: Value, finish: Option<&str>) -> Value {
    json!({"id": "chatcmpl-1", "object": "chat.completion.chunk", "model": "test-model-0613",
           "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
}

fn usage_chunk(prompt: u64, completion: u64, cached: u64) -> Value {
    json!({"id": "chatcmpl-1", "object": "chat.completion.chunk", "model": "test-model-0613", "choices": [],
           "usage": {"prompt_tokens": prompt, "completion_tokens": completion, "total_tokens": prompt + completion,
                     "prompt_tokens_details": {"cached_tokens": cached}}})
}

fn simple(text: &str, finish: &str) -> String {
    sse_data(&[
        chunk(json!({"role": "assistant", "content": ""}), None),
        chunk(json!({"content": text}), None),
        chunk(json!({}), Some(finish)),
        usage_chunk(10, 2, 0),
    ])
}

fn output(value: &Value) -> ChatOutput {
    serde_json::from_value(value.clone()).expect("a canonical ChatOutput")
}

fn reason(error: &ErrorObject) -> &str {
    error
        .data_member("reason")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

#[tokio::test]
async fn request_body_golden() {
    let server = MockServer::start(vec![MockResponse::sse(simple("Done.", "stop"))]).await;
    let (provider, _) = mock_provider(&server);
    let args = json!({
        "system": "You are terse.",
        "messages": [
            {"role": "user", "content": "List the files."},
            {"role": "assistant", "content": [
                {"type": "text", "text": "Listing."},
                {"type": "tool_use", "id": "call_a", "name": "workspace.list", "input": {"path": "."}},
                {"type": "tool_use", "id": "call_b", "name": "finish", "input": {}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "call_a", "content": "a.txt"},
                {"type": "tool_result", "tool_use_id": "call_b", "content": [{"type": "text", "text": "one"}, {"type": "text", "text": "two"}], "is_error": true},
                {"type": "text", "text": "Now summarize."}
            ]},
            {"role": "assistant", "content": "ignored", "raw": {"openai": {"message": {"role": "assistant", "content": "verbatim", "refusal": null}}}},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "call_c", "content": "only a result"}]}
        ],
        "tools": [{"name": "workspace.list", "description": "List files.", "input_schema": {"type": "object"}},
                  {"name": "finish", "description": "Finish.", "input_schema": true}],
        "max_tokens": 500,
        "temperature": 0.2,
        "stop": ["END"],
        "options": {"openai": {"seed": 7, "stream_options": {"extra": 1}}, "anthropic": {"top_k": 1}}
    });
    let options = json!({"api_key_env": "TEST_OPENAI_TOKEN", "reasoning_effort": "low"});
    let result = provider
        .call(
            call_with(args, Some("test-model"), Some(options)),
            DeltaSink::discard(),
            CancelToken::new(),
        )
        .await
        .unwrap();
    let request = &server.requests()[0];
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/v1/chat/completions");
    assert_eq!(
        request.header("authorization"),
        Some(format!("Bearer {TOKEN}").as_str())
    );
    assert_eq!(request.header("content-type"), Some("application/json"));
    assert_eq!(
        request.json(),
        json!({
            "model": "test-model",
            "stream": true,
            "stream_options": {"include_usage": true, "extra": 1},
            "messages": [
                {"role": "system", "content": "You are terse."},
                {"role": "user", "content": "List the files."},
                {"role": "assistant", "content": "Listing.", "tool_calls": [
                    {"id": "call_a", "type": "function", "function": {"name": "workspace_list", "arguments": "{\"path\":\".\"}"}},
                    {"id": "call_b", "type": "function", "function": {"name": "finish", "arguments": "{}"}}
                ]},
                {"role": "tool", "tool_call_id": "call_a", "content": "a.txt"},
                {"role": "tool", "tool_call_id": "call_b", "content": "one\ntwo"},
                {"role": "user", "content": "Now summarize."},
                {"role": "assistant", "content": "verbatim", "refusal": null},
                {"role": "tool", "tool_call_id": "call_c", "content": "only a result"}
            ],
            "tools": [
                {"type": "function", "function": {"name": "workspace_list", "description": "List files.", "parameters": {"type": "object"}}},
                {"type": "function", "function": {"name": "finish", "description": "Finish.", "parameters": {"type": "object"}}}
            ],
            "max_tokens": 500,
            "temperature": 0.2,
            "stop": ["END"],
            "seed": 7,
            "reasoning_effort": "low"
        })
    );
    let output = output(&result.value);
    assert_eq!(output.text, "Done.");
    assert_eq!(output.stop, StopReason::End);
}

/// Text blocks that are empty or white space only carry nothing: they are left out before the
/// texts of a message are joined, so they add no blank separators, an assistant turn with only
/// calls gets `content` null, and a user turn with only tool results adds no empty user message
/// after the tool messages.
#[tokio::test]
async fn blank_text_blocks_are_left_out() {
    let server = MockServer::start(vec![MockResponse::sse(simple("Done.", "stop"))]).await;
    let (provider, _) = mock_provider(&server);
    let args = json!({
        "messages": [
            {"role": "user", "content": [
                {"type": "text", "text": ""},
                {"type": "text", "text": "First."},
                {"type": "text", "text": " \n "},
                {"type": "text", "text": "Second."}
            ]},
            {"role": "assistant", "content": [
                {"type": "text", "text": "  "},
                {"type": "tool_use", "id": "call_a", "name": "finish", "input": {}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "call_a", "content": "done"},
                {"type": "text", "text": ""},
                {"type": "text", "text": "\t"}
            ]}
        ],
        "tools": [{"name": "finish", "description": "Finish.", "input_schema": {"type": "object"}}]
    });
    provider
        .call(
            call_with(args, Some("test-model"), None),
            DeltaSink::discard(),
            CancelToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(
        server.requests()[0].json()["messages"],
        json!([
            {"role": "user", "content": "First.\n\nSecond."},
            {"role": "assistant", "content": null, "tool_calls": [
                {"id": "call_a", "type": "function", "function": {"name": "finish", "arguments": "{}"}}
            ]},
            {"role": "tool", "tool_call_id": "call_a", "content": "done"}
        ])
    );
}

#[tokio::test]
async fn streaming_text_tool_calls_usage_and_raw_round_trip() {
    let body = sse_data(&[
        chunk(
            json!({"role": "assistant", "content": null, "reasoning_content": "Think."}),
            None,
        ),
        chunk(json!({"content": "Reading "}), None),
        chunk(json!({"content": "both."}), None),
        chunk(
            json!({"tool_calls": [{"index": 0, "id": "call_1", "type": "function", "function": {"name": "workspace_read", "arguments": ""}}]}),
            None,
        ),
        chunk(
            json!({"tool_calls": [{"index": 0, "function": {"arguments": "{\"path\": "}}]}),
            None,
        ),
        chunk(
            json!({"tool_calls": [{"index": 1, "id": "call_2", "type": "function", "function": {"name": "workspace_read", "arguments": "{\"path\": \"b\"}"}}]}),
            None,
        ),
        chunk(
            json!({"tool_calls": [{"index": 0, "function": {"arguments": "\"a\"}"}}]}),
            None,
        ),
        chunk(json!({}), Some("tool_calls")),
        json!({"id": "chatcmpl-1", "model": "test-model-0613", "system_fingerprint": "fp_1", "choices": [],
               "usage": {"prompt_tokens": 2000, "completion_tokens": 300,
                         "prompt_tokens_details": {"cached_tokens": 1500},
                         "completion_tokens_details": {"reasoning_tokens": 120}}}),
    ]);
    let server = MockServer::start(vec![
        MockResponse::sse(body).header("x-request-id", "req_o"),
        MockResponse::sse(simple("ok", "stop")),
    ])
    .await;
    let (provider, _) = mock_provider(&server);
    let provider = provider.price("test-model-0613", Price::new(2.0, 8.0).with_cache_read(0.5));
    let tools = json!([{"name": "workspace.read", "description": "Read.", "input_schema": {"type": "object"}}]);
    let (sink, deltas) = collecting_sink();
    let result = provider
        .call(
            call(
                json!({"messages": [{"role": "user", "content": "read a and b"}], "tools": tools}),
            ),
            sink,
            CancelToken::new(),
        )
        .await
        .unwrap();
    Definition::CHAT_OUTPUT
        .validate(&result.value)
        .unwrap_or_else(|issues| panic!("{issues:?}"));
    let first = output(&result.value);
    assert_eq!(first.text, "Reading both.");
    assert_eq!(first.stop, StopReason::ToolCalls);
    assert_eq!(first.tool_calls.len(), 2);
    assert_eq!(first.tool_calls[0].id, "call_1");
    assert_eq!(first.tool_calls[0].name, "workspace.read");
    assert_eq!(
        Value::Object(first.tool_calls[0].args.clone()),
        json!({"path": "a"})
    );
    assert_eq!(
        Value::Object(first.tool_calls[1].args.clone()),
        json!({"path": "b"})
    );
    assert_eq!(first.usage.input_tokens, 500);
    assert_eq!(first.usage.output_tokens, 300);
    assert_eq!(first.usage.cache_read_tokens, Some(1500));
    assert_eq!(first.usage.reasoning_tokens, Some(120));
    // 500 × 2 + 300 × 8 + 1500 × 0.5, per million
    assert_eq!(first.usage.cost_usd, Some(0.00415));
    let raw = &first.raw.as_ref().unwrap()["openai"];
    assert_eq!(raw["finish_reason"], "tool_calls");
    assert_eq!(raw["reasoning_content"], "Think.");
    assert_eq!(raw["system_fingerprint"], "fp_1");
    assert_eq!(raw["model"], "test-model-0613");
    assert_eq!(
        raw["message"],
        json!({"role": "assistant", "content": "Reading both.", "tool_calls": [
            {"id": "call_1", "type": "function", "function": {"name": "workspace_read", "arguments": "{\"path\": \"a\"}"}},
            {"id": "call_2", "type": "function", "function": {"name": "workspace_read", "arguments": "{\"path\": \"b\"}"}}
        ]})
    );
    let deltas = deltas.lock().unwrap().clone();
    assert_eq!(
        deltas,
        vec![
            json!({"text": "Reading "}),
            json!({"text": "both."}),
            json!({"tool_call": {"index": 0, "id": "call_1", "name": "workspace.read"}}),
            json!({"tool_call": {"index": 0, "args_delta": "{\"path\": "}}),
            json!({"tool_call": {"index": 1, "id": "call_2", "name": "workspace.read"}}),
            json!({"tool_call": {"index": 1, "args_delta": "{\"path\": \"b\"}"}}),
            json!({"tool_call": {"index": 0, "args_delta": "\"a\"}"}}),
        ]
    );
    for delta in &deltas {
        Definition::CHAT_DELTA
            .validate(delta)
            .unwrap_or_else(|issues| panic!("{delta}: {issues:?}"));
    }

    // The assistant message carries raw.openai, which is sent back verbatim.
    let assistant = assistant_message(&first).unwrap();
    let next = json!({"messages": [
        {"role": "user", "content": "read a and b"},
        assistant,
        {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "call_1", "content": "A"},
            {"type": "tool_result", "tool_use_id": "call_2", "content": "B"}
        ]}
    ], "tools": tools});
    provider
        .call(call(next), DeltaSink::discard(), CancelToken::new())
        .await
        .unwrap();
    let sent = server.requests()[1].json();
    assert_eq!(sent["messages"][1], raw["message"]);
    assert_eq!(
        sent["messages"][2],
        json!({"role": "tool", "tool_call_id": "call_1", "content": "A"})
    );
    assert_eq!(
        sent["messages"][3],
        json!({"role": "tool", "tool_call_id": "call_2", "content": "B"})
    );
}

#[tokio::test]
async fn every_finish_reason_maps() {
    let cases = [
        ("stop", StopReason::End),
        ("tool_calls", StopReason::ToolCalls),
        ("length", StopReason::MaxTokens),
        ("content_filter", StopReason::Refusal),
        ("eos", StopReason::End),
    ];
    let server = MockServer::start(
        cases
            .iter()
            .map(|(finish, _)| MockResponse::sse(simple("x", finish)))
            .collect(),
    )
    .await;
    let (provider, _) = mock_provider(&server);
    for (finish, stop) in cases {
        let result = provider
            .call(call(hello()), DeltaSink::discard(), CancelToken::new())
            .await
            .unwrap();
        let output = output(&result.value);
        assert_eq!(output.stop, stop, "{finish}");
        assert_eq!(output.raw.unwrap()["openai"]["finish_reason"], finish);
        assert_eq!(output.usage.cost_usd, None, "no price, no cost");
    }
}

#[tokio::test]
async fn stream_endings() {
    // The body ends after the finish_reason without [DONE]: accepted.
    let without_done = format!(
        "data: {}\n\ndata: {}\n\n",
        chunk(json!({"content": "fine"}), None),
        chunk(json!({}), Some("stop"))
    );
    // The body ends before a finish_reason: incomplete.
    let cut = format!("data: {}\n\n", chunk(json!({"content": "half"}), None));
    // Not JSON.
    let garbage = "data: {nope\n\n".to_owned();
    // [DONE] without any chunk, and [DONE] after chunks without a finish_reason: incomplete.
    let only_done = "data: [DONE]\n\n".to_owned();
    let done_early = format!(
        "data: {}\n\ndata: [DONE]\n\n",
        chunk(json!({"content": "half"}), None)
    );
    let server = MockServer::start(vec![
        MockResponse::sse(without_done),
        MockResponse::sse(cut),
        MockResponse::sse(garbage),
        MockResponse::sse(only_done),
        MockResponse::sse(done_early),
    ])
    .await;
    let (provider, _) = mock_provider(&server);
    let result = provider
        .call(call(hello()), DeltaSink::discard(), CancelToken::new())
        .await
        .unwrap();
    assert_eq!(result.value["text"], "fine");
    assert_eq!(result.value["usage"]["input_tokens"], 0);
    let no_retry = || call_with(hello(), Some("m"), Some(json!({"max_retries": 0})));
    let error = provider
        .call(no_retry(), DeltaSink::discard(), CancelToken::new())
        .await
        .unwrap_err();
    assert_eq!(reason(&error), "incomplete_stream");
    assert_eq!(error.retryable, Some(true));
    let error = provider
        .call(no_retry(), DeltaSink::discard(), CancelToken::new())
        .await
        .unwrap_err();
    assert_eq!(reason(&error), "malformed_stream");
    for expected in [
        "[DONE] arrived before the first chunk",
        "[DONE] arrived before a finish_reason",
    ] {
        let error = provider
            .call(no_retry(), DeltaSink::discard(), CancelToken::new())
            .await
            .unwrap_err();
        assert_eq!(reason(&error), "incomplete_stream", "{expected}");
        assert_eq!(error.retryable, Some(true));
        assert!(error.message.contains(expected), "{}", error.message);
    }
}

#[tokio::test]
async fn http_errors_and_retries() {
    for status in [400, 401, 403, 404, 422] {
        let server = MockServer::start(vec![MockResponse::json(
            status,
            json!({"error": {"message": "no", "type": "invalid_request_error", "code": null}}),
        )
        .header("x-request-id", "req_x")])
        .await;
        let (provider, sleeper) = mock_provider(&server);
        let error = provider
            .call(call(hello()), DeltaSink::discard(), CancelToken::new())
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::ModelFailed);
        assert_eq!(error.retryable, Some(false), "{status}");
        assert_eq!(error.data_member("status"), Some(&json!(status)));
        assert_eq!(error.data_member("request_id"), Some(&json!("req_x")));
        assert_eq!(server.requests().len(), 1);
        assert!(sleeper.pauses().is_empty());
    }
    for status in [429, 500, 502, 503] {
        let busy = || {
            MockResponse::json(
                status,
                json!({"error": {"message": "busy", "type": "server_error"}}),
            )
        };
        let server = MockServer::start(vec![
            busy(),
            busy().header("retry-after", "1"),
            MockResponse::sse(simple("ok", "stop")),
        ])
        .await;
        let (provider, sleeper) = mock_provider(&server);
        let result = provider
            .call(call(hello()), DeltaSink::discard(), CancelToken::new())
            .await
            .unwrap();
        assert_eq!(result.value["text"], "ok", "{status}");
        let pauses = sleeper.pauses();
        assert!((375..=500).contains(&pauses[0]), "{pauses:?}");
        assert_eq!(pauses[1], 1000);
    }
    // An exhausted quota is not retried.
    let server = MockServer::start(vec![MockResponse::json(429, json!({"error": {"message": "quota", "type": "insufficient_quota", "code": "insufficient_quota"}}))]).await;
    let (provider, _) = mock_provider(&server);
    let error = provider
        .call(call(hello()), DeltaSink::discard(), CancelToken::new())
        .await
        .unwrap_err();
    assert_eq!(error.retryable, Some(false));
    assert_eq!(
        error.data_member("error_code"),
        Some(&json!("insufficient_quota"))
    );
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn an_error_chunk_mid_stream() {
    let body = format!(
        "data: {}\n\ndata: {}\n\n",
        chunk(json!({"content": "partial"}), None),
        json!({"error": {"message": "upstream died", "type": "server_error"}})
    );
    let server = MockServer::start(vec![
        MockResponse::sse(body),
        MockResponse::sse(simple("never", "stop")),
    ])
    .await;
    let (provider, _) = mock_provider(&server);
    let (sink, deltas) = collecting_sink();
    let error = provider
        .call(call(hello()), sink, CancelToken::new())
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ModelFailed);
    assert_eq!(error.retryable, Some(true));
    assert_eq!(reason(&error), "stream_error");
    assert!(error.message.contains("upstream died"));
    assert_eq!(server.requests().len(), 1);
    assert_eq!(
        deltas.lock().unwrap().clone(),
        vec![json!({"text": "partial"})]
    );
}

#[tokio::test]
async fn configuration_and_credential_errors() {
    let server = MockServer::start(vec![MockResponse::sse(simple("anonymous", "stop"))]).await;
    let (provider, _) = mock_provider(&server);
    let error = OpenAiProvider::new()
        .call(call(hello()), DeltaSink::discard(), CancelToken::new())
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ValidationFailed);
    assert_eq!(error.data_member("stage"), Some(&json!("config")));
    assert_eq!(error.data_member("path"), Some(&json!("/options/base_url")));

    let error = provider
        .call(
            call_with(hello(), None, None),
            DeltaSink::discard(),
            CancelToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.data_member("path"), Some(&json!("/model")));

    let error = provider
        .call(
            call_with(
                hello(),
                Some("m"),
                Some(json!({"api_key_env": "MISSING_TOKEN"})),
            ),
            DeltaSink::discard(),
            CancelToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ModelFailed);
    assert_eq!(error.retryable, Some(false));
    assert_eq!(reason(&error), "credentials");
    assert!(error.message.contains("MISSING_TOKEN"));

    let mut args = hello();
    args["options"] = json!({"openai": {"base_url": "https://elsewhere.example/v1"}});
    let error = provider
        .call(call(args), DeltaSink::discard(), CancelToken::new())
        .await
        .unwrap_err();
    assert_eq!(
        error.data_member("path"),
        Some(&json!("/options/openai/base_url"))
    );
    assert!(server.requests().is_empty());

    // Without api_key_env no credential is sent at all.
    provider
        .call(
            call_with(hello(), Some("m"), None),
            DeltaSink::discard(),
            CancelToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(server.requests()[0].header("authorization"), None);
}

#[test]
fn a_false_input_schema_is_refused() {
    let provider = OpenAiProvider::new().base_url("https://gateway.example/v1");
    let args = json!({"messages": [{"role": "user", "content": "go"}],
                      "tools": [{"name": "never", "description": "Never.", "input_schema": false}]});
    let error = provider
        .prepare(&call_with(args, Some("m"), None))
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ValidationFailed);
    assert_eq!(error.data_member("stage"), Some(&json!("input")));
    assert_eq!(
        error.data_member("path"),
        Some(&json!("/tools/0/input_schema"))
    );
}

#[tokio::test]
async fn the_token_never_leaks() {
    let echo = json!({"error": {"message": format!("Incorrect API key provided: {TOKEN}"), "type": "invalid_request_error", "code": "invalid_api_key"}});
    let server = MockServer::start(vec![MockResponse::json(401, echo)]).await;
    let (provider, _) = mock_provider(&server);
    let error = provider
        .call(call(hello()), DeltaSink::discard(), CancelToken::new())
        .await
        .unwrap_err();
    let text = serde_json::to_string(&error).unwrap();
    assert!(!text.contains(TOKEN), "{text}");
    assert!(!format!("{provider:?}").contains(TOKEN));
}

#[tokio::test]
async fn cancellation_and_deadline() {
    let head = format!("data: {}\n\n", chunk(json!({"content": "first"}), None));
    let server = MockServer::start(vec![
        MockResponse::sse_parts(vec![Part::Bytes(head.clone().into_bytes()), Part::Hang]),
        MockResponse::sse_parts(vec![Part::Bytes(head.into_bytes()), Part::Hang]),
    ])
    .await;
    let (provider, _) = mock_provider(&server);
    let (sink, deltas) = collecting_sink();
    let cancel = CancelToken::new();
    let task = tokio::spawn({
        let provider = provider.clone();
        let cancel = cancel.clone();
        async move { provider.call(call(hello()), sink, cancel).await }
    });
    tokio::time::timeout(Duration::from_secs(10), async {
        while deltas.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the first delta arrives");
    cancel.cancel();
    assert_eq!(task.await.unwrap().unwrap_err().code, ErrorCode::Cancelled);
    assert_eq!(server.wait_closed().await, 0);
    assert_eq!(deltas.lock().unwrap().len(), 1);

    let clock = Arc::new(ManualClock::new(0));
    let provider = provider.clock(clock.clone());
    let mut timed = call(hello());
    timed.deadline_ms = 5_000;
    let task = tokio::spawn(async move {
        provider
            .call(timed, DeltaSink::discard(), CancelToken::new())
            .await
    });
    tokio::time::timeout(Duration::from_secs(10), async {
        while server.requests().len() < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the second request arrives");
    clock.advance(5_000);
    let error = tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ModelFailed);
    assert_eq!(error.cause().unwrap().code, ErrorCode::DeadlineExceeded);
    assert_eq!(server.wait_closed().await, 1);
}

/// A call against a real OpenAI-compatible server. Run with `REINS_LIVE_OPENAI_BASE_URL` set
/// (for example `https://api.openai.com/v1`), `REINS_LIVE_OPENAI_MODEL` naming a model and,
/// when the server needs a token, `REINS_LIVE_OPENAI_API_KEY_ENV` naming the variable that holds
/// it: `cargo test -p reins-models --test openai -- --ignored`.
#[tokio::test]
#[ignore = "calls a live server; set REINS_LIVE_OPENAI_BASE_URL"]
async fn live_smoke_test() {
    let Ok(base_url) = std::env::var("REINS_LIVE_OPENAI_BASE_URL") else {
        eprintln!("REINS_LIVE_OPENAI_BASE_URL is not set; skipped");
        return;
    };
    let model =
        std::env::var("REINS_LIVE_OPENAI_MODEL").unwrap_or_else(|_| "gpt-4o-mini".to_owned());
    let options = std::env::var("REINS_LIVE_OPENAI_API_KEY_ENV")
        .ok()
        .map(|name| json!({"api_key_env": name}));
    let provider = OpenAiProvider::new().base_url(base_url);
    let (sink, deltas) = collecting_sink();
    let mut live = call_with(
        json!({"system": "Answer with one word.", "messages": [{"role": "user", "content": "What is the capital of France?"}], "max_tokens": 50}),
        Some(&model),
        options,
    );
    live.deadline_ms = 120_000;
    let result = provider.call(live, sink, CancelToken::new()).await.unwrap();
    let output = output(&result.value);
    assert!(
        output.text.to_lowercase().contains("paris"),
        "{}",
        output.text
    );
    assert!(!deltas.lock().unwrap().is_empty());
}
