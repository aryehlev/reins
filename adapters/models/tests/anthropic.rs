//! The Anthropic adapter against a local mock server: request bodies, stream decoding (also split
//! at every byte), stop reasons, the raw round trip, refusal fallbacks and tool-call indexes around
//! them, usage and cost, HTTP errors, retries and `retry-after`, errors in the middle of a stream,
//! malformed streams, cancellation (the server sees the connection close), deadlines, credentials
//! and their redaction, refused redirects (the second host receives nothing), blank text, structured
//! answers, images and documents. Also the wire recordings (replay, scrubbing, the recorder) and the
//! live tests, which are ignored unless they are asked for.

mod support;

use std::sync::Arc;
use std::time::Duration;

use reins_core::call::{CancelToken, DeltaSink};
use reins_core::model::{ModelCall, ModelProvider};
use reins_core::time::{Clock, ManualClock};
use reins_models::anthropic::{self, AnthropicProvider};
use reins_models::chat::assistant_message;
use reins_models::{Env, Price};
use reins_protocol::model::{ChatOutput, StopReason};
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::{json, Map, Value};
use support::wire::{self, CaseRecord, WireRecorder, RECORDED_MODEL};
use support::{
    client, collecting_sink, sse_events, MockResponse, MockServer, Part, RecordingSleeper,
};

const KEY: &str = "sk-ant-test-0123456789-not-a-real-key";

fn object(value: Value) -> Map<String, Value> {
    value.as_object().expect("an object").clone()
}

fn call_with(args: Value, model: Option<&str>, options: Option<Value>) -> ModelCall {
    ModelCall {
        call: "call_1".parse().unwrap(),
        effect: "r/0".parse().unwrap(),
        run: "r".parse().unwrap(),
        role: "coder".parse().unwrap(),
        provider: "anthropic".parse().unwrap(),
        model: model.map(str::to_owned),
        args: object(args),
        options: options.map(object),
        deadline_ms: 60_000,
        attempt: 1,
    }
}

fn call(args: Value) -> ModelCall {
    call_with(args, Some("claude-opus-5-5"), None)
}

fn hello() -> Value {
    json!({"messages": [{"role": "user", "content": "Hello"}]})
}

fn mock_provider(server: &MockServer) -> (AnthropicProvider, Arc<RecordingSleeper>) {
    let sleeper = Arc::new(RecordingSleeper::default());
    let provider = AnthropicProvider::new()
        .client(client())
        .base_url(server.url())
        .env(Env::from_pairs([("ANTHROPIC_API_KEY", KEY)]))
        .sleeper(sleeper.clone());
    (provider, sleeper)
}

fn start(model: &str, input_tokens: u64) -> (&'static str, Value) {
    (
        "message_start",
        json!({"type": "message_start", "message": {
            "id": "msg_01", "type": "message", "role": "assistant", "model": model,
            "content": [], "stop_reason": null, "stop_sequence": null,
            "usage": {"input_tokens": input_tokens, "output_tokens": 1,
                      "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0}
        }}),
    )
}

fn text_block(index: u64, parts: &[&str]) -> Vec<(&'static str, Value)> {
    let mut events = vec![(
        "content_block_start",
        json!({"type": "content_block_start", "index": index, "content_block": {"type": "text", "text": ""}}),
    )];
    for part in parts {
        events.push((
            "content_block_delta",
            json!({"type": "content_block_delta", "index": index, "delta": {"type": "text_delta", "text": part}}),
        ));
    }
    events.push((
        "content_block_stop",
        json!({"type": "content_block_stop", "index": index}),
    ));
    events
}

fn tool_block(index: u64, id: &str, name: &str, parts: &[&str]) -> Vec<(&'static str, Value)> {
    let mut events = vec![(
        "content_block_start",
        json!({"type": "content_block_start", "index": index,
               "content_block": {"type": "tool_use", "id": id, "name": name, "input": {}}}),
    )];
    for part in parts {
        events.push((
            "content_block_delta",
            json!({"type": "content_block_delta", "index": index,
                   "delta": {"type": "input_json_delta", "partial_json": part}}),
        ));
    }
    events.push((
        "content_block_stop",
        json!({"type": "content_block_stop", "index": index}),
    ));
    events
}

fn end(stop_reason: &str, output_tokens: u64) -> Vec<(&'static str, Value)> {
    vec![
        (
            "message_delta",
            json!({"type": "message_delta", "delta": {"stop_reason": stop_reason, "stop_sequence": null},
                   "usage": {"output_tokens": output_tokens}}),
        ),
        ("message_stop", json!({"type": "message_stop"})),
    ]
}

fn stream(parts: Vec<Vec<(&'static str, Value)>>) -> String {
    let events: Vec<(&str, Value)> = parts.into_iter().flatten().collect();
    sse_events(&events)
}

fn simple(text: &str, stop: &str) -> String {
    stream(vec![
        vec![start("claude-opus-5-5", 10)],
        text_block(0, &[text]),
        end(stop, 5),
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
    let server = MockServer::start(vec![MockResponse::sse(simple("Done.", "end_turn"))]).await;
    let (provider, _) = mock_provider(&server);
    let args = json!({
        "system": "You are terse.",
        "messages": [
            {"role": "user", "content": "List the files."},
            {"role": "assistant", "content": [
                {"type": "text", "text": "Listing."},
                {"type": "tool_use", "id": "toolu_1", "name": "workspace.list", "input": {"path": "."}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_1", "content": "a.txt\nb.txt"},
                {"type": "tool_result", "tool_use_id": "toolu_2", "content": [{"type": "text", "text": "boom"}], "is_error": true},
                {"type": "text", "text": "Now summarize."}
            ]}
        ],
        "tools": [
            {"name": "workspace.list", "description": "List files.",
             "input_schema": {"type": "object", "properties": {"path": {"type": "string"}}}},
            {"name": "finish", "description": "Finish.", "input_schema": {"type": "object"}}
        ],
        "max_tokens": 1000,
        "temperature": 0.2,
        "stop": ["END"],
        "options": {
            "anthropic": {
                "output_config": {"effort": "high"},
                "temperature": 0.5,
                "top_k": 5,
                "tool_choice": {"type": "any"},
                "metadata": {"user_id": "opaque-1"}
            },
            "openai": {"seed": 1}
        }
    });
    let options = json!({"output_config": {"format": {"type": "json_schema", "schema": {"type": "object"}}},
                         "betas": ["context-1m-2025-08-07"]});
    let (sink, deltas) = collecting_sink();
    let result = provider
        .call(
            call_with(args, Some("claude-opus-5-5"), Some(options)),
            sink,
            CancelToken::new(),
        )
        .await
        .unwrap();

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/v1/messages");
    assert_eq!(request.header("content-type"), Some("application/json"));
    assert_eq!(request.header("anthropic-version"), Some("2026-10-21"));
    assert_eq!(request.header("x-api-key"), Some(KEY));
    assert_eq!(request.header("authorization"), None);
    assert_eq!(
        request.header("anthropic-beta"),
        Some("context-1m-2025-08-07,server-side-fallback-2026-07-01")
    );
    assert_eq!(
        request.json(),
        json!({
            "model": "claude-opus-5-5",
            "max_tokens": 1000,
            "stream": true,
            "system": "You are terse.",
            "messages": [
                {"role": "user", "content": "List the files."},
                {"role": "assistant", "content": [
                    {"type": "text", "text": "Listing."},
                    {"type": "tool_use", "id": "toolu_1", "name": "workspace_list", "input": {"path": "."}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_1", "content": "a.txt\nb.txt"},
                    {"type": "tool_result", "tool_use_id": "toolu_2", "content": [{"type": "text", "text": "boom"}], "is_error": true},
                    {"type": "text", "text": "Now summarize."}
                ]}
            ],
            "tools": [
                {"name": "workspace_list", "description": "List files.",
                 "input_schema": {"type": "object", "properties": {"path": {"type": "string"}}}},
                {"name": "finish", "description": "Finish.", "input_schema": {"type": "object"}}
            ],
            "stop_sequences": ["END"],
            "output_config": {"effort": "high", "format": {"type": "json_schema", "schema": {"type": "object"}}},
            "metadata": {"user_id": "opaque-1"},
            "fallbacks": "default"
        })
    );

    let output = output(&result.value);
    assert_eq!(output.text, "Done.");
    assert_eq!(output.stop, StopReason::End);
    let raw = &output.raw.unwrap()["anthropic"];
    assert_eq!(
        raw["omitted"],
        json!(["temperature", "tool_choice", "top_k"])
    );
    assert_eq!(
        deltas.lock().unwrap().clone(),
        vec![json!({"text": "Done."})]
    );
}

#[tokio::test]
async fn defaults_and_fallback_settings() {
    let responses = (0..5)
        .map(|_| MockResponse::sse(simple("ok", "end_turn")))
        .collect();
    let server = MockServer::start(responses).await;
    let (provider, _) = mock_provider(&server);
    let with = |options: Value| {
        let mut args = hello();
        args["options"] = json!({"anthropic": options});
        args
    };

    // The default model, max_tokens and refusal fallbacks.
    provider
        .call(
            call_with(hello(), None, None),
            DeltaSink::discard(),
            CancelToken::new(),
        )
        .await
        .unwrap();
    // Any value of `fallbacks` turns the default off: null and false send nothing.
    provider
        .call(
            call(with(json!({"fallbacks": null}))),
            DeltaSink::discard(),
            CancelToken::new(),
        )
        .await
        .unwrap();
    provider
        .call(
            call_with(
                hello(),
                Some("claude-sonnet-5-5"),
                Some(json!({"fallbacks": false})),
            ),
            DeltaSink::discard(),
            CancelToken::new(),
        )
        .await
        .unwrap();
    // An explicit list is sent as it is, with the beta.
    provider
        .call(
            call(with(json!({"fallbacks": [{"model": "claude-opus-4-8"}]}))),
            DeltaSink::discard(),
            CancelToken::new(),
        )
        .await
        .unwrap();
    // Models without server-side fallbacks get neither.
    provider
        .call(
            call_with(hello(), Some("claude-haiku-5-5"), None),
            DeltaSink::discard(),
            CancelToken::new(),
        )
        .await
        .unwrap();

    let requests = server.requests();
    let bodies: Vec<Value> = requests.iter().map(|request| request.json()).collect();
    assert_eq!(bodies[0]["model"], "claude-opus-5-5");
    assert_eq!(bodies[0]["max_tokens"], 64000);
    assert_eq!(bodies[0]["fallbacks"], "default");
    assert!(bodies[0].get("temperature").is_none());
    assert!(bodies[0].get("thinking").is_none());
    assert!(bodies[0].get("tool_choice").is_none());
    assert_eq!(
        requests[0].header("anthropic-beta"),
        Some(anthropic::FALLBACK_BETA)
    );
    for index in [1, 2, 4] {
        assert!(bodies[index].get("fallbacks").is_none(), "{index}");
        assert_eq!(requests[index].header("anthropic-beta"), None, "{index}");
    }
    assert_eq!(
        bodies[3]["fallbacks"],
        json!([{"model": "claude-opus-4-8"}])
    );
    assert_eq!(
        requests[3].header("anthropic-beta"),
        Some(anthropic::FALLBACK_BETA)
    );
    assert_eq!(bodies[4]["model"], "claude-haiku-5-5");
}

#[tokio::test]
async fn a_forcing_tool_choice_is_dropped_and_auto_is_kept() {
    let server = MockServer::start(vec![
        MockResponse::sse(simple("ok", "end_turn")),
        MockResponse::sse(simple("ok", "end_turn")),
    ])
    .await;
    let (provider, _) = mock_provider(&server);
    for choice in [
        json!({"type": "tool", "name": "x"}),
        json!({"type": "auto", "disable_parallel_tool_use": true}),
    ] {
        let mut args = hello();
        args["options"] = json!({"anthropic": {"tool_choice": choice}});
        provider
            .call(call(args), DeltaSink::discard(), CancelToken::new())
            .await
            .unwrap();
    }
    let bodies: Vec<Value> = server
        .requests()
        .iter()
        .map(|request| request.json())
        .collect();
    assert!(bodies[0].get("tool_choice").is_none());
    assert_eq!(
        bodies[1]["tool_choice"],
        json!({"type": "auto", "disable_parallel_tool_use": true})
    );
}

#[tokio::test]
async fn streaming_text_tool_calls_usage_and_cost() {
    let body = stream(vec![
        vec![
            start("claude-opus-5-5", 1000),
            ("ping", json!({"type": "ping"})),
            (
                "content_block_start",
                json!({"type": "content_block_start", "index": 0,
                       "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
            ),
            (
                "content_block_delta",
                json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "Let me look."}}),
            ),
            (
                "content_block_delta",
                json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "c2lnbmF0dXJl"}}),
            ),
            (
                "content_block_stop",
                json!({"type": "content_block_stop", "index": 0}),
            ),
            (
                "some_future_event",
                json!({"type": "some_future_event", "x": 1}),
            ),
        ],
        text_block(1, &["I will ", "read it."]),
        tool_block(
            2,
            "toolu_a",
            "workspace_read",
            &["{\"pa", "th\": \"src/", "lib.rs\"}"],
        ),
        tool_block(3, "toolu_b", "finish", &[]),
        vec![
            (
                "message_delta",
                json!({"type": "message_delta", "delta": {"stop_reason": "tool_use", "stop_sequence": null},
                       "usage": {"output_tokens": 200, "cache_read_input_tokens": 3000, "cache_creation_input_tokens": 400}}),
            ),
            ("message_stop", json!({"type": "message_stop"})),
        ],
    ]);
    let server =
        MockServer::start(vec![MockResponse::sse(body).header("request-id", "req_123")]).await;
    let (provider, _) = mock_provider(&server);
    let (sink, deltas) = collecting_sink();
    let args = json!({
        "messages": [{"role": "user", "content": "Read lib.rs"}],
        "tools": [{"name": "workspace.read", "description": "Read a file.", "input_schema": {"type": "object"}},
                  {"name": "finish", "description": "Finish.", "input_schema": {"type": "object"}}]
    });
    let result = provider
        .call(call(args), sink, CancelToken::new())
        .await
        .unwrap();
    assert_eq!(
        server.requests()[0].json()["tools"][0]["name"],
        "workspace_read"
    );

    let output = output(&result.value);
    assert_eq!(output.text, "I will read it.");
    assert_eq!(output.stop, StopReason::ToolCalls);
    assert_eq!(output.tool_calls.len(), 2);
    assert_eq!(output.tool_calls[0].id, "toolu_a");
    assert_eq!(output.tool_calls[0].name, "workspace.read");
    assert_eq!(
        Value::Object(output.tool_calls[0].args.clone()),
        json!({"path": "src/lib.rs"})
    );
    assert_eq!(output.tool_calls[1].name, "finish");
    assert!(output.tool_calls[1].args.is_empty());

    assert_eq!(output.usage.input_tokens, 1000);
    assert_eq!(output.usage.output_tokens, 200);
    assert_eq!(output.usage.cache_read_tokens, Some(3000));
    assert_eq!(output.usage.cache_write_tokens, Some(400));
    // 1000 × 4 + 200 × 20 + 3000 × 0.20 + 400 × 5, per million
    assert_eq!(output.usage.cost_usd, Some(0.0106));
    assert_eq!(result.usage, Some(output.usage));

    let raw = &output.raw.as_ref().unwrap()["anthropic"];
    assert_eq!(raw["id"], "msg_01");
    assert_eq!(raw["model"], "claude-opus-5-5");
    assert_eq!(raw["stop_reason"], "tool_use");
    assert_eq!(
        raw["content"],
        json!([
            {"type": "thinking", "thinking": "Let me look.", "signature": "c2lnbmF0dXJl"},
            {"type": "text", "text": "I will read it."},
            {"type": "tool_use", "id": "toolu_a", "name": "workspace_read", "input": {"path": "src/lib.rs"}},
            {"type": "tool_use", "id": "toolu_b", "name": "finish", "input": {}}
        ])
    );
    assert_eq!(
        deltas.lock().unwrap().clone(),
        vec![
            json!({"text": "I will "}),
            json!({"text": "read it."}),
            json!({"tool_call": {"index": 0, "id": "toolu_a", "name": "workspace.read"}}),
            json!({"tool_call": {"index": 0, "args_delta": "{\"pa"}}),
            json!({"tool_call": {"index": 0, "args_delta": "th\": \"src/"}}),
            json!({"tool_call": {"index": 0, "args_delta": "lib.rs\"}"}}),
            json!({"tool_call": {"index": 1, "id": "toolu_b", "name": "finish"}}),
        ]
    );
    for delta in deltas.lock().unwrap().iter() {
        reins_protocol::schema::Definition::CHAT_DELTA
            .validate(delta)
            .unwrap_or_else(|issues| panic!("{delta}: {issues:?}"));
    }
    reins_protocol::schema::Definition::CHAT_OUTPUT
        .validate(&result.value)
        .unwrap_or_else(|issues| panic!("{issues:?}"));
}

#[tokio::test]
async fn the_stream_decodes_the_same_however_it_is_split() {
    let body = stream(vec![
        vec![start("claude-opus-5-5", 10)],
        text_block(0, &["h\u{e9}llo ", "\u{1f600} world"]),
        tool_block(1, "toolu_a", "finish", &["{\"ok\":", " true}"]),
        end("tool_use", 7),
    ]);
    let bytes = body.into_bytes();
    let mut expected: Option<Value> = None;
    for pieces in [1usize, 2, 3, 7, 13, 64] {
        let size = bytes.len().div_ceil(pieces);
        let parts: Vec<Part> = bytes
            .chunks(size.max(1))
            .flat_map(|chunk| [Part::Bytes(chunk.to_vec()), Part::Pause(1)])
            .collect();
        let server = MockServer::start(vec![MockResponse::sse_parts(parts)]).await;
        let (provider, _) = mock_provider(&server);
        let result = provider
            .call(call(hello()), DeltaSink::discard(), CancelToken::new())
            .await
            .unwrap();
        let value = result.value;
        assert_eq!(value["text"], "h\u{e9}llo \u{1f600} world");
        match &expected {
            None => expected = Some(value),
            Some(first) => assert_eq!(&value, first, "{pieces} pieces"),
        }
    }
}

#[tokio::test]
async fn every_stop_reason_maps() {
    let cases = [
        ("end_turn", StopReason::End),
        ("tool_use", StopReason::ToolCalls),
        ("max_tokens", StopReason::MaxTokens),
        ("stop_sequence", StopReason::StopSequence),
        ("refusal", StopReason::Refusal),
        ("pause_turn", StopReason::End),
        ("model_context_window_exceeded", StopReason::End),
    ];
    let mut responses = Vec::new();
    for (stop, _) in &cases {
        let mut events = vec![start("claude-opus-5-5", 10)];
        events.extend(text_block(0, &["x"]));
        events.push((
            "message_delta",
            if *stop == "stop_sequence" {
                json!({"type": "message_delta", "delta": {"stop_reason": stop, "stop_sequence": "END"}, "usage": {"output_tokens": 1}})
            } else if *stop == "refusal" {
                json!({"type": "message_delta", "delta": {"stop_reason": stop, "stop_details": {"type": "refusal", "category": "cyber"}}, "usage": {"output_tokens": 1}})
            } else {
                json!({"type": "message_delta", "delta": {"stop_reason": stop}, "usage": {"output_tokens": 1}})
            },
        ));
        events.push(("message_stop", json!({"type": "message_stop"})));
        responses.push(MockResponse::sse(sse_events(&events)));
    }
    let server = MockServer::start(responses).await;
    let (provider, _) = mock_provider(&server);
    for (stop, canonical) in cases {
        let result = provider
            .call(call(hello()), DeltaSink::discard(), CancelToken::new())
            .await
            .unwrap();
        let output = output(&result.value);
        assert_eq!(output.stop, canonical, "{stop}");
        let raw = &output.raw.as_ref().unwrap()["anthropic"];
        assert_eq!(raw["stop_reason"], stop);
        match stop {
            "stop_sequence" => assert_eq!(raw["stop_sequence"], "END"),
            "refusal" => assert_eq!(
                raw["stop_details"],
                json!({"type": "refusal", "category": "cyber"})
            ),
            _ => assert!(raw.get("stop_details").is_none()),
        }
    }
}

#[tokio::test]
async fn raw_content_round_trips_into_the_next_request() {
    let first = stream(vec![
        vec![
            start("claude-opus-5-5", 10),
            (
                "content_block_start",
                json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
            ),
            (
                "content_block_delta",
                json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "U2lnbmVk"}}),
            ),
            (
                "content_block_stop",
                json!({"type": "content_block_stop", "index": 0}),
            ),
            (
                "content_block_start",
                json!({"type": "content_block_start", "index": 1, "content_block": {"type": "redacted_thinking", "data": "ZW5jcnlwdGVk"}}),
            ),
            (
                "content_block_stop",
                json!({"type": "content_block_stop", "index": 1}),
            ),
        ],
        tool_block(2, "toolu_9", "exec_run", &["{\"argv\": [\"ls\"]}"]),
        end("tool_use", 20),
    ]);
    let server = MockServer::start(vec![
        MockResponse::sse(first),
        MockResponse::sse(simple("Listed.", "end_turn")),
    ])
    .await;
    let (provider, _) = mock_provider(&server);
    let tools =
        json!([{"name": "exec.run", "description": "Run.", "input_schema": {"type": "object"}}]);
    let args = json!({"messages": [{"role": "user", "content": "ls"}], "tools": tools});
    let result = provider
        .call(call(args), DeltaSink::discard(), CancelToken::new())
        .await
        .unwrap();
    let first_output = output(&result.value);
    assert_eq!(first_output.tool_calls[0].name, "exec.run");

    let assistant = assistant_message(&first_output).unwrap();
    let next = json!({
        "messages": [
            {"role": "user", "content": "ls"},
            assistant,
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_9", "content": "a\nb"}]}
        ],
        "tools": tools
    });
    reins_protocol::schema::Definition::CHAT_REQUEST
        .validate(&next)
        .unwrap_or_else(|issues| panic!("{issues:?}"));
    provider
        .call(call(next), DeltaSink::discard(), CancelToken::new())
        .await
        .unwrap();

    let sent = server.requests()[1].json();
    assert_eq!(
        sent["messages"][1],
        json!({"role": "assistant", "content": [
            {"type": "thinking", "thinking": "", "signature": "U2lnbmVk"},
            {"type": "redacted_thinking", "data": "ZW5jcnlwdGVk"},
            {"type": "tool_use", "id": "toolu_9", "name": "exec_run", "input": {"argv": ["ls"]}}
        ]})
    );
    // Other providers' raw content is ignored: the canonical content is sent.
    let server = MockServer::start(vec![MockResponse::sse(simple("ok", "end_turn"))]).await;
    let (provider, _) = mock_provider(&server);
    let args = json!({"messages": [
        {"role": "user", "content": "hi"},
        {"role": "assistant", "content": "hello", "raw": {"openai": {"message": {"role": "assistant", "content": "hello"}}}},
        {"role": "user", "content": "again"}
    ]});
    provider
        .call(call(args), DeltaSink::discard(), CancelToken::new())
        .await
        .unwrap();
    assert_eq!(
        server.requests()[0].json()["messages"][1],
        json!({"role": "assistant", "content": "hello"})
    );
}

#[tokio::test]
async fn a_server_side_fallback_keeps_text_and_sums_usage() {
    let body = stream(vec![
        vec![start("claude-opus-5-5", 100)],
        text_block(0, &["Partial "]),
        tool_block(1, "toolu_old", "finish", &["{}"]),
        vec![
            (
                "content_block_start",
                json!({"type": "content_block_start", "index": 2, "content_block": {
                    "type": "fallback", "from": {"model": "claude-opus-5-5"}, "to": {"model": "claude-opus-5"}}}),
            ),
            (
                "content_block_stop",
                json!({"type": "content_block_stop", "index": 2}),
            ),
        ],
        text_block(3, &["answer."]),
        tool_block(4, "toolu_new", "finish", &["{\"done\": true}"]),
        vec![
            (
                "message_delta",
                json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {
                "output_tokens": 50,
                "iterations": [
                    {"type": "message", "model": "claude-opus-5-5", "input_tokens": 1000, "output_tokens": 10},
                    {"type": "fallback_message", "model": "claude-opus-5", "input_tokens": 1000, "output_tokens": 50}
                ]}}),
            ),
            ("message_stop", json!({"type": "message_stop"})),
        ],
    ]);
    let server = MockServer::start(vec![
        MockResponse::sse(body),
        MockResponse::sse(simple("ok", "end_turn")),
    ])
    .await;
    let (provider, _) = mock_provider(&server);
    let tools =
        json!([{"name": "finish", "description": "Finish.", "input_schema": {"type": "object"}}]);
    let result = provider
        .call(
            call(json!({"messages": [{"role": "user", "content": "go"}], "tools": tools})),
            DeltaSink::discard(),
            CancelToken::new(),
        )
        .await
        .unwrap();
    let first = output(&result.value);
    assert_eq!(first.text, "Partial answer.");
    assert_eq!(first.tool_calls.len(), 1);
    assert_eq!(first.tool_calls[0].id, "toolu_new");
    assert_eq!(
        (first.usage.input_tokens, first.usage.output_tokens),
        (2000, 60)
    );
    // 1000 × 4 + 10 × 20 + 1000 × 5 + 50 × 25, per million
    assert_eq!(first.usage.cost_usd, Some(0.01045));

    let assistant = assistant_message(&first).unwrap();
    let next = json!({"messages": [
        {"role": "user", "content": "go"},
        assistant,
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_new", "content": "ok"}]}
    ], "tools": tools});
    provider
        .call(call(next), DeltaSink::discard(), CancelToken::new())
        .await
        .unwrap();
    let kinds: Vec<String> = server.requests()[1].json()["messages"][1]["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(|block| block["type"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(kinds, ["text", "fallback", "text", "tool_use"]);
}

#[tokio::test]
async fn streamed_tool_call_indexes_match_the_output_after_a_fallback() {
    let body = stream(vec![
        vec![start("claude-opus-5-5", 10)],
        tool_block(0, "toolu_old", "finish", &["{}"]),
        vec![
            (
                "content_block_start",
                json!({"type": "content_block_start", "index": 1, "content_block": {
                    "type": "fallback", "from": {"model": "claude-opus-5-5"}, "to": {"model": "claude-opus-5"}}}),
            ),
            (
                "content_block_stop",
                json!({"type": "content_block_stop", "index": 1}),
            ),
        ],
        // No id: it cannot be answered, so it is neither streamed nor in the output.
        tool_block(2, "", "finish", &["{\"skipped\": 1}"]),
        tool_block(3, "toolu_a", "finish", &["{\"a\": 1}"]),
        tool_block(4, "toolu_b", "finish", &["{\"b\": 2}"]),
        end("tool_use", 5),
    ]);
    let server = MockServer::start(vec![MockResponse::sse(body)]).await;
    let (provider, _) = mock_provider(&server);
    let tools =
        json!([{"name": "finish", "description": "Finish.", "input_schema": {"type": "object"}}]);
    let (sink, deltas) = collecting_sink();
    let result = provider
        .call(
            call(json!({"messages": [{"role": "user", "content": "go"}], "tools": tools})),
            sink,
            CancelToken::new(),
        )
        .await
        .unwrap();
    let out = output(&result.value);
    let ids: Vec<&str> = out.tool_calls.iter().map(|call| call.id.as_str()).collect();
    assert_eq!(ids, ["toolu_a", "toolu_b"]);
    // The last announcement of each index names the call at that position of the output.
    let mut announced: std::collections::BTreeMap<u64, String> = Default::default();
    let mut args: std::collections::BTreeMap<u64, String> = Default::default();
    for delta in deltas.lock().unwrap().iter() {
        let Some(call) = delta.get("tool_call") else {
            continue;
        };
        let index = call["index"].as_u64().unwrap();
        if let Some(id) = call.get("id").and_then(Value::as_str) {
            assert!(!id.is_empty());
            announced.insert(index, id.to_owned());
            args.insert(index, String::new());
        }
        if let Some(fragment) = call.get("args_delta").and_then(Value::as_str) {
            args.get_mut(&index).unwrap().push_str(fragment);
        }
    }
    assert_eq!(announced.len(), out.tool_calls.len());
    for (position, call) in out.tool_calls.iter().enumerate() {
        assert_eq!(announced[&(position as u64)], call.id, "index {position}");
        let streamed: Value = serde_json::from_str(&args[&(position as u64)]).unwrap();
        assert_eq!(
            streamed,
            Value::Object(call.args.clone()),
            "index {position}"
        );
    }
    // The call without an id is kept in the provider-native content.
    let content = result.value["raw"]["anthropic"]["content"]
        .as_array()
        .unwrap();
    assert_eq!(
        content
            .iter()
            .filter(|block| block["type"] == "tool_use")
            .count(),
        4
    );
}

#[tokio::test]
async fn unparseable_tool_input_becomes_empty_args_with_diagnostics() {
    let body = stream(vec![
        vec![start("claude-opus-5-5", 10)],
        tool_block(0, "toolu_bad", "finish", &["{\"path\": \"unterminated"]),
        tool_block(1, "toolu_list", "finish", &["[1, 2]"]),
        end("tool_use", 5),
    ]);
    let server = MockServer::start(vec![MockResponse::sse(body)]).await;
    let (provider, _) = mock_provider(&server);
    let result = provider
        .call(call(hello()), DeltaSink::discard(), CancelToken::new())
        .await
        .unwrap();
    let output = output(&result.value);
    assert_eq!(output.tool_calls.len(), 2);
    assert!(output.tool_calls.iter().all(|call| call.args.is_empty()));
    let invalid = output.raw.as_ref().unwrap()["anthropic"]["invalid_tool_inputs"].clone();
    assert_eq!(invalid[0]["id"], "toolu_bad");
    assert_eq!(invalid[0]["partial_json"], "{\"path\": \"unterminated");
    assert!(invalid[0]["error"].as_str().unwrap().contains("EOF"));
    assert_eq!(invalid[1]["id"], "toolu_list");
    assert_eq!(invalid[1]["error"], "the input is not a JSON object");
}

#[tokio::test]
async fn permanent_http_errors_are_not_retried() {
    for (status, error_type) in [
        (400, "invalid_request_error"),
        (401, "authentication_error"),
        (402, "billing_error"),
        (403, "permission_error"),
        (404, "not_found_error"),
        (413, "request_too_large"),
    ] {
        let body = json!({"type": "error", "error": {"type": error_type, "message": "nope"}, "request_id": "req_body"});
        let server = MockServer::start(vec![
            MockResponse::json(status, body).header("request-id", "req_header")
        ])
        .await;
        let (provider, sleeper) = mock_provider(&server);
        let error = provider
            .call(call(hello()), DeltaSink::discard(), CancelToken::new())
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::ModelFailed, "{status}");
        assert_eq!(error.retryable, Some(false), "{status}");
        assert_eq!(reason(&error), "http_status");
        assert_eq!(error.data_member("status"), Some(&json!(status)));
        assert_eq!(error.data_member("type"), Some(&json!(error_type)));
        assert_eq!(error.data_member("request_id"), Some(&json!("req_body")));
        assert_eq!(error.data_member("provider"), Some(&json!("anthropic")));
        assert_eq!(error.data_member("attempts"), Some(&json!(1)));
        assert!(
            error.message.contains(&status.to_string()) && error.message.contains("nope"),
            "{}",
            error.message
        );
        assert_eq!(server.requests().len(), 1, "{status}");
        assert!(sleeper.pauses().is_empty());
    }
}

#[tokio::test]
async fn transient_http_errors_are_retried_with_backoff() {
    for (status, error_type) in [
        (429, "rate_limit_error"),
        (500, "api_error"),
        (504, "timeout_error"),
        (529, "overloaded_error"),
    ] {
        let failure = || {
            MockResponse::json(
                status,
                json!({"type": "error", "error": {"type": error_type, "message": "busy"}}),
            )
            .header("request-id", "req_h")
        };
        let server = MockServer::start(vec![failure(), failure(), failure()]).await;
        let (provider, sleeper) = mock_provider(&server);
        let error = provider
            .call(call(hello()), DeltaSink::discard(), CancelToken::new())
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::ModelFailed);
        assert_eq!(error.retryable, Some(true), "{status}");
        assert_eq!(error.data_member("attempts"), Some(&json!(3)));
        assert_eq!(error.data_member("request_id"), Some(&json!("req_h")));
        assert_eq!(server.requests().len(), 3, "{status}");
        let pauses = sleeper.pauses();
        assert_eq!(pauses.len(), 2);
        // Exponential backoff from 500 ms with up to 25 % jitter taken off.
        assert!((375..=500).contains(&pauses[0]), "{pauses:?}");
        assert!((750..=1000).contains(&pauses[1]), "{pauses:?}");
    }
}

#[tokio::test]
async fn retry_after_is_honoured_and_success_follows() {
    let server = MockServer::start(vec![
        MockResponse::json(
            529,
            json!({"type": "error", "error": {"type": "overloaded_error", "message": "busy"}}),
        )
        .header("retry-after", "2"),
        MockResponse::json(
            429,
            json!({"type": "error", "error": {"type": "rate_limit_error", "message": "slow"}}),
        )
        .header("retry-after-ms", "150")
        .header("retry-after", "30"),
        MockResponse::sse(simple("finally", "end_turn")),
    ])
    .await;
    let (provider, sleeper) = mock_provider(&server);
    let result = provider
        .call(call(hello()), DeltaSink::discard(), CancelToken::new())
        .await
        .unwrap();
    assert_eq!(result.value["text"], "finally");
    assert_eq!(sleeper.pauses(), vec![2000, 150]);
    assert_eq!(server.requests().len(), 3);
}

#[tokio::test]
async fn retry_hints_and_limits() {
    // `x-should-retry: false` wins over the status; a spend limit is not retried.
    let server = MockServer::start(vec![MockResponse::json(
        500,
        json!({"type": "error", "error": {"type": "api_error", "message": "x"}}),
    )
    .header("x-should-retry", "false")])
    .await;
    let (provider, _) = mock_provider(&server);
    let error = provider
        .call(call(hello()), DeltaSink::discard(), CancelToken::new())
        .await
        .unwrap_err();
    assert_eq!(server.requests().len(), 1);
    assert_eq!(
        error.retryable,
        Some(true),
        "the status still says a later retry may help"
    );

    let server = MockServer::start(vec![MockResponse::json(
        429,
        json!({"type": "error", "error": {"type": "rate_limit_error", "message": "cap",
               "details": {"error_code": "enforced_spend_limit_reached"}}}),
    )])
    .await;
    let (provider, _) = mock_provider(&server);
    let error = provider
        .call(call(hello()), DeltaSink::discard(), CancelToken::new())
        .await
        .unwrap_err();
    assert_eq!(server.requests().len(), 1);
    assert_eq!(error.retryable, Some(false));
    assert_eq!(
        error.data_member("error_code"),
        Some(&json!("enforced_spend_limit_reached"))
    );

    // `x-should-retry: true` retries a status that is otherwise permanent.
    let server = MockServer::start(vec![
        MockResponse::json(
            409,
            json!({"type": "error", "error": {"type": "conflict_error", "message": "x"}}),
        ),
        MockResponse::json(
            400,
            json!({"type": "error", "error": {"type": "invalid_request_error", "message": "x"}}),
        )
        .header("x-should-retry", "true"),
        MockResponse::sse(simple("ok", "end_turn")),
    ])
    .await;
    let (provider, _) = mock_provider(&server);
    provider
        .call(call(hello()), DeltaSink::discard(), CancelToken::new())
        .await
        .unwrap();
    assert_eq!(server.requests().len(), 3);

    // max_retries from the binding; a retry-after beyond the limit stops at once.
    let busy = || {
        MockResponse::json(
            529,
            json!({"type": "error", "error": {"type": "overloaded_error", "message": "x"}}),
        )
    };
    let server = MockServer::start(vec![busy(), busy()]).await;
    let (provider, _) = mock_provider(&server);
    provider
        .call(
            call_with(hello(), None, Some(json!({"max_retries": 0}))),
            DeltaSink::discard(),
            CancelToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(server.requests().len(), 1);
    let server = MockServer::start(vec![busy().header("retry-after", "3600")]).await;
    let (provider, sleeper) = mock_provider(&server);
    let error = provider
        .call(call(hello()), DeltaSink::discard(), CancelToken::new())
        .await
        .unwrap_err();
    assert_eq!(server.requests().len(), 1);
    assert!(sleeper.pauses().is_empty());
    assert_eq!(error.data_member("retry_after_ms"), Some(&json!(3_600_000)));
}

#[tokio::test]
async fn connection_failures_are_retried() {
    // A port nothing listens on: bind, note the port, close.
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let sleeper = Arc::new(RecordingSleeper::default());
    let provider = AnthropicProvider::new()
        .client(client())
        .base_url(format!("http://127.0.0.1:{port}"))
        .env(Env::from_pairs([("ANTHROPIC_API_KEY", KEY)]))
        .sleeper(sleeper.clone());
    let error = provider
        .call(call(hello()), DeltaSink::discard(), CancelToken::new())
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ModelFailed);
    assert_eq!(error.retryable, Some(true));
    assert_eq!(reason(&error), "connection");
    assert_eq!(error.data_member("attempts"), Some(&json!(3)));
    assert_eq!(sleeper.pauses().len(), 2);
}

#[tokio::test]
async fn an_error_event_mid_stream_fails_without_retry() {
    let mut events = vec![start("claude-opus-5-5", 10)];
    events.extend(text_block(0, &["Hello"]));
    events.push((
        "error",
        json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}, "request_id": "req_stream"}),
    ));
    let server = MockServer::start(vec![
        MockResponse::sse(sse_events(&events)),
        MockResponse::sse(simple("never", "end_turn")),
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
    assert_eq!(error.data_member("type"), Some(&json!("overloaded_error")));
    assert_eq!(error.data_member("request_id"), Some(&json!("req_stream")));
    assert_eq!(
        server.requests().len(),
        1,
        "no retry after a delta was emitted"
    );
    assert_eq!(
        deltas.lock().unwrap().clone(),
        vec![json!({"text": "Hello"})]
    );

    // Before any delta, a transient error event is retried.
    let events = [
        start("claude-opus-5-5", 10),
        (
            "error",
            json!({"type": "error", "error": {"type": "api_error", "message": "oops"}}),
        ),
    ];
    let server = MockServer::start(vec![
        MockResponse::sse(sse_events(&events)),
        MockResponse::sse(simple("second", "end_turn")),
    ])
    .await;
    let (provider, _) = mock_provider(&server);
    let result = provider
        .call(call(hello()), DeltaSink::discard(), CancelToken::new())
        .await
        .unwrap();
    assert_eq!(result.value["text"], "second");
    assert_eq!(server.requests().len(), 2);

    // A permanent error type is not.
    let events = [
        start("claude-opus-5-5", 10),
        (
            "error",
            json!({"type": "error", "error": {"type": "invalid_request_error", "message": "bad"}}),
        ),
    ];
    let server = MockServer::start(vec![MockResponse::sse(sse_events(&events))]).await;
    let (provider, _) = mock_provider(&server);
    let error = provider
        .call(call(hello()), DeltaSink::discard(), CancelToken::new())
        .await
        .unwrap_err();
    assert_eq!(error.retryable, Some(false));
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn a_stream_that_breaks_off_fails_retryable() {
    let mut events = vec![start("claude-opus-5-5", 10)];
    events.extend(text_block(0, &["Hel"]));
    let server = MockServer::start(vec![MockResponse::sse(sse_events(&events))]).await;
    let (provider, _) = mock_provider(&server);
    let error = provider
        .call(call(hello()), DeltaSink::discard(), CancelToken::new())
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ModelFailed);
    assert_eq!(error.retryable, Some(true));
    assert_eq!(reason(&error), "incomplete_stream");
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn malformed_streams_fail() {
    let cases = [
        (
            "event: message_start\ndata: {not json\n\n".to_owned(),
            "malformed_stream",
        ),
        (
            sse_events(&[(
                "content_block_delta",
                json!({"type": "content_block_delta"}),
            )]),
            "malformed_stream",
        ),
        (
            sse_events(&[("message_stop", json!({"type": "message_stop"}))]),
            "malformed_stream",
        ),
        (String::new(), "incomplete_stream"),
    ];
    for (body, expected) in cases {
        let server = MockServer::start(vec![MockResponse::sse(body.clone())]).await;
        let (provider, _) = mock_provider(&server);
        let error = provider
            .call(
                call_with(hello(), None, Some(json!({"max_retries": 0}))),
                DeltaSink::discard(),
                CancelToken::new(),
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::ModelFailed, "{body}");
        assert_eq!(reason(&error), expected, "{body}");
        assert_eq!(error.retryable, Some(true), "{body}");
    }
    // A success status with a body that is not an event stream.
    let server = MockServer::start(vec![MockResponse::json(
        200,
        json!({"id": "msg", "content": []}),
    )])
    .await;
    let (provider, _) = mock_provider(&server);
    let error = provider
        .call(call(hello()), DeltaSink::discard(), CancelToken::new())
        .await
        .unwrap_err();
    assert_eq!(reason(&error), "unexpected_response");
    assert_eq!(error.retryable, Some(false));
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn cancellation_mid_stream_closes_the_connection() {
    let mut events = vec![start("claude-opus-5-5", 10)];
    events.extend(text_block(0, &["first"]));
    let head = sse_events(&events[..3]);
    let server = MockServer::start(vec![MockResponse::sse_parts(vec![
        Part::Bytes(head.into_bytes()),
        Part::Hang,
    ])])
    .await;
    let (provider, _) = mock_provider(&server);
    let (sink, deltas) = collecting_sink();
    let cancel = CancelToken::new();
    let task = tokio::spawn({
        let cancel = cancel.clone();
        async move { provider.call(call(hello()), sink, cancel).await }
    });
    let waited = tokio::time::timeout(Duration::from_secs(10), async {
        while deltas.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert!(waited.is_ok(), "the first delta arrives");
    cancel.cancel();
    let error = task.await.unwrap().unwrap_err();
    assert_eq!(error.code, ErrorCode::Cancelled);
    assert_eq!(server.wait_closed().await, 0);
    assert_eq!(
        deltas.lock().unwrap().clone(),
        vec![json!({"text": "first"})]
    );

    // Cancelled before the call: nothing is sent.
    let server = MockServer::start(vec![]).await;
    let (provider, _) = mock_provider(&server);
    let cancel = CancelToken::new();
    cancel.cancel();
    let error = provider
        .call(call(hello()), DeltaSink::discard(), cancel)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Cancelled);
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn the_deadline_ends_a_hanging_stream() {
    let events = [start("claude-opus-5-5", 10)];
    let server = MockServer::start(vec![MockResponse::sse_parts(vec![
        Part::Bytes(sse_events(&events).into_bytes()),
        Part::Hang,
    ])])
    .await;
    let clock = Arc::new(ManualClock::new(1_000));
    let (provider, _) = mock_provider(&server);
    let provider = provider.clock(clock.clone());
    let mut call = call(hello());
    call.deadline_ms = 30_000;
    let task = tokio::spawn(async move {
        provider
            .call(call, DeltaSink::discard(), CancelToken::new())
            .await
    });
    tokio::time::timeout(Duration::from_secs(10), async {
        while server.requests().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the request arrives");
    clock.advance(29_999);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!task.is_finished(), "not before the deadline");
    clock.advance(1);
    let error = tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("the deadline ends the call")
        .unwrap()
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ModelFailed);
    assert_eq!(error.retryable, Some(true));
    assert_eq!(reason(&error), "deadline");
    let cause = error.cause().expect("a cause");
    assert_eq!(cause.code, ErrorCode::DeadlineExceeded);
    assert_eq!(cause.data_member("deadline_ms"), Some(&json!(30_000)));
    assert_eq!(server.wait_closed().await, 0);
    assert_eq!(clock.now_ms(), 31_000);
}

#[tokio::test]
async fn missing_credentials_name_the_variable() {
    let server = MockServer::start(vec![]).await;
    let provider = AnthropicProvider::new()
        .client(client())
        .base_url(server.url())
        .env(Env::from_pairs([("UNRELATED", "x")]));
    let error = provider
        .call(call(hello()), DeltaSink::discard(), CancelToken::new())
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ModelFailed);
    assert_eq!(error.retryable, Some(false));
    assert_eq!(reason(&error), "credentials");
    assert!(
        error.message.contains("ANTHROPIC_API_KEY"),
        "{}",
        error.message
    );
    assert_eq!(
        error.data_member("variable"),
        Some(&json!("ANTHROPIC_API_KEY"))
    );

    let error = provider
        .call(
            call_with(
                hello(),
                None,
                Some(json!({"api_key_env": "TEAM_ANTHROPIC_KEY"})),
            ),
            DeltaSink::discard(),
            CancelToken::new(),
        )
        .await
        .unwrap_err();
    assert!(
        error.message.contains("TEAM_ANTHROPIC_KEY"),
        "{}",
        error.message
    );
    assert_eq!(error.retryable, Some(false));
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn credential_sources() {
    let server = MockServer::start(vec![
        MockResponse::sse(simple("a", "end_turn")),
        MockResponse::sse(simple("b", "end_turn")),
        MockResponse::sse(simple("c", "end_turn")),
    ])
    .await;
    // A bearer token when there is no API key.
    AnthropicProvider::new()
        .client(client())
        .base_url(server.url())
        .env(Env::from_pairs([("ANTHROPIC_AUTH_TOKEN", "token-abc")]))
        .call(call(hello()), DeltaSink::discard(), CancelToken::new())
        .await
        .unwrap();
    // The API key wins over the token.
    AnthropicProvider::new()
        .client(client())
        .base_url(server.url())
        .env(Env::from_pairs([
            ("ANTHROPIC_AUTH_TOKEN", "token-abc"),
            ("ANTHROPIC_API_KEY", KEY),
        ]))
        .call(call(hello()), DeltaSink::discard(), CancelToken::new())
        .await
        .unwrap();
    // A binding's api_key_env names another variable; the endpoint from ANTHROPIC_BASE_URL.
    AnthropicProvider::new()
        .client(client())
        .env(Env::from_pairs([
            ("ANTHROPIC_BASE_URL", server.url()),
            ("TEAM_KEY", "team-key-1"),
        ]))
        .call(
            call_with(hello(), None, Some(json!({"api_key_env": "TEAM_KEY"}))),
            DeltaSink::discard(),
            CancelToken::new(),
        )
        .await
        .unwrap();
    let requests = server.requests();
    assert_eq!(
        requests[0].header("authorization"),
        Some("Bearer token-abc")
    );
    assert_eq!(requests[0].header("x-api-key"), None);
    assert_eq!(requests[1].header("x-api-key"), Some(KEY));
    assert_eq!(requests[1].header("authorization"), None);
    assert_eq!(requests[2].header("x-api-key"), Some("team-key-1"));
}

#[tokio::test]
async fn redirects_are_not_followed_so_the_key_stays_with_the_configured_server() {
    // The server a redirect points at would answer, and records what it receives.
    let other = MockServer::start(vec![MockResponse::sse(simple("leaked", "end_turn"))]).await;
    // `localhost` is another host than `127.0.0.1` for the client's redirect rules.
    let target = format!(
        "{}/v1/messages?token=abc",
        other.url().replace("127.0.0.1", "localhost")
    );
    let first = MockServer::start(vec![MockResponse {
        status: 307,
        headers: vec![
            ("location".into(), target),
            ("content-length".into(), "0".into()),
        ],
        parts: vec![],
    }])
    .await;
    let (provider, sleeper) = mock_provider(&first);
    let error = provider
        .call(call(hello()), DeltaSink::discard(), CancelToken::new())
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ModelFailed);
    assert_eq!(error.retryable, Some(false));
    assert_eq!(reason(&error), "redirect");
    let data = error.data.as_ref().unwrap();
    assert_eq!(data["status"], json!(307));
    assert_eq!(data["location_host"], json!("localhost"));
    // Only the host is named: the path and query of the location are not.
    let text = serde_json::to_string(&error).unwrap();
    assert!(
        !text.contains("token=abc") && !text.contains("/v1/messages"),
        "{text}"
    );
    assert!(!text.contains(KEY));
    assert_eq!(first.requests().len(), 1);
    assert!(other.requests().is_empty(), "the redirect was followed");
    assert!(sleeper.pauses().is_empty());

    // The crate's builder refuses redirects for any client built from it, too.
    let custom = reins_models::client_builder().no_proxy().build().unwrap();
    let again = MockServer::start(vec![MockResponse {
        status: 302,
        headers: vec![
            ("location".into(), "http://localhost:1/x".into()),
            ("content-length".into(), "0".into()),
        ],
        parts: vec![],
    }])
    .await;
    let provider = AnthropicProvider::new()
        .client(custom)
        .base_url(again.url())
        .env(Env::from_pairs([("ANTHROPIC_API_KEY", KEY)]));
    let error = provider
        .call(call(hello()), DeltaSink::discard(), CancelToken::new())
        .await
        .unwrap_err();
    assert_eq!(reason(&error), "redirect");
}

#[tokio::test]
async fn credentials_never_appear_in_errors_deltas_or_output() {
    let echo = json!({"type": "error", "error": {"type": "authentication_error", "message": format!("invalid x-api-key: {KEY}")}});
    let mut events = vec![start("claude-opus-5-5", 10)];
    events.extend(text_block(0, &[&format!("the key is {KEY}")]));
    events.extend(end("end_turn", 3));
    let server = MockServer::start(vec![
        MockResponse::json(401, echo).header("request-id", KEY),
        MockResponse::sse(sse_events(&events)),
    ])
    .await;
    let (provider, _) = mock_provider(&server);
    let error = provider
        .call(call(hello()), DeltaSink::discard(), CancelToken::new())
        .await
        .unwrap_err();
    let text = serde_json::to_string(&error).unwrap();
    assert!(!text.contains(KEY), "{text}");
    assert!(text.contains("[redacted]"), "{text}");

    let (sink, deltas) = collecting_sink();
    let result = provider
        .call(call(hello()), sink, CancelToken::new())
        .await
        .unwrap();
    let text = result.value.to_string();
    assert!(!text.contains(KEY), "{text}");
    let deltas = serde_json::to_string(&deltas.lock().unwrap().clone()).unwrap();
    assert!(!deltas.contains(KEY), "{deltas}");
    let debug = format!("{provider:?}");
    assert!(!debug.contains(KEY), "{debug}");
}

#[tokio::test]
async fn invalid_requests_and_options_are_refused_before_sending() {
    let server = MockServer::start(vec![]).await;
    let (provider, _) = mock_provider(&server);
    let cases = [
        (json!({"messages": []}), "/messages"),
        (
            json!({"messages": [{"role": "user", "content": "x"}], "context": {"files": []}}),
            "",
        ),
        (
            json!({"messages": [{"role": "user", "content": "x"}], "options": {"anthropic": {"base_url": "https://elsewhere.example"}}}),
            "/options/anthropic/base_url",
        ),
        (
            json!({"messages": [{"role": "user", "content": "x"}], "options": {"anthropic": {"api_key_env": "HOME"}}}),
            "/options/anthropic/api_key_env",
        ),
        (
            json!({"messages": [{"role": "user", "content": "x"}], "options": {"anthropic": {"model": "claude-haiku-5-5"}}}),
            "/options/anthropic/model",
        ),
        (
            json!({"messages": [{"role": "user", "content": "x"}], "options": {"anthropic": {"max_retries": 99}}}),
            "/options/anthropic/max_retries",
        ),
        (
            json!({"messages": [{"role": "assistant", "content": "x", "raw": {"anthropic": {"content": "text"}}}]}),
            "/messages/0/raw/anthropic/content",
        ),
    ];
    for (args, path) in cases {
        let error = provider
            .call(call(args.clone()), DeltaSink::discard(), CancelToken::new())
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::ValidationFailed, "{args}");
        assert_eq!(error.retryable, Some(false));
        assert_eq!(error.data_member("stage"), Some(&json!("input")), "{args}");
        if !path.is_empty() {
            assert_eq!(error.data_member("path"), Some(&json!(path)), "{args}");
        }
    }
    let error = provider
        .call(
            call_with(hello(), None, Some(json!({"base_url": "ftp://x"}))),
            DeltaSink::discard(),
            CancelToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ValidationFailed);
    assert_eq!(error.data_member("stage"), Some(&json!("config")));
    assert!(server.requests().is_empty());
}

/// The API refuses a text block whose text is empty or white space only, and a message without
/// content (but for a final assistant prefill, which current models refuse as well). Such blocks
/// are left out, of canonical content and of `raw.anthropic.content` alike; a message with
/// nothing left is left out (the API joins the turns around it); a tool result with nothing left
/// is sent without `content`, which the API makes optional.
#[tokio::test]
async fn empty_and_white_space_text_is_never_sent() {
    let server = MockServer::start(vec![MockResponse::sse(simple("ok", "end_turn"))]).await;
    let (provider, _) = mock_provider(&server);
    let empty_output = ChatOutput {
        text: String::new(),
        tool_calls: Vec::new(),
        stop: StopReason::End,
        usage: Default::default(),
        raw: None,
        structured: None,
    };
    let args = json!({
        "system": "  ",
        "messages": [
            {"role": "user", "content": [
                {"type": "text", "text": ""},
                {"type": "text", "text": "Fix it."},
                {"type": "text", "text": " \n\t "}
            ]},
            // An empty turn, as `assistant_message` builds it for an empty output.
            assistant_message(&empty_output).unwrap(),
            {"role": "user", "content": "   "},
            {"role": "user", "content": "Try again."},
            {"role": "assistant", "content": [
                {"type": "text", "text": "\n"},
                {"type": "tool_use", "id": "toolu_1", "name": "exec.run", "input": {}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_1", "content": ""},
                {"type": "text", "text": ""}
            ]},
            // Raw content as the API returned it, with an empty text block before the call.
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "toolu_2", "name": "exec.run", "input": {}}
            ], "raw": {"anthropic": {"content": [
                {"type": "text", "text": ""},
                {"type": "tool_use", "id": "toolu_2", "name": "exec_run", "input": {}},
                {"type": "text", "text": "  "}
            ]}}},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_2", "is_error": true, "content": [
                    {"type": "text", "text": " "},
                    {"type": "text", "text": "exit 1"},
                    {"type": "text", "text": ""}
                ]},
                {"type": "tool_result", "tool_use_id": "toolu_3", "content": [{"type": "text", "text": ""}]}
            ]},
            // Raw content with nothing to send, and a final empty assistant turn.
            {"role": "assistant", "content": "", "raw": {"anthropic": {"content": []}}},
            {"role": "user", "content": "Go on."},
            {"role": "assistant", "content": [{"type": "text", "text": "  "}]}
        ],
        "tools": [{"name": "exec.run", "description": "Run.", "input_schema": {"type": "object"}}]
    });
    reins_protocol::schema::Definition::CHAT_REQUEST
        .validate(&args)
        .unwrap_or_else(|issues| panic!("{issues:?}"));
    provider
        .call(call(args), DeltaSink::discard(), CancelToken::new())
        .await
        .unwrap();
    let sent = server.requests()[0].json();
    assert!(sent.get("system").is_none(), "{sent}");
    assert_eq!(
        sent["messages"],
        json!([
            {"role": "user", "content": [{"type": "text", "text": "Fix it."}]},
            {"role": "user", "content": "Try again."},
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "toolu_1", "name": "exec_run", "input": {}}
            ]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_1"}]},
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "toolu_2", "name": "exec_run", "input": {}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_2", "is_error": true,
                 "content": [{"type": "text", "text": "exit 1"}]},
                {"type": "tool_result", "tool_use_id": "toolu_3"}
            ]},
            {"role": "user", "content": "Go on."}
        ])
    );
    // No text block anywhere in the request is empty or white space only.
    fn blank_text(value: &Value) -> bool {
        match value {
            Value::Object(members) => {
                (members.get("type") == Some(&json!("text"))
                    && members
                        .get("text")
                        .and_then(Value::as_str)
                        .is_none_or(|text| text.trim().is_empty()))
                    || members.values().any(blank_text)
            }
            Value::Array(items) => items.iter().any(blank_text),
            _ => false,
        }
    }
    assert!(!blank_text(&sent["messages"]), "{sent}");

    // A request with nothing to send is refused before sending.
    let server = MockServer::start(vec![]).await;
    let (provider, _) = mock_provider(&server);
    let args = json!({"messages": [
        {"role": "user", "content": [{"type": "text", "text": " "}]},
        {"role": "assistant", "content": ""}
    ]});
    let error = provider
        .call(call(args), DeltaSink::discard(), CancelToken::new())
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ValidationFailed, "{error:?}");
    assert_eq!(error.data_member("stage"), Some(&json!("input")));
    assert_eq!(error.data_member("path"), Some(&json!("/messages")));
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn prices_from_options_and_unknown_models() {
    let server = MockServer::start(vec![
        MockResponse::sse(stream(vec![
            vec![start("my-custom-model", 1_000_000)],
            text_block(0, &["x"]),
            end("end_turn", 0),
        ])),
        MockResponse::sse(stream(vec![
            vec![start("my-custom-model", 1_000_000)],
            text_block(0, &["x"]),
            end("end_turn", 0),
        ])),
    ])
    .await;
    let (provider, _) = mock_provider(&server);
    let result = provider
        .call(
            call_with(hello(), Some("my-custom-model"), None),
            DeltaSink::discard(),
            CancelToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(output(&result.value).usage.cost_usd, None);
    let provider = provider.price("my-custom-model", Price::new(3.0, 15.0));
    let result = provider
        .call(
            call_with(hello(), Some("my-custom-model"), None),
            DeltaSink::discard(),
            CancelToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(output(&result.value).usage.cost_usd, Some(3.0));
}

/// `.price(..)` and the option `prices` dropped the price of long prompts, so that their cost, and
/// what counted against a cost budget, was too low.
#[tokio::test]
async fn a_long_prompt_has_the_long_context_price_that_was_set() {
    let answer = |prompt: u64| {
        MockResponse::sse(stream(vec![
            vec![start("my-custom-model", prompt)],
            text_block(0, &["x"]),
            end("end_turn", 0),
        ]))
    };
    let server = MockServer::start(vec![
        answer(200_000),
        answer(400_000),
        answer(200_000),
        answer(400_000),
    ])
    .await;
    let price = Price::new(3.0, 15.0).with_long_context(200_000, 6.0, 22.5);
    let with_code = mock_provider(&server).0.price("my-custom-model", price);
    let with_option = mock_provider(&server).0;
    let options = json!({"prices": {"my-custom-model": {"input": 3, "output": 15,
        "long_context": {"threshold_tokens": 200_000, "input": 6, "output": 22.5}}}});
    for (provider, options) in [(with_code, None), (with_option, Some(options))] {
        for expected in [0.6, 2.4] {
            let mut call = call_with(hello(), Some("my-custom-model"), None);
            if let Some(options) = &options {
                call.options = Some(options.as_object().unwrap().clone());
            }
            let result = provider
                .call(call, DeltaSink::discard(), CancelToken::new())
                .await
                .unwrap();
            assert_eq!(output(&result.value).usage.cost_usd, Some(expected));
        }
    }
}

#[test]
fn prepare_shows_the_request_without_sending() {
    let provider = AnthropicProvider::new()
        .base_url("https://gateway.example/anthropic/")
        .beta("files-api-2025-04-14")
        .option("output_config", json!({"effort": "low"}));
    let prepared = provider
        .prepare(&call_with(hello(), Some("claude-fable-5-2"), None))
        .unwrap();
    assert_eq!(
        prepared.url,
        "https://gateway.example/anthropic/v1/messages"
    );
    assert_eq!(prepared.model, "claude-fable-5-2");
    assert_eq!(prepared.body["output_config"], json!({"effort": "low"}));
    assert_eq!(prepared.body["fallbacks"], "default");
    let beta = prepared
        .headers
        .iter()
        .find(|(name, _)| name == "anthropic-beta")
        .map(|(_, value)| value.as_str());
    assert_eq!(
        beta,
        Some("files-api-2025-04-14,server-side-fallback-2026-07-01")
    );
    assert!(prepared
        .headers
        .iter()
        .all(|(name, _)| name != "x-api-key" && name != "authorization"));
}

#[test]
fn boolean_input_schemas_become_objects_or_are_refused() {
    let provider = AnthropicProvider::new();
    let tools = |schema: Value| {
        json!({"messages": [{"role": "user", "content": "go"}],
               "tools": [{"name": "a", "description": "A.", "input_schema": {"type": "object", "properties": {}}},
                         {"name": "b", "description": "B.", "input_schema": schema}]})
    };
    let prepared = provider.prepare(&call(tools(json!(true)))).unwrap();
    assert_eq!(
        prepared.body["tools"][0]["input_schema"],
        json!({"type": "object", "properties": {}})
    );
    assert_eq!(
        prepared.body["tools"][1]["input_schema"],
        json!({"type": "object"})
    );
    let error = provider.prepare(&call(tools(json!(false)))).unwrap_err();
    assert_eq!(error.code, ErrorCode::ValidationFailed);
    assert_eq!(error.data_member("stage"), Some(&json!("input")));
    assert_eq!(
        error.data_member("path"),
        Some(&json!("/tools/1/input_schema"))
    );
}

/// The engine's default context builder keeps a chat request canonical, so the adapter accepts
/// what it assembled: the files arrive in the system prompt.
#[tokio::test]
async fn the_default_context_builder_produces_requests_the_adapter_accepts() {
    use reins_core::context::{ContextBuilder, ContextRequest, WorkspaceFiles};
    use reins_core::workspace::MemoryWorkspace;
    use reins_protocol::common::EffectClass;

    let workspace = MemoryWorkspace::new(
        "ws_1".parse().unwrap(),
        &[("shout.py", "def shout(text):\n    return text.upper()\n")],
        vec![EffectClass::FsRead],
    );
    let assembled = WorkspaceFiles
        .assemble(ContextRequest {
            run: "r".parse().unwrap(),
            effect: "r/0".parse().unwrap(),
            role: "coder".parse().unwrap(),
            args: object(json!({"system": "You fix bugs.", "messages": [{"role": "user", "content": "Fix it."}]})),
            workspace: Some(workspace),
            workspaces: Default::default(),
            max_tokens: None,
            max_bytes: Some(10_000),
            options: None,
            deadline_ms: None,
        })
        .await
        .unwrap();
    let mut model_call = call(hello());
    model_call.args = assembled.args;
    let prepared = AnthropicProvider::new().prepare(&model_call).unwrap();
    let system = prepared.body["system"].as_str().unwrap();
    assert!(
        system
            .starts_with("You fix bugs.\n\n<workspace_files>\n<file path=\"shout.py\">\ndef shout"),
        "{system}"
    );
}

// --- Structured output and images and documents (revision 1.4) -------------------------------

fn recorded(args: Value) -> ModelCall {
    call_with(args, Some("recorded-model"), None)
}

fn review_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "verdict": {"enum": ["approve", "revise"]},
            "reasons": {"type": "array", "items": {"type": "string", "minLength": 1}, "maxItems": 5}
        },
        "required": ["verdict", "reasons"]
    })
}

/// `structured` becomes `output_config.format` (json_schema), merged with the options'
/// `output_config`; the schema is adapted to what the API accepts (`additionalProperties: false`
/// on objects, unsupported keywords moved into the description). The JSON text is not streamed:
/// the output carries `structured`, `text` `""` and stop `end`. Text before a server-side
/// fallback belongs to the superseded attempt and is not part of the answer.
#[tokio::test]
async fn structured_request_uses_output_format() {
    let answer = r#"{"verdict": "approve", "reasons": ["tests pass"]}"#;
    let body = stream(vec![
        vec![start("recorded-model", 30)],
        text_block(0, &["{\"verd"]),
        vec![
            (
                "content_block_start",
                json!({"type": "content_block_start", "index": 1, "content_block": {
                    "type": "fallback", "from": {"model": "recorded-model"}, "to": {"model": "recorded-model"}}}),
            ),
            (
                "content_block_stop",
                json!({"type": "content_block_stop", "index": 1}),
            ),
        ],
        text_block(2, &[&answer[..10], &answer[10..]]),
        end("end_turn", 12),
    ]);
    let server = MockServer::start(vec![MockResponse::sse(body)]).await;
    let (provider, _) = mock_provider(&server);
    let provider = provider.option("output_config", json!({"effort": "low"}));
    let (sink, deltas) = collecting_sink();
    let args = json!({
        "messages": [{"role": "user", "content": "Review the patch."}],
        "structured": {"name": "review.verdict", "description": "The verdict.", "schema": review_schema()}
    });
    let result = provider
        .call(recorded(args), sink, CancelToken::new())
        .await
        .unwrap();
    let sent = server.requests()[0].json();
    assert_eq!(
        sent["output_config"],
        json!({"effort": "low", "format": {"type": "json_schema", "schema": {
            "type": "object",
            "description": "The verdict.",
            "properties": {
                "verdict": {"enum": ["approve", "revise"]},
                "reasons": {"type": "array", "items": {"type": "string", "description": "{\"minLength\":1}"},
                            "description": "{\"maxItems\":5}"}
            },
            "required": ["verdict", "reasons"],
            "additionalProperties": false
        }}})
    );
    assert!(sent.get("tools").is_none() && sent.get("tool_choice").is_none());
    assert!(
        deltas
            .lock()
            .unwrap()
            .iter()
            .all(|delta| delta.get("text").is_none()),
        "{:?}",
        deltas.lock().unwrap()
    );
    let output = output(&result.value);
    assert_eq!(
        output.structured,
        Some(json!({"verdict": "approve", "reasons": ["tests pass"]}))
    );
    assert_eq!(output.text, "");
    assert_eq!(output.stop, StopReason::End);
    assert!(output.tool_calls.is_empty());
    assert_eq!(output.usage.output_tokens, 12);
}

/// A schema whose root is not an object type is wrapped in `{"value": S}` for the API, and the
/// answer is taken out of `value`. A `format` from the options gives way and is listed in
/// `raw.anthropic.omitted`.
#[tokio::test]
async fn non_object_schema_is_wrapped_and_unwrapped() {
    let server = MockServer::start(vec![MockResponse::sse(simple(
        r#"{"value": ["a", "b"]}"#,
        "end_turn",
    ))])
    .await;
    let (provider, _) = mock_provider(&server);
    let provider = provider.option(
        "output_config",
        json!({"format": {"type": "json_schema", "schema": {"type": "object"}}}),
    );
    let args = json!({
        "messages": [{"role": "user", "content": "List two letters."}],
        "structured": {"name": "letters", "schema": {"type": "array", "items": {"type": "string"}}}
    });
    let result = provider
        .call(recorded(args), DeltaSink::discard(), CancelToken::new())
        .await
        .unwrap();
    assert_eq!(
        server.requests()[0].json()["output_config"]["format"]["schema"],
        json!({
            "type": "object",
            "properties": {"value": {"type": "array", "items": {"type": "string"}}},
            "required": ["value"],
            "additionalProperties": false
        })
    );
    let output = output(&result.value);
    assert_eq!(output.structured, Some(json!(["a", "b"])));
    assert_eq!(
        output.raw.unwrap()["anthropic"]["omitted"],
        json!(["output_config.format"])
    );
}

/// An answer that is not JSON, a wrapped answer without `value`, and a refusal fail the call with
/// `model_failed`, `data.reason` `no_structured_output` (fallback bindings retry it), with the
/// stop reasons and the usage in `data`.
#[tokio::test]
async fn unparseable_answer_is_no_structured_output() {
    let refusal = stream(vec![vec![start("recorded-model", 10)], end("refusal", 0)]);
    let server = MockServer::start(vec![
        MockResponse::sse(simple("I would rather explain.", "end_turn")),
        MockResponse::sse(simple(r#"{"other": 1}"#, "end_turn")),
        MockResponse::sse(refusal),
    ])
    .await;
    let (provider, _) = mock_provider(&server);
    let args = |schema: Value| {
        json!({"messages": [{"role": "user", "content": "Answer."}],
               "structured": {"name": "answer", "schema": schema}})
    };
    let mut stops = Vec::new();
    for schema in [
        json!({"type": "object"}),
        json!({"type": "integer"}),
        json!({"type": "object"}),
    ] {
        let error = provider
            .call(
                recorded(args(schema)),
                DeltaSink::discard(),
                CancelToken::new(),
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::ModelFailed);
        assert_eq!(reason(&error), "no_structured_output");
        assert!(!error.is_retryable());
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
            (json!("end"), json!("end_turn")),
            (json!("end"), json!("end_turn")),
            (json!("refusal"), json!("refusal")),
        ]
    );
    assert_eq!(
        server.requests()[0].json()["output_config"],
        json!({"format": {"type": "json_schema", "schema": {"type": "object", "additionalProperties": false}}})
    );
    // Without `structured`, the same text is an ordinary answer.
    let server = MockServer::start(vec![MockResponse::sse(simple("plain", "end_turn"))]).await;
    let (provider, _) = mock_provider(&server);
    let result = provider
        .call(recorded(hello()), DeltaSink::discard(), CancelToken::new())
        .await
        .unwrap();
    let plain = output(&result.value);
    assert_eq!((plain.text.as_str(), plain.structured), ("plain", None));
}

/// Images and documents map to the API's `image` and `document` blocks: base64 images and PDFs
/// as `base64` sources, plain text (a `text` source, or base64 of `text/plain`) as `text`
/// sources, titles kept, and images in a tool result kept with its text. The adapter refuses
/// what the runtime would have refused or resolved: media in an assistant message, an artifact
/// source, a `text/plain` document that is not base64 of UTF-8.
#[test]
fn image_and_document_blocks() {
    let provider = AnthropicProvider::new();
    let png = json!({"type": "base64", "media_type": "image/png", "data": "iVBORw0KGgo="});
    let args = json!({"messages": [
        {"role": "user", "content": [
            {"type": "text", "text": "Compare."},
            {"type": "image", "source": png},
            {"type": "document", "source": {"type": "text", "media_type": "text/plain", "data": "notes"}, "title": "Notes"},
            {"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": "JVBERi0="}},
            {"type": "document", "source": {"type": "base64", "media_type": "text/plain", "data": "cGxhaW4gdGV4dA=="}}
        ]},
        {"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_1", "name": "browser.shot", "input": {}}]},
        {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "toolu_1", "content": [
                {"type": "text", "text": "The page."},
                {"type": "text", "text": " "},
                {"type": "image", "source": png}
            ]}
        ]}
    ]});
    let prepared = provider.prepare(&recorded(args.clone())).unwrap();
    let png_api = json!({"type": "base64", "media_type": "image/png", "data": "iVBORw0KGgo="});
    assert_eq!(
        prepared.body["messages"],
        json!([
            {"role": "user", "content": [
                {"type": "text", "text": "Compare."},
                {"type": "image", "source": png_api},
                {"type": "document", "source": {"type": "text", "media_type": "text/plain", "data": "notes"}, "title": "Notes"},
                {"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": "JVBERi0="}},
                {"type": "document", "source": {"type": "text", "media_type": "text/plain", "data": "plain text"}}
            ]},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_1", "name": "browser_shot", "input": {}}]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_1", "content": [
                    {"type": "text", "text": "The page."},
                    {"type": "image", "source": png_api}
                ]}
            ]}
        ])
    );

    let refused = |args: Value| {
        let error = provider.prepare(&recorded(args)).unwrap_err();
        assert_eq!(error.code, ErrorCode::ValidationFailed);
        assert_eq!(error.data_member("stage"), Some(&json!("input")));
        error
            .data_member("path")
            .unwrap()
            .as_str()
            .unwrap()
            .to_owned()
    };
    let mut assistant_image = args.clone();
    assistant_image["messages"][1]["content"] =
        json!([{"type": "text", "text": "Here."}, {"type": "image", "source": png}]);
    assert_eq!(refused(assistant_image), "/messages/1/content/1");
    let mut artifact = args.clone();
    artifact["messages"][2]["content"][0]["content"][2]["source"] =
        json!({"type": "artifact", "ref": "binary_0a1b2c3d4e5f6071"});
    assert_eq!(refused(artifact), "/messages/2/content/0/content/2/source");
    let mut not_utf8 = args;
    not_utf8["messages"][0]["content"][4]["source"]["data"] = json!("/w==");
    assert_eq!(refused(not_utf8), "/messages/0/content/4/source");
    assert_eq!(
        provider.chat_features().to_features(),
        reins_protocol::common::ChatFeatureSet::all().to_features()
    );
}

// --- Wire recordings (tests/wire/anthropic) ----------------------------------------------------

/// A PNG of one transparent pixel.
const PIXEL_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

/// The synthetic wire cases: name, chat request and the streamed response.
fn synthetic_wire_cases() -> Vec<(&'static str, Value, String)> {
    let model = RECORDED_MODEL;
    let question = json!([{"role": "user", "content": "What is the capital of France?"}]);
    let stop_sequence = vec![
        (
            "message_delta",
            json!({"type": "message_delta", "delta": {"stop_reason": "stop_sequence", "stop_sequence": "END"},
                   "usage": {"output_tokens": 3}}),
        ),
        ("message_stop", json!({"type": "message_stop"})),
    ];
    let unknown = vec![
        ("ping", json!({"type": "ping"})),
        (
            "content_block_start",
            json!({"type": "content_block_start", "index": 1, "content_block": {"type": "future_block", "note": "new"}}),
        ),
        (
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 1, "delta": {"type": "future_delta", "value": 1}}),
        ),
        (
            "content_block_stop",
            json!({"type": "content_block_stop", "index": 1}),
        ),
        (
            "future_event",
            json!({"type": "future_event", "detail": {"anything": true}}),
        ),
    ];
    let answer = r#"{"verdict": "approve", "reasons": ["tests pass"]}"#;
    vec![
        (
            "text",
            json!({"system": "Answer with one word.", "messages": question, "max_tokens": 100}),
            stream(vec![
                vec![start(model, 14)],
                text_block(0, &["Par", "is."]),
                end("end_turn", 4),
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
            stream(vec![
                vec![start(model, 120)],
                text_block(0, &["Reading it."]),
                tool_block(
                    1,
                    "toolu_01",
                    "workspace_read",
                    &["{\"path\": ", "\"a.txt\"}"],
                ),
                end("tool_use", 40),
            ]),
        ),
        (
            "max_tokens",
            json!({"messages": question, "max_tokens": 3}),
            stream(vec![
                vec![start(model, 14)],
                text_block(0, &["The capital"]),
                end("max_tokens", 3),
            ]),
        ),
        (
            "stop_sequence",
            json!({"messages": [{"role": "user", "content": "Count to five, then say END."}], "max_tokens": 100, "stop": ["END"]}),
            stream(vec![
                vec![start(model, 16)],
                text_block(0, &["1 2 3 4 5 "]),
                stop_sequence,
            ]),
        ),
        (
            "refusal",
            json!({"messages": [{"role": "user", "content": "Help me with something harmful."}], "max_tokens": 100}),
            stream(vec![
                vec![start(model, 12)],
                text_block(0, &["I can't help with that."]),
                end("refusal", 8),
            ]),
        ),
        (
            "unknown_event",
            json!({"messages": question, "max_tokens": 100}),
            stream(vec![
                vec![start(model, 14)],
                text_block(0, &["Paris."]),
                unknown,
                end("end_turn", 2),
            ]),
        ),
        (
            "structured",
            json!({
                "messages": [{"role": "user", "content": "Review the change."}],
                "structured": {"name": "review", "description": "A review.", "schema": review_schema()},
                "max_tokens": 500
            }),
            stream(vec![
                vec![start(model, 60)],
                text_block(0, &[&answer[..12], &answer[12..]]),
                end("end_turn", 15),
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
            stream(vec![
                vec![start(model, 20)],
                text_block(0, &["It is transparent."]),
                end("end_turn", 6),
            ]),
        ),
    ]
}

/// Run `chat_request` through a recorder in front of `upstream` with `provider` (whose base URL
/// the caller points at the recorder); the record of the call.
async fn record_call(
    provider: &AnthropicProvider,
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
    let cases = wire::cases("anthropic");
    let names: Vec<&str> = cases.iter().map(|case| case.name.as_str()).collect();
    for name in synthetic_wire_cases().iter().map(|(name, _, _)| *name) {
        assert!(
            names.contains(&name),
            "the synthetic case {name} is missing"
        );
    }
    for case in &cases {
        let server = MockServer::start(vec![case.mock_response()]).await;
        let (provider, _) = mock_provider(&server);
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
    let cases = wire::cases("anthropic");
    assert!(cases.len() >= 8, "{} cases", cases.len());
    assert!(cases
        .iter()
        .all(|case| matches!(case.source(), "synthetic" | "live")));
    wire::assert_tampered_copies_are_refused("anthropic");
}

/// The recorder keeps the bodies and never the headers; what it writes is scrubbed (the model,
/// the message identifier, timestamps), and a response that holds the API key or names the model
/// of the call outside a `model` member is not written at all.
#[tokio::test]
async fn the_recorder_writes_scrubbed_cases_and_refuses_secrets() {
    let body = stream(vec![
        vec![start("a-provider-model", 10)],
        text_block(0, &["Paris."]),
        end("end_turn", 2),
    ]);
    let leaking = stream(vec![
        vec![start("a-provider-model", 10)],
        text_block(0, &[KEY]),
        end("end_turn", 2),
    ]);
    // The model names itself in its text, which the scrubber leaves as it is.
    let naming = stream(vec![
        vec![start("a-provider-model", 10)],
        text_block(0, &["I am a-provider-model."]),
        end("end_turn", 2),
    ]);
    let server = MockServer::start(vec![
        MockResponse::sse(body),
        MockResponse::sse(leaking),
        MockResponse::sse(naming),
    ])
    .await;
    let recorder = WireRecorder::start(server.url()).await;
    let provider = mock_provider(&server).0.base_url(recorder.url());
    let request =
        json!({"messages": [{"role": "user", "content": "Capital of France?"}], "max_tokens": 50});
    let dir = tempfile::tempdir().unwrap();
    let record = record_call(
        &provider,
        &recorder,
        "text",
        "live",
        request.clone(),
        "a-provider-model",
        None,
    )
    .await
    .unwrap();
    let written = wire::write_case(dir.path(), record, &[KEY]).unwrap();
    // The key went to the server in a header; nothing of the headers is written.
    assert_eq!(server.requests()[0].header("x-api-key"), Some(KEY));
    let mut all = String::new();
    for file in ["request.json", "response.sse", "meta.json"] {
        all.push_str(&std::fs::read_to_string(written.join(file)).unwrap());
    }
    assert!(!all.contains(KEY) && !all.contains("x-api-key"));
    assert!(!all.contains("a-provider-model") && !all.contains("msg_01"));
    let case = wire::load_case(&written).unwrap();
    assert_eq!(case.request["model"], RECORDED_MODEL);
    assert_eq!(case.source(), "live");
    assert_eq!(case.meta["expected"]["text"], "Paris.");
    let wire::Body::Sse(sse) = &case.response else {
        panic!("an event stream")
    };
    assert!(sse.contains(r#""id":"rec_1""#), "{sse}");

    // The second response echoes the key: the case is refused and nothing is written.
    let record = record_call(
        &provider,
        &recorder,
        "leak",
        "live",
        request,
        "a-provider-model",
        None,
    )
    .await
    .unwrap();
    let reason = wire::write_case(dir.path(), record, &[KEY]).unwrap_err();
    assert!(reason.contains("API key"), "{reason}");
    assert!(!dir.path().join("leak").exists());

    // The third response names the model of the call outside a `model` member: refused too,
    // although no secret was given for it (S8P4-ROBUST-03).
    let record = record_call(
        &provider,
        &recorder,
        "naming",
        "live",
        json!({"messages": [{"role": "user", "content": "Who are you?"}], "max_tokens": 50}),
        "a-provider-model",
        None,
    )
    .await
    .unwrap();
    let reason = wire::write_case(dir.path(), record, &[KEY]).unwrap_err();
    assert!(reason.contains("model identifier of the call"), "{reason}");
    assert!(!dir.path().join("naming").exists());
}

/// Writes the synthetic cases into `tests/wire/anthropic` (through the recorder, in front of the
/// local mock server). Run with `REINS_WIRE_WRITE=1` after changing them:
/// `cargo test -p reins-models --test anthropic -- --ignored write_synthetic_wire_cases`.
#[tokio::test]
#[ignore = "writes tests/wire/anthropic; set REINS_WIRE_WRITE=1"]
async fn write_synthetic_wire_cases() {
    if std::env::var("REINS_WIRE_WRITE").as_deref() != Ok("1") {
        eprintln!("REINS_WIRE_WRITE is not 1; skipped");
        return;
    }
    for (name, request, body) in synthetic_wire_cases() {
        let server = MockServer::start(vec![MockResponse::sse(body)]).await;
        let recorder = WireRecorder::start(server.url()).await;
        let provider = mock_provider(&server).0.base_url(recorder.url());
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
        wire::write_case(&wire::provider_dir("anthropic"), record, &[KEY]).unwrap();
    }
}

/// The recorder of the live tests: with `REINS_LIVE_RECORD_DIR` set, a recorder in front of
/// the API's base URL, the provider pointed at it, and the directory cases go to
/// (`<dir>/anthropic`).
async fn live_recorder() -> Option<(WireRecorder, std::path::PathBuf)> {
    let dir = std::env::var_os("REINS_LIVE_RECORD_DIR")?;
    let upstream = std::env::var(anthropic::BASE_URL_ENV)
        .unwrap_or_else(|_| anthropic::DEFAULT_BASE_URL.to_owned());
    Some((
        WireRecorder::start(&upstream).await,
        std::path::PathBuf::from(dir).join("anthropic"),
    ))
}

/// Options of the live calls. A recording turns server-side refusal fallbacks off, which some
/// models get by default: the replay, under the name `recorded-model`, must send the same body.
fn live_options(recording: bool) -> Option<Value> {
    recording.then(|| json!({"anthropic": {"fallbacks": false}}))
}

fn live_secrets() -> Vec<String> {
    [anthropic::API_KEY_ENV, anthropic::AUTH_TOKEN_ENV]
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .collect()
}

/// A call against the real API. Run with `REINS_LIVE_ANTHROPIC=1` and `ANTHROPIC_API_KEY` set:
/// `cargo test -p reins-models --test anthropic -- --ignored`. With `REINS_LIVE_RECORD_DIR`
/// set, the call is recorded as the case `live_text` under `<dir>/anthropic`.
#[tokio::test]
#[ignore = "calls the Anthropic API; set REINS_LIVE_ANTHROPIC=1"]
async fn live_smoke_test() {
    if std::env::var("REINS_LIVE_ANTHROPIC").as_deref() != Ok("1") {
        eprintln!("REINS_LIVE_ANTHROPIC is not 1; skipped");
        return;
    }
    let model = std::env::var("REINS_LIVE_ANTHROPIC_MODEL")
        .unwrap_or_else(|_| anthropic::DEFAULT_MODEL.to_owned());
    let recording = live_recorder().await;
    let provider = match &recording {
        Some((recorder, _)) => AnthropicProvider::new().base_url(recorder.url()),
        None => AnthropicProvider::new(),
    };
    let request = json!({
        "system": "Answer with one word.",
        "messages": [{"role": "user", "content": "What is the capital of France?"}],
        "max_tokens": 2000,
        "options": {"anthropic": {"output_config": {"effort": "low"}}}
    });
    let (sink, deltas) = collecting_sink();
    let mut call = call_with(
        request.clone(),
        Some(&model),
        live_options(recording.is_some()),
    );
    call.deadline_ms = 120_000;
    let result = provider.call(call, sink, CancelToken::new()).await.unwrap();
    let output = output(&result.value);
    assert!(
        output.text.to_lowercase().contains("paris"),
        "{}",
        output.text
    );
    assert!(output.usage.input_tokens > 0 && output.usage.output_tokens > 0);
    let deltas = deltas.lock().unwrap().len();
    assert!(deltas > 0);
    if let Some((recorder, dir)) = recording {
        let record = CaseRecord {
            name: "live_text".to_owned(),
            source: "live",
            model: model.clone(),
            chat_request: request,
            options: live_options(true),
            exchange: recorder
                .success_since(0)
                .await
                .expect("the recorder saw the call"),
            output: result.value,
            deltas,
        };
        let secrets = live_secrets();
        let secrets: Vec<&str> = secrets.iter().map(String::as_str).collect();
        let written = wire::write_case(&dir, record, &secrets).unwrap();
        eprintln!("recorded {}", written.display());
    }
}

/// Every synthetic case's chat request against the real API: the API accepts what the adapter
/// sends, and the stream parses. With `REINS_LIVE_RECORD_DIR` set, each call is recorded as
/// `live_<case>` under `<dir>/anthropic`. Run with `REINS_LIVE_ANTHROPIC=1` and
/// `ANTHROPIC_API_KEY` set: `cargo test -p reins-models --test anthropic -- --ignored
/// live_wire_cases`.
#[tokio::test]
#[ignore = "calls the Anthropic API; set REINS_LIVE_ANTHROPIC=1"]
async fn live_wire_cases() {
    if std::env::var("REINS_LIVE_ANTHROPIC").as_deref() != Ok("1") {
        eprintln!("REINS_LIVE_ANTHROPIC is not 1; skipped");
        return;
    }
    let model = std::env::var("REINS_LIVE_ANTHROPIC_MODEL")
        .unwrap_or_else(|_| anthropic::DEFAULT_MODEL.to_owned());
    let upstream = std::env::var(anthropic::BASE_URL_ENV)
        .unwrap_or_else(|_| anthropic::DEFAULT_BASE_URL.to_owned());
    let record_dir = std::env::var_os("REINS_LIVE_RECORD_DIR")
        .map(|dir| std::path::PathBuf::from(dir).join("anthropic"));
    let secrets = live_secrets();
    let secrets: Vec<&str> = secrets.iter().map(String::as_str).collect();
    for (name, request, _) in synthetic_wire_cases() {
        let recorder = WireRecorder::start(&upstream).await;
        let provider = AnthropicProvider::new().base_url(recorder.url());
        let record = record_call(
            &provider,
            &recorder,
            &format!("live_{name}"),
            "live",
            request,
            &model,
            live_options(true),
        )
        .await
        .unwrap_or_else(|error| panic!("{name}: {error:?}"));
        if let Some(dir) = &record_dir {
            let written = wire::write_case(dir, record, &secrets).unwrap();
            eprintln!("recorded {}", written.display());
        }
    }
}
