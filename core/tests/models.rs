//! Model requests of revision 1.4 (section 7.7): chat features a provider declares, structured
//! answers checked against their schema, and media (images and documents) resolved before the
//! provider sees them.

mod support;

use std::sync::Arc;

use async_trait::async_trait;
use reins_core::artifacts::decode_base64;
use reins_core::context::{AssembledContext, ContextBuilder, ContextRequest};
use reins_core::controller::{DecideCall, Decision, FnController};
use reins_core::engine::{Engine, MediaLimits};
use reins_core::model::ScriptedProvider;
use reins_core::store::Store;
use reins_core::tool::{FnTool, ToolOutput};
use reins_protocol::common::{ChatFeature, ChatFeatureSet, PutKind, RunStatus};
use reins_protocol::controller::{Action, ControllerEvent};
use reins_protocol::host::ResultResult;
use reins_protocol::ident::RunId;
use reins_protocol::ErrorObject;
use serde_json::{json, Map, Value};
use support::*;

/// A one-pixel PNG.
const PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGNgYGD4DwABBAEAwS2OUAAAAABJRU5ErkJggg==";

fn action(value: Value) -> Action {
    serde_json::from_value(value).unwrap()
}

/// Ask the role `coder` with `input.args`, after calling the tool `input.tool` first when the
/// input names one (its output's `ref` replaces every `"$ref"` string of the args). Finish with
/// the model's value; fail with the model's error as `data.cause`.
fn asking(call: DecideCall) -> Result<Decision, ErrorObject> {
    let model = |args: &Value| json!({"type": "model", "name": "coder", "args": args});
    let next = match &call.event {
        ControllerEvent::Start => match call.input.get("tool") {
            Some(tool) => json!({"type": "tool", "name": tool, "args": {}}),
            None => model(&call.input["args"]),
        },
        ControllerEvent::Tool {
            result: Ok(output), ..
        } => {
            let reference = output.value["ref"].as_str().unwrap().to_owned();
            let args = call.input["args"]
                .to_string()
                .replace("\"$ref\"", &format!("\"{reference}\""));
            model(&serde_json::from_str(&args).unwrap())
        }
        ControllerEvent::Model {
            result: Ok(value), ..
        } => json!({"type": "finish", "output": value}),
        ControllerEvent::Model {
            result: Err(error), ..
        }
        | ControllerEvent::Tool {
            result: Err(error), ..
        } => {
            json!({"type": "fail", "error": {"code": "blocked", "message": "the call failed", "data": {"cause": error.to_value()}}})
        }
        other => {
            json!({"type": "fail", "error": {"code": "internal", "message": format!("unexpected {}", other.event_type())}})
        }
    };
    Ok(Decision::new(Map::new(), action(next)))
}

/// Standard base64 with padding.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, byte)| n | u32::from(*byte) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i)) as usize & 63] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn features(set: &[ChatFeature]) -> ChatFeatureSet {
    set.iter().copied().collect()
}

fn run_config(extra: Value) -> reins_protocol::config::RunConfig {
    let mut value = json!({
        "version": 1,
        "controller": {"kind": "builtin", "name": "c"},
        "models": {"coder": {"provider": "p"}}
    });
    for (key, member) in extra.as_object().unwrap() {
        value[key] = member.clone();
    }
    config(value)
}

async fn run(engine: &Engine, id: &str, input: Value, extra: Value) -> (RunId, ResultResult) {
    let run = engine
        .start(start_params(id, input, None, run_config(extra)))
        .await
        .unwrap()
        .run;
    let result = settle(engine, &run).await;
    (run, result)
}

/// The cause the controller failed the run with: the model call's error.
fn cause(result: &ResultResult) -> Value {
    assert_eq!(result.status, RunStatus::Failed, "{result:?}");
    result
        .error
        .as_ref()
        .unwrap()
        .data_member("cause")
        .unwrap()
        .clone()
}

fn structured_request(schema: Value) -> Value {
    json!({
        "messages": [{"role": "user", "content": "Rate the patch."}],
        "structured": {"name": "rating", "schema": schema}
    })
}

fn rating_schema() -> Value {
    json!({
        "type": "object",
        "properties": {"score": {"type": "integer"}},
        "required": ["score"],
        "additionalProperties": false
    })
}

fn image_request(source: Value) -> Value {
    json!({
        "messages": [{"role": "user", "content": [
            {"type": "text", "text": "What does it show?"},
            {"type": "image", "source": source}
        ]}]
    })
}

fn chat_answer(structured: Option<Value>) -> Value {
    let mut answer = json!({"text": "", "tool_calls": [], "stop": "end", "usage": {"input_tokens": 1, "output_tokens": 1}});
    if let Some(structured) = structured {
        answer["structured"] = structured;
    }
    answer
}

// ---------------------------------------------------------------------------------------------
// Features and structured answers

#[tokio::test]
async fn unsupported_feature_is_refused_before_the_call() {
    let harness = Harness::new();
    let provider = Arc::new(
        ScriptedProvider::new().respond_value("coder", chat_answer(Some(json!({"score": 3})))),
    );
    let engine = harness
        .builder()
        .controller("c", controller(FnController::new(asking)))
        .model_provider("p", provider.clone())
        .build()
        .unwrap();
    let (run, result) = run(
        &engine,
        "r",
        json!({"args": structured_request(rating_schema())}),
        json!({}),
    )
    .await;
    let cause = cause(&result);
    assert_eq!(cause["code"], "validation_failed");
    assert_eq!(cause["data"]["reason"], "unsupported_feature");
    assert_eq!(cause["data"]["feature"], "structured");
    // No provider saw the request, and nothing was started.
    assert!(provider.calls().is_empty());
    let events = all_events(&engine, &run).await;
    assert_eq!(count(&events, "model.started"), 0);
    assert_eq!(count(&events, "model.failed"), 1);
    harness.check.assert_clean();
}

#[tokio::test]
async fn structured_output_is_validated() {
    let harness = Harness::new();
    let provider = Arc::new(
        ScriptedProvider::new()
            .with_features(features(&[ChatFeature::Structured]))
            .respond_value("coder", chat_answer(Some(json!({"score": "high"})))),
    );
    let engine = harness
        .builder()
        .controller("c", controller(FnController::new(asking)))
        .model_provider("p", provider.clone())
        .build()
        .unwrap();
    let (_, result) = run(
        &engine,
        "r",
        json!({"args": structured_request(rating_schema())}),
        json!({}),
    )
    .await;
    let cause = cause(&result);
    assert_eq!(cause["code"], "validation_failed");
    assert_eq!(cause["data"]["stage"], "output");
    assert!(
        cause["data"]["path"]
            .as_str()
            .unwrap()
            .starts_with("/structured"),
        "{cause}"
    );
    assert_eq!(provider.calls().len(), 1);

    // A valid answer passes.
    let provider = Arc::new(
        ScriptedProvider::new()
            .with_features(features(&[ChatFeature::Structured]))
            .respond_value("coder", chat_answer(Some(json!({"score": 4})))),
    );
    let engine = harness
        .builder()
        .controller("c", controller(FnController::new(asking)))
        .model_provider("p", provider)
        .build()
        .unwrap();
    let (_, result) = run(
        &engine,
        "ok",
        json!({"args": structured_request(rating_schema())}),
        json!({}),
    )
    .await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(result.output.unwrap()["structured"]["score"], 4);
}

#[tokio::test]
async fn a_schema_that_does_not_compile_is_refused_before_the_call() {
    let harness = Harness::new();
    let provider = Arc::new(
        ScriptedProvider::new()
            .with_features(features(&[ChatFeature::Structured]))
            .respond_value("coder", chat_answer(Some(json!({})))),
    );
    let engine = harness
        .builder()
        .controller("c", controller(FnController::new(asking)))
        .model_provider("p", provider.clone())
        .build()
        .unwrap();
    // A remote reference: nothing is fetched, the schema does not compile.
    let (_, result) = run(
        &engine,
        "r",
        json!({"args": structured_request(json!({"$ref": "https://example.invalid/schema.json"}))}),
        json!({}),
    )
    .await;
    let cause = cause(&result);
    assert_eq!(cause["code"], "validation_failed");
    assert_eq!(cause["data"]["stage"], "input");
    assert_eq!(cause["data"]["path"], "/structured/schema");
    assert!(provider.calls().is_empty());
}

#[tokio::test]
async fn missing_structured_output_tries_the_fallback() {
    let harness = Harness::new();
    let structured = features(&[ChatFeature::Structured]);
    let primary = Arc::new(
        ScriptedProvider::new()
            .with_features(structured)
            .respond_value("coder", chat_answer(None)),
    );
    let fallback = Arc::new(
        ScriptedProvider::new()
            .with_features(structured)
            .respond_value("coder", chat_answer(Some(json!({"score": 5})))),
    );
    let engine = harness
        .builder()
        .controller("c", controller(FnController::new(asking)))
        .model_provider("p", primary.clone())
        .model_provider("q", fallback.clone())
        .build()
        .unwrap();
    let (run, result) = run(
        &engine,
        "r",
        json!({"args": structured_request(rating_schema())}),
        json!({"models": {"coder": {"provider": "p", "fallback": [{"provider": "q"}]}}}),
    )
    .await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(result.output.unwrap()["structured"]["score"], 5);
    assert_eq!((primary.calls().len(), fallback.calls().len()), (1, 1));
    let events = all_events(&engine, &run).await;
    assert_eq!(count(&events, "model.started"), 2);
    let failed: Vec<&Value> = events
        .iter()
        .filter(|event| event["type"] == "model.failed")
        .collect();
    assert_eq!(failed[0]["error"]["data"]["reason"], "no_structured_output");
}

/// A builder that adds an image to the last user message.
struct AddsAnImage;

#[async_trait]
impl ContextBuilder for AddsAnImage {
    async fn assemble(&self, request: ContextRequest) -> Result<AssembledContext, ErrorObject> {
        let mut args = request.args;
        args["messages"][0]["content"] = json!([
            {"type": "text", "text": "Look."},
            {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": PNG}}
        ]);
        Ok(AssembledContext {
            args,
            items: Vec::new(),
            tokens: None,
        })
    }
}

#[tokio::test]
async fn builder_that_adds_an_image_is_checked() {
    let harness = Harness::new();
    let provider = Arc::new(ScriptedProvider::new().respond_value("coder", chat_answer(None)));
    let engine = harness
        .builder()
        .controller("c", controller(FnController::new(asking)))
        .model_provider("p", provider.clone())
        .context_builder("eyes", Arc::new(AddsAnImage))
        .build()
        .unwrap();
    let (_, result) = run(
        &engine,
        "r",
        json!({"args": {"messages": [{"role": "user", "content": "Describe it."}]}}),
        json!({"context": {"builder": "eyes"}}),
    )
    .await;
    let cause = cause(&result);
    assert_eq!(cause["data"]["reason"], "unsupported_feature");
    assert_eq!(cause["data"]["feature"], "image");
    assert!(provider.calls().is_empty());
}

#[tokio::test]
async fn free_form_args_are_not_checked() {
    let harness = Harness::new();
    let provider = Arc::new(ScriptedProvider::new().respond_value("coder", json!({"answer": 42})));
    let engine = harness
        .builder()
        .controller("c", controller(FnController::new(asking)))
        .model_provider("p", provider.clone())
        .build()
        .unwrap();
    // Not a chat request: a provider with its own argument shape sees it as it is.
    let (_, result) = run(
        &engine,
        "r",
        json!({"args": {"prompt": "?", "structured": {"anything": true}}}),
        json!({}),
    )
    .await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(provider.calls().len(), 1);
}

// ---------------------------------------------------------------------------------------------
// Media

/// A tool that puts a PNG with the call's artifact handle and returns its ref.
fn capture(bytes: Vec<u8>) -> FnTool {
    FnTool::new(
        spec(json!({
            "name": "capture",
            "description": "Takes a screenshot.",
            "input_schema": {"type": "object"},
            "effects": [],
            "idempotent": true
        })),
        move |call, _, _| {
            let bytes = bytes.clone();
            async move {
                let artifacts = call.artifacts.expect("an engine gives the call a handle");
                let put = artifacts
                    .put(PutKind::Binary, Some("image/png"), bytes)
                    .await?;
                Ok(ToolOutput::new(json!({"ref": put.reference})))
            }
        },
    )
}

fn seeing() -> Arc<ScriptedProvider> {
    Arc::new(
        ScriptedProvider::new()
            .with_features(features(&[ChatFeature::Image, ChatFeature::Document]))
            .respond_value("coder", chat_answer(None)),
    )
}

#[tokio::test]
async fn artifact_source_is_resolved_before_the_provider() {
    let harness = Harness::new();
    let png = decode_base64(PNG).unwrap();
    let provider = seeing();
    let engine = harness
        .builder()
        .controller("c", controller(FnController::new(asking)))
        .model_provider("p", provider.clone())
        .tool(tool(capture(png.clone())))
        .build()
        .unwrap();
    let (run, result) = run(
        &engine,
        "r",
        json!({"tool": "capture", "args": image_request(json!({"type": "artifact", "ref": "$ref"}))}),
        json!({"tools": ["capture"], "policy": {"default": "allow"}}),
    )
    .await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    // The provider got the bytes, as base64 with the artifact's media type.
    let calls = provider.calls();
    let source = &calls[0].args["messages"][0]["content"][1]["source"];
    assert_eq!(source["type"], "base64");
    assert_eq!(source["media_type"], "image/png");
    assert_eq!(
        decode_base64(source["data"].as_str().unwrap()).unwrap(),
        png
    );
    // The record keeps the reference, not the bytes.
    let stored = harness
        .store
        .load(&run)
        .await
        .unwrap()
        .unwrap()
        .record
        .to_string();
    assert!(!stored.contains(PNG));
    harness.check.assert_clean();
}

#[tokio::test]
async fn image_in_assistant_message_is_refused() {
    let harness = Harness::new();
    let provider = seeing();
    let engine = harness
        .builder()
        .controller("c", controller(FnController::new(asking)))
        .model_provider("p", provider.clone())
        .build()
        .unwrap();
    let request = json!({"messages": [
        {"role": "user", "content": "Draw."},
        {"role": "assistant", "content": [{"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": PNG}}]},
        {"role": "user", "content": "Again."}
    ]});
    let (_, result) = run(&engine, "r", json!({"args": request}), json!({})).await;
    let cause = cause(&result);
    assert_eq!(cause["code"], "validation_failed");
    assert_eq!(cause["data"]["stage"], "input");
    assert_eq!(cause["data"]["path"], "/messages/1/content/0");
    assert!(provider.calls().is_empty());
}

#[tokio::test]
async fn invalid_base64_is_refused() {
    let harness = Harness::new();
    let provider = seeing();
    let engine = harness
        .builder()
        .controller("c", controller(FnController::new(asking)))
        .model_provider("p", provider.clone())
        .build()
        .unwrap();
    let request =
        image_request(json!({"type": "base64", "media_type": "image/png", "data": "not base64!"}));
    let (_, result) = run(&engine, "r", json!({"args": request}), json!({})).await;
    let cause = cause(&result);
    assert_eq!(cause["code"], "validation_failed");
    assert_eq!(cause["data"]["path"], "/messages/0/content/1/source/data");
    assert!(provider.calls().is_empty());
}

/// Section 7.7: an image takes a `base64` source with an image media type, a document one with
/// `application/pdf` or `text/plain`, and only a document takes a `text` source. A source its
/// block does not accept fails the call before the provider sees it.
#[tokio::test]
async fn sources_their_block_does_not_accept_are_refused() {
    let harness = Harness::new();
    let provider = seeing();
    let engine = harness
        .builder()
        .controller("c", controller(FnController::new(asking)))
        .model_provider("p", provider.clone())
        .build()
        .unwrap();
    let pdf = base64(b"%PDF-1.7");
    let document = |source: Value| {
        json!({"messages": [{"role": "user", "content": [
            {"type": "text", "text": "Summarize it."},
            {"type": "document", "source": source}
        ]}]})
    };
    let refused = [
        (
            "pdf-image",
            image_request(json!({"type": "base64", "media_type": "application/pdf", "data": pdf})),
        ),
        (
            "text-image",
            image_request(json!({"type": "text", "media_type": "text/plain", "data": "a cat"})),
        ),
        (
            "png-document",
            document(json!({"type": "base64", "media_type": "image/png", "data": PNG})),
        ),
    ];
    for (id, request) in refused {
        let (_, result) = run(&engine, id, json!({"args": request}), json!({})).await;
        let cause = cause(&result);
        assert_eq!(cause["code"], "validation_failed", "{id}: {cause}");
        assert_eq!(cause["data"]["stage"], "input", "{id}");
        assert_eq!(
            cause["data"]["path"], "/messages/0/content/1/source",
            "{id}"
        );
    }
    assert!(provider.calls().is_empty());
    // A document with a text source is accepted as it is.
    let request = document(json!({"type": "text", "media_type": "text/plain", "data": "notes"}));
    let (_, result) = run(
        &engine,
        "text-document",
        json!({"args": request.clone()}),
        json!({}),
    )
    .await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    let calls = provider.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(Value::Object(calls[0].args.clone()), request);
}

/// Section 7.7: `structured` cannot be combined with `tools`. The call fails before the provider
/// sees it.
#[tokio::test]
async fn structured_with_tools_is_refused_before_the_call() {
    let harness = Harness::new();
    let provider = Arc::new(
        ScriptedProvider::new()
            .with_features(features(&[ChatFeature::Structured]))
            .respond_value("coder", chat_answer(Some(json!({"rating": 3})))),
    );
    let engine = harness
        .builder()
        .controller("c", controller(FnController::new(asking)))
        .model_provider("p", provider.clone())
        .build()
        .unwrap();
    let mut request = structured_request(rating_schema());
    request["tools"] = json!([{"name": "lookup", "description": "Look a name up.", "input_schema": {"type": "object"}}]);
    let (_, result) = run(&engine, "both", json!({"args": request}), json!({})).await;
    let cause = cause(&result);
    assert_eq!(cause["code"], "validation_failed", "{cause}");
    assert_eq!(cause["data"]["stage"], "input");
    assert_eq!(cause["data"]["path"], "/structured");
    assert!(provider.calls().is_empty());
}

#[tokio::test]
async fn media_bounds() {
    let harness = Harness::new();
    let provider = seeing();
    let limits = MediaLimits::default()
        .with_item_bytes(2_048)
        .with_call_bytes(4_096);
    let engine = harness
        .builder()
        .controller("c", controller(FnController::new(asking)))
        .model_provider("p", provider.clone())
        .media_limits(limits)
        .build()
        .unwrap();
    assert_eq!(engine.media_limits(), limits);
    let image = |bytes: usize| json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": base64(&vec![7; bytes])}});
    // One item over `media.item_bytes`.
    let request = json!({"messages": [{"role": "user", "content": [image(3_000)]}]});
    let (_, result) = run(&engine, "item", json!({"args": request}), json!({})).await;
    let cause = cause(&result);
    assert_eq!(cause["data"]["reason"], "too_large");
    assert_eq!(cause["data"]["limit"], 2_048);
    assert_eq!(cause["data"]["bound"], "media.item_bytes");
    assert_eq!(cause["data"]["size"], 3_000);
    // Each within it, together over `media.call_bytes`.
    let request = json!({"messages": [{"role": "user", "content": [image(2_000), image(2_000), image(2_000)]}]});
    let (_, result) = run(&engine, "call", json!({"args": request}), json!({})).await;
    let whole = self::cause(&result);
    assert_eq!(whole["data"]["reason"], "too_large");
    assert_eq!(whole["data"]["limit"], 4_096);
    assert_eq!(whole["data"]["bound"], "media.call_bytes");
    assert!(provider.calls().is_empty());
    // The settings are clamped into their bounds.
    let clamped = Engine::builder()
        .media_limits(
            MediaLimits::default()
                .with_item_bytes(1)
                .with_call_bytes(u64::MAX),
        )
        .build()
        .unwrap()
        .media_limits();
    assert_eq!(
        (clamped.item_bytes, clamped.call_bytes),
        (1_024, 10_485_760)
    );
}

#[tokio::test]
async fn artifact_of_another_run_is_not_found() {
    let harness = Harness::new();
    let png = decode_base64(PNG).unwrap();
    let provider = seeing();
    let engine = harness
        .builder()
        .controller("c", controller(FnController::new(asking)))
        .model_provider("p", provider.clone())
        .tool(tool(capture(png)))
        .build()
        .unwrap();
    // Run A puts the image.
    let (a, result) = run(
        &engine,
        "a",
        json!({"tool": "capture", "args": image_request(json!({"type": "artifact", "ref": "$ref"}))}),
        json!({"tools": ["capture"], "policy": {"default": "allow"}}),
    )
    .await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    let events = all_events(&engine, &a).await;
    let completed = events
        .iter()
        .find(|event| event["type"] == "tool.completed")
        .unwrap();
    let reference = completed["value"]["ref"].as_str().unwrap().to_owned();
    // The artifact is A's.
    assert!(harness
        .store
        .artifact(&a, &reference)
        .await
        .unwrap()
        .is_some());
    // Run B (no relation to A) names it, with and without A's run ID.
    for source in [
        json!({"type": "artifact", "ref": reference}),
        json!({"type": "artifact", "ref": reference, "run": a}),
    ] {
        let id = format!("b{}", source.as_object().unwrap().len());
        let (_, result) = run(
            &engine,
            &id,
            json!({"args": image_request(source)}),
            json!({}),
        )
        .await;
        let cause = cause(&result);
        assert_eq!(cause["code"], "validation_failed");
        assert_eq!(cause["data"]["path"], "/messages/0/content/1/source");
        assert_eq!(cause["data"]["cause"]["code"], "not_found", "{cause}");
    }
    assert_eq!(provider.calls().len(), 1);
}
