//! Recording and replaying calls; binding roles to providers with the router, its fallbacks and an
//! agent run through it; the chat features that recorders, replays and routers declare.

mod support;

use std::sync::Arc;

use reins_core::agent::{Agent, AgentConfig, Task};
use reins_core::call::{CancelToken, DeltaSink};
use reins_core::model::{ModelCall, ModelProvider, ScriptedProvider, ScriptedResponse};
use reins_core::reference::OnePass;
use reins_models::anthropic::AnthropicProvider;
use reins_models::record::{
    call_key, Recording, RecordingProvider, ReplayProvider, FORMAT_VERSION,
};
use reins_models::router::{Binding, Router, Target};
use reins_models::Env;
use reins_protocol::common::RunStatus;
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::{json, Map, Value};
use support::{client, collecting_sink, sse_events, MockResponse, MockServer};

fn object(value: Value) -> Map<String, Value> {
    value.as_object().expect("an object").clone()
}

fn call(role: &str, provider: &str, args: Value) -> ModelCall {
    ModelCall {
        call: "call_1".parse().unwrap(),
        effect: "r/0".parse().unwrap(),
        run: "r".parse().unwrap(),
        role: role.parse().unwrap(),
        provider: provider.parse().unwrap(),
        model: Some("claude-opus-5-5".into()),
        args: object(args),
        options: None,
        deadline_ms: 60_000,
        attempt: 1,
    }
}

fn reply(text: &str) -> String {
    let start = json!({"type": "message_start", "message": {"id": "msg_r", "model": "claude-opus-5-5", "content": [],
        "usage": {"input_tokens": 10, "output_tokens": 1}}});
    sse_events(&[
        ("message_start", start),
        (
            "content_block_start",
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        ),
        (
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
        ),
        (
            "content_block_stop",
            json!({"type": "content_block_stop", "index": 0}),
        ),
        (
            "message_delta",
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 4}}),
        ),
        ("message_stop", json!({"type": "message_stop"})),
    ])
}

fn ask(text: &str) -> Value {
    json!({"messages": [{"role": "user", "content": text}]})
}

fn scratch_file(name: &str) -> std::path::PathBuf {
    let path =
        std::env::temp_dir().join(format!("reins-models-{}-{name}.jsonl", std::process::id()));
    let _ = std::fs::remove_file(&path);
    path
}

#[tokio::test]
async fn record_then_replay_without_network() {
    let server = MockServer::start(vec![
        MockResponse::sse(reply("first answer")),
        MockResponse::json(
            400,
            json!({"type": "error", "error": {"type": "invalid_request_error", "message": "bad"}}),
        ),
        MockResponse::sse(reply("second answer")),
    ])
    .await;
    let live = AnthropicProvider::new()
        .client(client())
        .base_url(server.url())
        .env(Env::from_pairs([(
            "ANTHROPIC_API_KEY",
            "sk-recorded-key-not-real",
        )]));
    let path = scratch_file("record");
    let recorder = RecordingProvider::to_file(Arc::new(live), &path).unwrap();

    let (sink, live_deltas) = collecting_sink();
    let first = recorder
        .call(
            call("coder", "anthropic", ask("one")),
            sink,
            CancelToken::new(),
        )
        .await
        .unwrap();
    let failed = recorder
        .call(
            call("coder", "anthropic", ask("two")),
            DeltaSink::discard(),
            CancelToken::new(),
        )
        .await
        .unwrap_err();
    let again = recorder
        .call(
            call("coder", "anthropic", ask("one")),
            DeltaSink::discard(),
            CancelToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(again.value["text"], "second answer");
    // A cancelled call is not recorded.
    let cancel = CancelToken::new();
    cancel.cancel();
    recorder
        .call(
            call("coder", "anthropic", ask("three")),
            DeltaSink::discard(),
            cancel,
        )
        .await
        .unwrap_err();
    assert_eq!(recorder.recordings().len(), 3);

    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    assert_eq!(text, recorder.to_jsonl());
    assert_eq!(text.lines().count(), 3);
    assert!(!text.contains("sk-recorded-key-not-real"));
    let line: Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    assert_eq!(line["v"], FORMAT_VERSION);
    assert_eq!(line["role"], "coder");
    assert_eq!(line["provider"], "anthropic");
    assert_eq!(line["deltas"], json!([{"text": "first answer"}]));
    assert_eq!(
        line["key"],
        call_key(&call("coder", "anthropic", ask("one")))
    );
    drop(server);

    // Replay: no server, the same deltas and outcomes, matched by key.
    let replay = ReplayProvider::from_jsonl(&text).unwrap();
    let (sink, replayed_deltas) = collecting_sink();
    let replayed = replay
        .call(
            call("coder", "anthropic", ask("one")),
            sink,
            CancelToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(replayed, first);
    assert_eq!(
        replayed_deltas.lock().unwrap().clone(),
        live_deltas.lock().unwrap().clone()
    );
    let replayed_error = replay
        .call(
            call("coder", "anthropic", ask("two")),
            DeltaSink::discard(),
            CancelToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(replayed_error, failed);
    // The same key again: the next recording, then the last one again.
    let second = replay
        .call(
            call("coder", "anthropic", ask("one")),
            DeltaSink::discard(),
            CancelToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(second.value["text"], "second answer");
    let third = replay
        .call(
            call("coder", "anthropic", ask("one")),
            DeltaSink::discard(),
            CancelToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(third.value["text"], "second answer");
    assert_eq!(replay.unused(), 0);
    // An unknown call misses.
    let miss = replay
        .call(
            call("coder", "anthropic", ask("four")),
            DeltaSink::discard(),
            CancelToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(miss.code, ErrorCode::ModelFailed);
    assert_eq!(miss.data_member("reason"), Some(&json!("replay_miss")));
    assert_eq!(miss.retryable, Some(false));

    // Sequential: file order, whatever the call.
    let sequential = recorder.replay().sequential();
    let any = sequential
        .call(
            call("other", "x", ask("anything")),
            DeltaSink::discard(),
            CancelToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(any.value["text"], "first answer");
    assert_eq!(sequential.unused(), 2);
    sequential
        .call(
            call("other", "x", ask("anything")),
            DeltaSink::discard(),
            CancelToken::new(),
        )
        .await
        .unwrap_err();
    sequential
        .call(
            call("other", "x", ask("anything")),
            DeltaSink::discard(),
            CancelToken::new(),
        )
        .await
        .unwrap();
    let done = sequential
        .call(
            call("other", "x", ask("anything")),
            DeltaSink::discard(),
            CancelToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(done.data_member("reason"), Some(&json!("replay_miss")));
}

fn failing(message: &str) -> Arc<dyn ModelProvider> {
    Arc::new(ScriptedProvider::always(ScriptedResponse::error(
        ErrorObject::new(ErrorCode::ModelFailed, message).with_retryable(true),
    )))
}

fn answering(value: Value) -> Arc<dyn ModelProvider> {
    Arc::new(ScriptedProvider::always(ScriptedResponse::value(value)))
}

#[tokio::test]
async fn the_router_falls_back_in_order() {
    let last = Arc::new(ScriptedProvider::always(ScriptedResponse::value(
        json!({"from": "last"}),
    )));
    let router = Router::new()
        .provider("down", failing("primary down"))
        .provider("also-down", failing("secondary down"))
        .provider("up", last.clone())
        .bind(
            "coder",
            Binding::new("down")
                .model("big")
                .option("api_key_env", json!("KEY_A"))
                .fallback(Target::new("also-down"))
                .fallback(Target::new("up").model("small").option("x", json!(1))),
        )
        .bind("reviewer", Binding::new("down"));
    router.validate().unwrap();
    let output = router
        .call(
            call("coder", "router", json!({"q": 1})),
            DeltaSink::discard(),
            CancelToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(output.value, json!({"from": "last"}));
    let seen = last.calls();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].provider.as_str(), "up");
    assert_eq!(seen[0].model.as_deref(), Some("small"));
    assert_eq!(seen[0].options, Some(object(json!({"x": 1}))));
    assert_eq!(seen[0].attempt, 3);

    // A single target's error passes through; several are summarized with the last as cause.
    let error = router
        .call(
            call("reviewer", "router", json!({})),
            DeltaSink::discard(),
            CancelToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.message, "primary down");
    let router = router.bind(
        "coder",
        Binding::new("down").fallback(Target::new("also-down")),
    );
    let error = router
        .call(
            call("coder", "router", json!({})),
            DeltaSink::discard(),
            CancelToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ModelFailed);
    assert_eq!(error.retryable, Some(true));
    assert_eq!(error.cause().unwrap().message, "secondary down");

    // Other errors do not fall back; unknown roles are refused.
    let invalid = Arc::new(ScriptedProvider::always(ScriptedResponse::error(
        ErrorObject::new(ErrorCode::ValidationFailed, "bad args"),
    )));
    let router = Router::new()
        .provider("strict", invalid)
        .provider("up", answering(json!(1)))
        .bind("coder", Binding::new("strict").fallback(Target::new("up")));
    let error = router
        .call(
            call("coder", "router", json!({})),
            DeltaSink::discard(),
            CancelToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ValidationFailed);
    let error = router
        .call(
            call("nobody", "router", json!({})),
            DeltaSink::discard(),
            CancelToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ValidationFailed);
    assert_eq!(error.data_member("path"), Some(&json!("/models/nobody")));
}

#[test]
fn router_validation_and_protocol_bindings() {
    let router = Router::new()
        .provider("anthropic", answering(json!(1)))
        .bind(
            "coder",
            Binding::new("anthropic").fallback(Target::new("missing")),
        );
    let error = router.validate().unwrap_err();
    assert_eq!(error.code, ErrorCode::ValidationFailed);
    assert_eq!(
        error.data_member("path"),
        Some(&json!("/models/coder/fallback/0/provider"))
    );
    let error = Router::new()
        .bind("bad role!", Binding::new("x"))
        .validate()
        .unwrap_err();
    assert_eq!(error.data_member("path"), Some(&json!("/models/bad role!")));

    let router = Router::builtin().bind(
        "coder",
        Binding::new("anthropic")
            .model("claude-opus-5-5")
            .option("api_key_env", json!("TEAM_KEY"))
            .fallback(
                Target::new("openai")
                    .model("local-model")
                    .option("base_url", json!("http://127.0.0.1:8000/v1")),
            ),
    );
    let models = router.models().unwrap();
    assert_eq!(
        serde_json::to_value(&models).unwrap(),
        json!({"coder": {
            "provider": "anthropic", "model": "claude-opus-5-5", "options": {"api_key_env": "TEAM_KEY"},
            "fallback": [{"provider": "openai", "model": "local-model", "options": {"base_url": "http://127.0.0.1:8000/v1"}}]
        }})
    );
    let mut config = AgentConfig::default();
    router.apply_to(&mut config).unwrap();
    assert!(config.providers.contains_key("anthropic") && config.providers.contains_key("openai"));
    assert_eq!(
        config.bindings["coder"],
        models.values().next().unwrap().clone()
    );
}

#[tokio::test]
async fn an_agent_run_uses_the_routers_bindings() {
    // The reference controller `one-pass` asks the role `coder` once and finishes with the
    // output. The primary target fails; the engine falls back to a replayed recording.
    let recording = Recording {
        v: FORMAT_VERSION,
        key: String::new(),
        role: "coder".into(),
        provider: "replay".into(),
        model: None,
        args: Map::new(),
        options: None,
        deltas: vec![json!({"text": "hi"})],
        value: Some(json!({"answer": "recorded"})),
        usage: None,
        error: None,
    };
    let router = Router::new()
        .provider("down", failing("primary down"))
        .provider(
            "replay",
            Arc::new(ReplayProvider::new(vec![recording]).sequential()),
        )
        .bind(
            "coder",
            Binding::new("down").fallback(Target::new("replay")),
        );
    let mut config = AgentConfig {
        controller: Arc::new(OnePass),
        ..AgentConfig::default()
    };
    router.apply_to(&mut config).unwrap();
    let agent = Agent::new(config).unwrap();
    let run = agent.start(Task::new("say hi")).await.unwrap();
    let result = run.result().await.unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(result.output, Some(json!({"answer": "recorded"})));
}

/// Revision 1.4: a recording declares the chat features of the provider it records, and its
/// replay does too; a replay built from a file declares what `with_features` gives it (none by
/// default); the router declares the features every registered provider declares.
#[test]
fn chat_features_are_forwarded() {
    use reins_protocol::common::{ChatFeature, ChatFeatureSet};

    let all = ChatFeatureSet::all();
    let structured = ChatFeatureSet::empty().with(ChatFeature::Structured);
    let anthropic: Arc<dyn ModelProvider> = Arc::new(AnthropicProvider::new());
    assert_eq!(anthropic.chat_features(), all);
    let recording = RecordingProvider::new(anthropic.clone());
    assert_eq!(recording.chat_features(), all);
    assert_eq!(recording.replay().chat_features(), all);
    let replay = ReplayProvider::new(Vec::new());
    assert_eq!(replay.chat_features(), ChatFeatureSet::empty());
    assert_eq!(replay.with_features(structured).chat_features(), structured);

    let scripted: Arc<dyn ModelProvider> =
        Arc::new(ScriptedProvider::new().with_features(structured));
    assert_eq!(Router::new().chat_features(), ChatFeatureSet::empty());
    assert_eq!(Router::builtin().chat_features(), all);
    let mixed = Router::builtin().provider("scripted", scripted);
    assert_eq!(mixed.chat_features(), structured);
}
