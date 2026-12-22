//! The OpenAI-compatible adapter against a local mock server: request bodies, blank text, stream
//! decoding and its endings, finish reasons, usage, the raw round trip, HTTP errors and retries,
//! errors in the middle of a stream, configuration and credentials, cancellation and deadlines,
//! structured answers, images and documents (in tool results too). Also the wire recordings (replay,
//! scrubbing, the recorder) and the live tests, which are ignored unless they are asked for.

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
use support::wire::{self, CaseRecord, WireRecorder, RECORDED_MODEL};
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

// --- Structured output and images and documents (revision 1.4) -------------------------------

/// `structured` becomes `response_format` `json_schema` (the name mapped like a tool name,
/// `strict: false`), replacing one from the options. The JSON content is not streamed: the
/// output carries `structured`, `text` `""` and stop `end`. A schema whose root is not an
/// object type is wrapped in `{"value": S}` and unwrapped.
#[tokio::test]
async fn structured_request_uses_response_format() {
    let answer = r#"{"verdict": "approve"}"#;
    let server = MockServer::start(vec![
        MockResponse::sse(sse_data(&[
            chunk(json!({"role": "assistant", "content": ""}), None),
            chunk(json!({"content": &answer[..9]}), None),
            chunk(json!({"content": &answer[9..]}), None),
            chunk(json!({}), Some("stop")),
            usage_chunk(20, 7, 0),
        ])),
        MockResponse::sse(simple(r#"{"value": 42}"#, "stop")),
    ])
    .await;
    let (provider, _) = mock_provider(&server);
    let provider = provider.option("response_format", json!({"type": "json_object"}));
    let schema =
        json!({"type": "object", "properties": {"verdict": {"enum": ["approve", "revise"]}}});
    let (sink, deltas) = collecting_sink();
    let result = provider
        .call(
            call(json!({
                "messages": [{"role": "user", "content": "Review."}],
                "structured": {"name": "review.verdict", "description": "The verdict.", "schema": schema}
            })),
            sink,
            CancelToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(
        server.requests()[0].json()["response_format"],
        json!({"type": "json_schema", "json_schema": {
            "name": "review_verdict", "description": "The verdict.", "schema": schema, "strict": false
        }})
    );
    assert!(deltas
        .lock()
        .unwrap()
        .iter()
        .all(|delta| delta.get("text").is_none()));
    let first = output(&result.value);
    assert_eq!(first.structured, Some(json!({"verdict": "approve"})));
    assert_eq!((first.text.as_str(), first.stop), ("", StopReason::End));
    assert_eq!(
        first.raw.unwrap()["openai"]["message"]["content"],
        json!(answer)
    );

    let result = provider
        .call(
            call(json!({
                "messages": [{"role": "user", "content": "A number."}],
                "structured": {"name": "number", "schema": {"type": "integer"}}
            })),
            DeltaSink::discard(),
            CancelToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(
        server.requests()[1].json()["response_format"]["json_schema"]["schema"],
        json!({"type": "object", "properties": {"value": {"type": "integer"}},
               "required": ["value"], "additionalProperties": false})
    );
    assert_eq!(output(&result.value).structured, Some(json!(42)));
}

/// Content that is not JSON (or, wrapped, lacks `value`) and a refusal fail the call with
/// `model_failed`, `data.reason` `no_structured_output`, the stop reasons and the usage in
/// `data`.
#[tokio::test]
async fn unparseable_content_is_no_structured_output() {
    let server = MockServer::start(vec![
        MockResponse::sse(simple("Sure! Here it is", "stop")),
        MockResponse::sse(simple("{\"verdict\": ", "length")),
        MockResponse::sse(sse_data(&[
            chunk(
                json!({"role": "assistant", "content": null, "refusal": "I can't help."}),
                None,
            ),
            chunk(json!({}), Some("stop")),
            usage_chunk(10, 2, 0),
        ])),
    ])
    .await;
    let (provider, _) = mock_provider(&server);
    let args = json!({
        "messages": [{"role": "user", "content": "Review."}],
        "structured": {"name": "review", "schema": {"type": "object"}}
    });
    let mut stops = Vec::new();
    for _ in 0..3 {
        let error = provider
            .call(call(args.clone()), DeltaSink::discard(), CancelToken::new())
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::ModelFailed);
        assert_eq!(reason(&error), "no_structured_output");
        assert_eq!(
            error.data_member("usage").unwrap()["input_tokens"],
            json!(10)
        );
        stops.push((
            error.data_member("stop").cloned().unwrap(),
            error.data_member("provider_stop").cloned().unwrap(),
        ));
    }
    assert_eq!(
        stops,
        [
            (json!("end"), json!("stop")),
            (json!("max_tokens"), json!("length")),
            (json!("refusal"), json!("stop")),
        ]
    );
}

/// Images become `image_url` parts with a `data:` URL, PDF documents `file` parts, plain-text
/// documents `text` parts (after their title), in block order; without media the content stays
/// one string.
#[test]
fn image_data_url_and_file_part() {
    let provider = OpenAiProvider::new().base_url("https://gateway.example/v1");
    let args = json!({"messages": [
        {"role": "user", "content": [
            {"type": "text", "text": "Compare."},
            {"type": "image", "source": {"type": "base64", "media_type": "image/jpeg", "data": "/9j/"}},
            {"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": "JVBERi0="}, "title": "spec.pdf"},
            {"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": "JVBERi0="}},
            {"type": "document", "source": {"type": "text", "media_type": "text/plain", "data": "notes"}, "title": "Notes"},
            {"type": "document", "source": {"type": "base64", "media_type": "text/plain", "data": "cGxhaW4="}}
        ]},
        {"role": "assistant", "content": "Done."},
        {"role": "user", "content": [{"type": "text", "text": "a"}, {"type": "text", "text": "b"}]}
    ]});
    let prepared = provider
        .prepare(&call_with(args.clone(), Some("recorded-model"), None))
        .unwrap();
    assert_eq!(
        prepared.body["messages"],
        json!([
            {"role": "user", "content": [
                {"type": "text", "text": "Compare."},
                {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,/9j/"}},
                {"type": "file", "file": {"filename": "spec.pdf", "file_data": "data:application/pdf;base64,JVBERi0="}},
                {"type": "file", "file": {"filename": "document.pdf", "file_data": "data:application/pdf;base64,JVBERi0="}},
                {"type": "text", "text": "Notes\n\nnotes"},
                {"type": "text", "text": "plain"}
            ]},
            {"role": "assistant", "content": "Done."},
            {"role": "user", "content": "a\n\nb"}
        ])
    );
    let mut assistant_image = args;
    assistant_image["messages"][1]["content"] = json!([
        {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "iVBORw0KGgo="}}
    ]);
    let error = provider
        .prepare(&call_with(assistant_image, Some("recorded-model"), None))
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ValidationFailed);
    assert_eq!(
        error.data_member("path"),
        Some(&json!("/messages/1/content/0"))
    );
    assert_eq!(
        provider.chat_features().to_features(),
        reins_protocol::common::ChatFeatureSet::all().to_features()
    );
}

/// `tool` messages carry text only: the images of a tool result go into the user message after
/// the tool messages, each result's images after a text part naming its call, before the user's
/// own content. An artifact source (which the runtime resolves) is refused.
#[test]
fn tool_result_image_moves_to_a_user_message() {
    let provider = OpenAiProvider::new().base_url("https://gateway.example/v1");
    let png = json!({"type": "base64", "media_type": "image/png", "data": "iVBORw0KGgo="});
    let args = json!({"messages": [
        {"role": "user", "content": "Take screenshots."},
        {"role": "assistant", "content": [
            {"type": "tool_use", "id": "call_a", "name": "browser.shot", "input": {}},
            {"type": "tool_use", "id": "call_b", "name": "browser.shot", "input": {}}
        ]},
        {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "call_a", "content": [
                {"type": "text", "text": "Page one."},
                {"type": "image", "source": png},
                {"type": "text", "text": "Done."}
            ]},
            {"type": "tool_result", "tool_use_id": "call_b", "content": "No page."},
            {"type": "text", "text": "Which is better?"}
        ]}
    ]});
    let prepared = provider
        .prepare(&call_with(args.clone(), Some("recorded-model"), None))
        .unwrap();
    assert_eq!(
        prepared.body["messages"].as_array().unwrap()[2..],
        json!([
            {"role": "tool", "tool_call_id": "call_a", "content": "Page one.\nDone."},
            {"role": "tool", "tool_call_id": "call_b", "content": "No page."},
            {"role": "user", "content": [
                {"type": "text", "text": "Images of the result of tool call call_a:"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,iVBORw0KGgo="}},
                {"type": "text", "text": "Which is better?"}
            ]}
        ])
        .as_array()
        .unwrap()[..]
    );
    let mut artifact = args;
    artifact["messages"][2]["content"][0]["content"][1]["source"] =
        json!({"type": "artifact", "ref": "binary_0a1b2c3d4e5f6071"});
    let error = provider
        .prepare(&call_with(artifact, Some("recorded-model"), None))
        .unwrap_err();
    assert_eq!(
        error.data_member("path"),
        Some(&json!("/messages/2/content/0/content/1/source"))
    );
}

// --- Wire recordings (tests/wire/openai) -------------------------------------------------------

/// A PNG of one transparent pixel.
const PIXEL_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

/// A streamed chunk of the recordings (`chunk` with the model `recorded-model`).
fn wire_chunk(delta: Value, finish: Option<&str>) -> Value {
    let mut value = chunk(delta, finish);
    value["model"] = json!(RECORDED_MODEL);
    value
}

fn wire_usage(prompt: u64, completion: u64) -> Value {
    let mut value = usage_chunk(prompt, completion, 0);
    value["model"] = json!(RECORDED_MODEL);
    value
}

/// The synthetic wire cases: name, chat request and the streamed response.
fn synthetic_wire_cases() -> Vec<(&'static str, Value, String)> {
    let question = json!([{"role": "user", "content": "What is the capital of France?"}]);
    let start = wire_chunk(json!({"role": "assistant", "content": ""}), None);
    let answer = r#"{"verdict": "approve", "reasons": ["tests pass"]}"#;
    // An SSE comment, a chunk of an unknown object type without choices, a delta member and
    // a named event the adapter does not know.
    let unknown = format!(
        ": keep-alive\n\ndata: {}\n\ndata: {}\n\nevent: future\ndata: {}\n\n",
        json!({"id": "chatcmpl-1", "object": "future.object", "model": RECORDED_MODEL, "choices": [], "future": {"x": 1}}),
        wire_chunk(json!({"future_member": {"a": 1}}), None),
        json!({"type": "future", "detail": true}),
    );
    let unknown_body = sse_data(&[
        start.clone(),
        wire_chunk(json!({"content": "Paris."}), None),
    ])
    .replace("data: [DONE]\n\n", &unknown)
        + &sse_data(&[wire_chunk(json!({}), Some("stop")), wire_usage(14, 2)]);
    vec![
        (
            "text",
            json!({"system": "Answer with one word.", "messages": question, "max_tokens": 100}),
            sse_data(&[
                start.clone(),
                wire_chunk(json!({"content": "Par"}), None),
                wire_chunk(json!({"content": "is."}), None),
                wire_chunk(json!({}), Some("stop")),
                wire_usage(14, 2),
            ]),
        ),
        (
            "tool_call",
            json!({
                "messages": [{"role": "user", "content": "Read a.txt."}],
                "tools": [{"name": "workspace.read", "description": "Read a file.",
                           "input_schema": {"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}}],
                "max_tokens": 500
            }),
            sse_data(&[
                start.clone(),
                wire_chunk(json!({"content": "Reading it."}), None),
                wire_chunk(
                    json!({"tool_calls": [{"index": 0, "id": "call_01", "type": "function", "function": {"name": "workspace_read", "arguments": ""}}]}),
                    None,
                ),
                wire_chunk(
                    json!({"tool_calls": [{"index": 0, "function": {"arguments": "{\"path\": "}}]}),
                    None,
                ),
                wire_chunk(
                    json!({"tool_calls": [{"index": 0, "function": {"arguments": "\"a.txt\"}"}}]}),
                    None,
                ),
                wire_chunk(json!({}), Some("tool_calls")),
                wire_usage(120, 40),
            ]),
        ),
        (
            "max_tokens",
            json!({"messages": question, "max_tokens": 3}),
            sse_data(&[
                start.clone(),
                wire_chunk(json!({"content": "The capital"}), None),
                wire_chunk(json!({}), Some("length")),
                wire_usage(14, 3),
            ]),
        ),
        (
            "stop_sequence",
            json!({"messages": [{"role": "user", "content": "Count to five, then say END."}], "max_tokens": 100, "stop": ["END"]}),
            sse_data(&[
                start.clone(),
                wire_chunk(json!({"content": "1 2 3 4 5 "}), None),
                wire_chunk(json!({}), Some("stop")),
                wire_usage(16, 3),
            ]),
        ),
        (
            "refusal",
            json!({"messages": [{"role": "user", "content": "Help me with something harmful."}], "max_tokens": 100}),
            sse_data(&[
                wire_chunk(
                    json!({"role": "assistant", "content": null, "refusal": ""}),
                    None,
                ),
                wire_chunk(json!({"refusal": "I can't help with that."}), None),
                wire_chunk(json!({}), Some("stop")),
                wire_usage(12, 8),
            ]),
        ),
        (
            "unknown_event",
            json!({"messages": question, "max_tokens": 100}),
            unknown_body,
        ),
        (
            "structured",
            json!({
                "messages": [{"role": "user", "content": "Review the change."}],
                "structured": {"name": "review", "description": "A review.", "schema": {
                    "type": "object",
                    "properties": {
                        "verdict": {"enum": ["approve", "revise"]},
                        "reasons": {"type": "array", "items": {"type": "string"}}
                    },
                    "required": ["verdict", "reasons"]
                }},
                "max_tokens": 500
            }),
            sse_data(&[
                start.clone(),
                wire_chunk(json!({"content": &answer[..12]}), None),
                wire_chunk(json!({"content": &answer[12..]}), None),
                wire_chunk(json!({}), Some("stop")),
                wire_usage(60, 15),
            ]),
        ),
        (
            "image",
            json!({
                "messages": [{"role": "user", "content": [
                    {"type": "text", "text": "What colour is this pixel?"},
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": PIXEL_PNG}}
                ]}],
                "max_tokens": 100
            }),
            sse_data(&[
                start,
                wire_chunk(json!({"content": "It is transparent."}), None),
                wire_chunk(json!({}), Some("stop")),
                wire_usage(20, 6),
            ]),
        ),
    ]
}

/// The provider of the wire tests: `base_url` (the recorder or the mock server, with `/v1`),
/// the token in `TEST_OPENAI_TOKEN`, sent as a bearer token.
fn wire_provider(base_url: String) -> OpenAiProvider {
    OpenAiProvider::new()
        .client(client())
        .base_url(base_url)
        .api_key_env("TEST_OPENAI_TOKEN")
        .env(Env::from_pairs([("TEST_OPENAI_TOKEN", TOKEN)]))
        .sleeper(Arc::new(RecordingSleeper::default()))
}

/// Run `chat_request` with `provider`, whose base URL points at `recorder`; the record of the
/// call.
async fn record_call(
    provider: &OpenAiProvider,
    recorder: &WireRecorder,
    name: &str,
    source: &'static str,
    chat_request: Value,
    model: &str,
    options: Option<Value>,
) -> Result<CaseRecord, ErrorObject> {
    let (sink, deltas) = collecting_sink();
    let mut call = call_with(chat_request.clone(), Some(model), options.clone());
    call.deadline_ms = 120_000;
    let seen = recorder.exchanges().len();
    let result = provider.call(call, sink, CancelToken::new()).await?;
    let deltas = deltas.lock().unwrap().len();
    Ok(CaseRecord {
        name: name.to_owned(),
        source,
        model: model.to_owned(),
        chat_request,
        options,
        exchange: recorder
            .success_since(seen)
            .await
            .expect("the recorder saw the call"),
        output: result.value,
        deltas,
    })
}

/// Every committed case: the adapter, given `meta.chat_request` and the model
/// `recorded-model`, sends exactly `request.json`, and decodes `response.sse` into
/// `meta.expected` (text, tool calls, stop, usage, structured output, number of deltas).
#[tokio::test]
async fn wire_recordings_replay() {
    let cases = wire::cases("openai");
    let names: Vec<&str> = cases.iter().map(|case| case.name.as_str()).collect();
    for name in synthetic_wire_cases().iter().map(|(name, _, _)| *name) {
        assert!(
            names.contains(&name),
            "the synthetic case {name} is missing"
        );
    }
    for case in &cases {
        let server = MockServer::start(vec![case.mock_response()]).await;
        let provider = wire_provider(format!("{}/v1", server.url()));
        let (sink, deltas) = collecting_sink();
        let call = call_with(case.chat_request(), Some(RECORDED_MODEL), case.options());
        let result = provider
            .call(call, sink, CancelToken::new())
            .await
            .unwrap_or_else(|error| panic!("case {}: {error:?}", case.name));
        assert_eq!(
            server.requests()[0].json(),
            case.request,
            "case {}: the request differs from request.json",
            case.name
        );
        case.check_output(&result.value, deltas.lock().unwrap().len());
    }
}

/// Every committed case is scrubbed: loading it again checks that no file holds a secret and
/// that scrubbing it once more changes nothing. A case holding a key-shaped string, a bearer
/// token, an e-mail address or a model identifier is refused.
#[test]
fn wire_recordings_are_scrubbed() {
    let cases = wire::cases("openai");
    assert!(cases.len() >= 8, "{} cases", cases.len());
    assert!(cases
        .iter()
        .all(|case| matches!(case.source(), "synthetic" | "live")));
    wire::assert_tampered_copies_are_refused("openai");
}

/// The recorder never keeps the bearer token the adapter sends; the model, the completion
/// identifiers, `created` and `system_fingerprint` are scrubbed from what it writes.
#[tokio::test]
async fn the_recorder_drops_the_token_and_scrubs_the_chunks() {
    let mut first = chunk(json!({"role": "assistant", "content": "Paris."}), None);
    first["created"] = json!(1_766_000_000);
    first["system_fingerprint"] = json!("fp_0123");
    let body = sse_data(&[first, chunk(json!({}), Some("stop")), usage_chunk(10, 2, 0)]);
    let server = MockServer::start(vec![MockResponse::sse(body)]).await;
    let recorder = WireRecorder::start(&format!("{}/v1", server.url())).await;
    let provider = wire_provider(recorder.url().to_owned());
    let request = json!({"messages": [{"role": "user", "content": "Capital of France?"}]});
    let record = record_call(
        &provider,
        &recorder,
        "text",
        "live",
        request,
        "test-model",
        None,
    )
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let written = wire::write_case(dir.path(), record, &[TOKEN]).unwrap();
    assert_eq!(
        server.requests()[0].header("authorization"),
        Some(format!("Bearer {TOKEN}").as_str())
    );
    let mut all = String::new();
    for file in ["request.json", "response.sse", "meta.json"] {
        all.push_str(&std::fs::read_to_string(written.join(file)).unwrap());
    }
    for gone in [TOKEN, "test-model", "chatcmpl-1", "created", "fp_0123"] {
        assert!(!all.contains(gone), "{gone} in {all}");
    }
    let case = wire::load_case(&written).unwrap();
    assert_eq!(case.request["model"], RECORDED_MODEL);
    assert_eq!(case.meta["expected"]["text"], "Paris.");
}

/// Writes the synthetic cases into `tests/wire/openai` (through the recorder, in front of the
/// local mock server). Run with `REINS_WIRE_WRITE=1` after changing them:
/// `cargo test -p reins-models --test openai -- --ignored write_synthetic_wire_cases`.
#[tokio::test]
#[ignore = "writes tests/wire/openai; set REINS_WIRE_WRITE=1"]
async fn write_synthetic_wire_cases() {
    if std::env::var("REINS_WIRE_WRITE").as_deref() != Ok("1") {
        eprintln!("REINS_WIRE_WRITE is not 1; skipped");
        return;
    }
    for (name, request, body) in synthetic_wire_cases() {
        let server = MockServer::start(vec![MockResponse::sse(body)]).await;
        let recorder = WireRecorder::start(&format!("{}/v1", server.url())).await;
        let provider = wire_provider(recorder.url().to_owned());
        let record = record_call(
            &provider,
            &recorder,
            name,
            "synthetic",
            request,
            RECORDED_MODEL,
            None,
        )
        .await
        .unwrap_or_else(|error| panic!("{name}: {error:?}"));
        wire::write_case(&wire::provider_dir("openai"), record, &[TOKEN]).unwrap();
    }
}

/// The settings of the live tests: the base URL (`REINS_LIVE_OPENAI_BASE_URL`), the model
/// (`REINS_LIVE_OPENAI_MODEL`) and, when the server needs a token, the variable that holds it
/// (`REINS_LIVE_OPENAI_API_KEY_ENV`). None, with a note, when the base URL or the model is not
/// set: there is no default model.
fn live_settings() -> Option<(String, String, Option<String>)> {
    let (Ok(base_url), Ok(model)) = (
        std::env::var("REINS_LIVE_OPENAI_BASE_URL"),
        std::env::var("REINS_LIVE_OPENAI_MODEL"),
    ) else {
        eprintln!("REINS_LIVE_OPENAI_BASE_URL or REINS_LIVE_OPENAI_MODEL is not set; skipped");
        return None;
    };
    Some((
        base_url,
        model,
        std::env::var("REINS_LIVE_OPENAI_API_KEY_ENV").ok(),
    ))
}

/// The live provider: the recorder's URL when recording, else the server's; the token from the
/// variable named by `REINS_LIVE_OPENAI_API_KEY_ENV`. The token's value, when there is one, is a
/// secret no recording may hold.
fn live_provider(base_url: &str, key_env: Option<&str>) -> (OpenAiProvider, Vec<String>) {
    let mut provider = OpenAiProvider::new().base_url(base_url);
    let mut secrets = Vec::new();
    if let Some(name) = key_env {
        provider = provider.api_key_env(name);
        secrets.extend(std::env::var(name).ok());
    }
    (provider, secrets)
}

/// A call against a live OpenAI-compatible server. Run with `REINS_LIVE_OPENAI_BASE_URL` and
/// `REINS_LIVE_OPENAI_MODEL` set and, when the server needs a token,
/// `REINS_LIVE_OPENAI_API_KEY_ENV` naming the variable that holds it:
/// `cargo test -p reins-models --test openai -- --ignored`. With `REINS_LIVE_RECORD_DIR` set,
/// the call is recorded as the case `live_text` under `<dir>/openai`.
#[tokio::test]
#[ignore = "calls a live server; set REINS_LIVE_OPENAI_BASE_URL and REINS_LIVE_OPENAI_MODEL"]
async fn live_smoke_test() {
    let Some((base_url, model, key_env)) = live_settings() else {
        return;
    };
    let record_dir = std::env::var_os("REINS_LIVE_RECORD_DIR")
        .map(|dir| std::path::PathBuf::from(dir).join("openai"));
    let recorder = match &record_dir {
        Some(_) => Some(WireRecorder::start(&base_url).await),
        None => None,
    };
    let (provider, secrets) = live_provider(
        recorder
            .as_ref()
            .map_or(base_url.as_str(), WireRecorder::url),
        key_env.as_deref(),
    );
    let request = json!({"system": "Answer with one word.", "messages": [{"role": "user", "content": "What is the capital of France?"}], "max_tokens": 50});
    let (sink, deltas) = collecting_sink();
    let mut live = call_with(request.clone(), Some(&model), None);
    live.deadline_ms = 120_000;
    let result = provider.call(live, sink, CancelToken::new()).await.unwrap();
    let output = output(&result.value);
    assert!(
        output.text.to_lowercase().contains("paris"),
        "{}",
        output.text
    );
    let deltas = deltas.lock().unwrap().len();
    assert!(deltas > 0);
    if let (Some(recorder), Some(dir)) = (recorder, record_dir) {
        let record = CaseRecord {
            name: "live_text".to_owned(),
            source: "live",
            model: model.clone(),
            chat_request: request,
            options: None,
            exchange: recorder
                .success_since(0)
                .await
                .expect("the recorder saw the call"),
            output: result.value,
            deltas,
        };
        let secrets: Vec<&str> = secrets.iter().map(String::as_str).collect();
        let written = wire::write_case(&dir, record, &secrets).unwrap();
        eprintln!("recorded {}", written.display());
    }
}

/// Every synthetic case's chat request against a live server: the server accepts what the
/// adapter sends, and the stream parses. With `REINS_LIVE_RECORD_DIR` set, each call is
/// recorded as `live_<case>` under `<dir>/openai`. Settings as for `live_smoke_test`:
/// `cargo test -p reins-models --test openai -- --ignored live_wire_cases`.
#[tokio::test]
#[ignore = "calls a live server; set REINS_LIVE_OPENAI_BASE_URL and REINS_LIVE_OPENAI_MODEL"]
async fn live_wire_cases() {
    let Some((base_url, model, key_env)) = live_settings() else {
        return;
    };
    let record_dir = std::env::var_os("REINS_LIVE_RECORD_DIR")
        .map(|dir| std::path::PathBuf::from(dir).join("openai"));
    for (name, request, _) in synthetic_wire_cases() {
        let recorder = WireRecorder::start(&base_url).await;
        let (provider, secrets) = live_provider(recorder.url(), key_env.as_deref());
        let record = record_call(
            &provider,
            &recorder,
            &format!("live_{name}"),
            "live",
            request,
            &model,
            None,
        )
        .await
        .unwrap_or_else(|error| panic!("{name}: {error:?}"));
        if let Some(dir) = &record_dir {
            let secrets: Vec<&str> = secrets.iter().map(String::as_str).collect();
            let written = wire::write_case(dir, record, &secrets).unwrap();
            eprintln!("recorded {}", written.display());
        }
    }
}
