//! Replaceability: the same loop and the same scenario as `exit.rs` with the model swapped
//! (scripted provider; `AnthropicProvider` and `OpenAiProvider` against a local mock HTTP server
//! with a fake key; `ReplayProvider` from a recording of the first run) and with a tool swapped
//! (a custom `workspace.search` of the same name and input schema). Every variant ends with the
//! same diff revision and the same evidence. Offline: the mock server listens on 127.0.0.1.

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use reins_coding::{require, CodingAgent};
use reins_core::agent::Task;
use reins_core::model::ModelProvider;
use reins_core::tool::{FnTool, Tool, ToolOutput};
use reins_models::{AnthropicProvider, Env, OpenAiProvider, RecordingProvider, ReplayProvider};
use reins_protocol::common::RunStatus;
use reins_protocol::host::ResultResult;
use reins_tools::tools::SearchTool;
use serde_json::{json, Value};
use support::http::MockServer;
use support::*;

/// What must be the same whatever the model or tool behind the loop.
#[derive(Debug, PartialEq)]
struct Outcome {
    status: RunStatus,
    summary: Value,
    attempts: Value,
    checks: Vec<(String, bool)>,
    base_revision: String,
    revision: String,
    files: Vec<String>,
    evidence: Vec<(String, bool, Option<String>)>,
}

fn outcome(result: &ResultResult) -> Outcome {
    let output = result.output.clone().unwrap_or_default();
    let diff = result.diffs.first().expect("a diff");
    let mut evidence: Vec<(String, bool, Option<String>)> = result
        .evidence
        .iter()
        .map(|item| {
            (
                item.name.to_string(),
                item.passed,
                item.revision.as_ref().map(ToString::to_string),
            )
        })
        .collect();
    evidence.sort();
    Outcome {
        status: result.status,
        summary: output["summary"].clone(),
        attempts: output["attempts"].clone(),
        checks: output["checks"]
            .as_array()
            .map(|checks| {
                checks
                    .iter()
                    .map(|check| {
                        (
                            check["name"].as_str().unwrap_or_default().to_owned(),
                            check["passed"].as_bool().unwrap_or(false),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default(),
        base_revision: diff.base_revision.to_string(),
        revision: diff.revision.to_string(),
        files: diff
            .files
            .clone()
            .unwrap_or_default()
            .into_iter()
            .map(|file| file.path)
            .collect(),
        evidence,
    }
}

/// Run the exit scenario with `model` (answering the role `coder`) and optionally a tool of
/// our own; the outcome and whether the original checkout stayed unchanged.
async fn fix_with(model: Arc<dyn ModelProvider>, tool: Option<Arc<dyn Tool>>) -> Outcome {
    let repo = repo(false);
    let before = snapshot(&repo.original);
    let mut builder = CodingAgent::builder(model, &repo.state)
        .profile(profile())
        .verify(require(["python.test"]))
        .max_steps(80);
    if let Some(tool) = tool {
        builder = builder.tool(tool);
    }
    let agent = builder.build().await.unwrap();
    let run = agent.start(Task::new(TASK), &repo.original).await.unwrap();
    let result = run.result().await.unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(snapshot(&repo.original), before);
    let verified = agent.diff(&run, &result).await.unwrap();
    verified.apply_to(&repo.original).unwrap();
    assert!(tests_pass(&repo.original));
    outcome(&result)
}

/// The provider-side name of a tool: both adapters write `.` as `_`.
fn wire_name(name: &str) -> String {
    name.replace('.', "_")
}

/// An Anthropic Messages stream for a canonical output; the first turn also carries a signed
/// thinking block, which must come back unchanged in the next request.
fn anthropic_stream(output: &Value, thinking: bool) -> String {
    let mut events: Vec<(&str, Value)> = vec![(
        "message_start",
        json!({"type": "message_start", "message": {
            "id": "msg_01", "type": "message", "role": "assistant", "model": "claude-opus-5-5",
            "content": [], "stop_reason": null, "stop_sequence": null,
            "usage": {"input_tokens": 100, "output_tokens": 1}
        }}),
    )];
    let mut index = 0;
    if thinking {
        events.push((
            "content_block_start",
            json!({"type": "content_block_start", "index": index, "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
        ));
        events.push((
            "content_block_delta",
            json!({"type": "content_block_delta", "index": index, "delta": {"type": "thinking_delta", "thinking": "Find add() first."}}),
        ));
        events.push((
            "content_block_delta",
            json!({"type": "content_block_delta", "index": index, "delta": {"type": "signature_delta", "signature": "c2lnLTE="}}),
        ));
        events.push((
            "content_block_stop",
            json!({"type": "content_block_stop", "index": index}),
        ));
        index += 1;
    }
    let text = output["text"].as_str().unwrap();
    if !text.is_empty() {
        events.push((
            "content_block_start",
            json!({"type": "content_block_start", "index": index, "content_block": {"type": "text", "text": ""}}),
        ));
        events.push((
            "content_block_delta",
            json!({"type": "content_block_delta", "index": index, "delta": {"type": "text_delta", "text": text}}),
        ));
        events.push((
            "content_block_stop",
            json!({"type": "content_block_stop", "index": index}),
        ));
        index += 1;
    }
    for call in output["tool_calls"].as_array().unwrap() {
        events.push((
            "content_block_start",
            json!({"type": "content_block_start", "index": index, "content_block": {
                "type": "tool_use", "id": call["id"], "name": wire_name(call["name"].as_str().unwrap()), "input": {}
            }}),
        ));
        events.push((
            "content_block_delta",
            json!({"type": "content_block_delta", "index": index, "delta": {
                "type": "input_json_delta", "partial_json": call["args"].to_string()
            }}),
        ));
        events.push((
            "content_block_stop",
            json!({"type": "content_block_stop", "index": index}),
        ));
        index += 1;
    }
    let stop = if output["stop"] == "tool_calls" {
        "tool_use"
    } else {
        "end_turn"
    };
    events.push((
        "message_delta",
        json!({"type": "message_delta", "delta": {"stop_reason": stop, "stop_sequence": null}, "usage": {"output_tokens": 20}}),
    ));
    events.push(("message_stop", json!({"type": "message_stop"})));
    events
        .iter()
        .map(|(name, data)| format!("event: {name}\ndata: {data}\n\n"))
        .collect()
}

/// An OpenAI chat completions stream for a canonical output.
fn openai_stream(output: &Value) -> String {
    let chunk = |delta: Value, finish: Option<&str>| {
        json!({"id": "chatcmpl-1", "object": "chat.completion.chunk", "model": "test-model",
               "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
    };
    let mut chunks = vec![chunk(json!({"role": "assistant", "content": ""}), None)];
    let text = output["text"].as_str().unwrap();
    if !text.is_empty() {
        chunks.push(chunk(json!({"content": text}), None));
    }
    for (index, call) in output["tool_calls"].as_array().unwrap().iter().enumerate() {
        chunks.push(chunk(
            json!({"tool_calls": [{"index": index, "id": call["id"], "type": "function", "function": {
                "name": wire_name(call["name"].as_str().unwrap()),
                "arguments": call["args"].to_string()
            }}]}),
            None,
        ));
    }
    let finish = if output["stop"] == "tool_calls" {
        "tool_calls"
    } else {
        "stop"
    };
    chunks.push(chunk(json!({}), Some(finish)));
    chunks.push(json!({"id": "chatcmpl-1", "object": "chat.completion.chunk", "model": "test-model", "choices": [],
                       "usage": {"prompt_tokens": 100, "completion_tokens": 20, "total_tokens": 120}}));
    let mut body: String = chunks
        .iter()
        .map(|data| format!("data: {data}\n\n"))
        .collect();
    body.push_str("data: [DONE]\n\n");
    body
}

fn client() -> reins_models::reqwest::Client {
    reins_models::client_builder().no_proxy().build().unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn the_model_and_a_tool_can_be_replaced_without_changing_the_result() {
    if !python() {
        return;
    }
    let script = fix_script();

    // 1. The scripted provider, recorded.
    let recorder = RecordingProvider::new(scripted("coder", &script));
    let baseline = fix_with(Arc::new(recorder.clone()), None).await;
    assert_eq!(baseline.attempts, json!(2));
    assert_eq!(baseline.files, ["calc.py"]);
    assert!(baseline
        .evidence
        .iter()
        .any(|(name, passed, revision)| name == "python.test"
            && *passed
            && revision.as_deref() == Some(baseline.revision.as_str())));

    // 2. Anthropic's Messages API, served locally, with a fake key.
    let bodies: Vec<String> = script
        .iter()
        .enumerate()
        .map(|(index, output)| anthropic_stream(output, index == 0))
        .collect();
    let server = MockServer::start(bodies).await;
    let anthropic = AnthropicProvider::new()
        .client(client())
        .base_url(server.url())
        .env(Env::from_pairs([(
            "ANTHROPIC_API_KEY",
            "sk-ant-test-not-a-real-key",
        )]));
    let with_anthropic = fix_with(Arc::new(anthropic), None).await;
    assert_eq!(with_anthropic, baseline);
    let requests = server.requests();
    assert_eq!(requests.len(), 6);
    assert_eq!(requests[0].0, "/v1/messages");
    let tools: Vec<&str> = requests[0].1["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert!(tools.contains(&"workspace_apply_patch"), "{tools:?}");
    // The signed thinking block of the first answer is sent back exactly.
    assert_eq!(
        requests[1].1["messages"][1]["content"][0],
        json!({"type": "thinking", "thinking": "Find add() first.", "signature": "c2lnLTE="})
    );
    assert_eq!(
        requests[1].1["messages"][1]["content"][1]["name"],
        "workspace_search"
    );
    assert_eq!(server.left(), 0);

    // 3. An OpenAI-compatible endpoint, served locally.
    let server = MockServer::start(script.iter().map(openai_stream).collect()).await;
    let openai = OpenAiProvider::new()
        .client(client())
        .base_url(format!("{}/v1", server.url()))
        .model("test-model")
        .api_key_env("REINS_TEST_OPENAI_TOKEN")
        .env(Env::from_pairs([(
            "REINS_TEST_OPENAI_TOKEN",
            "test-token-not-real",
        )]));
    let with_openai = fix_with(Arc::new(openai), None).await;
    assert_eq!(with_openai, baseline);
    let requests = server.requests();
    assert_eq!(requests.len(), 6);
    assert_eq!(requests[0].0, "/v1/chat/completions");
    // The repair message reached the endpoint with the real failing output.
    let repair = requests[4].1["messages"].to_string();
    assert!(repair.contains("AssertionError: 6 != 5"));

    // 4. A replay of the recording of the first run. The check output contains timings
    // ("Ran 2 tests in 0.001s"), so the requests are not byte-identical between runs and the
    // replay answers in order (sequential) instead of by request digest.
    let recording = recorder.to_jsonl();
    assert_eq!(recording.lines().count(), 6);
    let replay = ReplayProvider::from_jsonl(&recording).unwrap().sequential();
    let with_replay = fix_with(Arc::new(replay.clone()), None).await;
    assert_eq!(with_replay, baseline);
    assert_eq!(replay.unused(), 0);

    // 5. A custom workspace.search with the same name and input schema.
    let searches = Arc::new(AtomicUsize::new(0));
    let mut spec = SearchTool.spec();
    spec.output_schema = None;
    let counter = searches.clone();
    let search = FnTool::new(spec, move |call, _progress, _cancel| {
        let counter = counter.clone();
        async move {
            counter.fetch_add(1, Ordering::SeqCst);
            assert_eq!(call.args["pattern"], "def add");
            Ok(ToolOutput::new(json!({
                "matches": [{"path": "calc.py", "line": 1, "text": "def add(a, b):"}],
                "source": "a custom index"
            })))
        }
    });
    let with_custom_search = fix_with(scripted("coder", &script), Some(Arc::new(search))).await;
    assert_eq!(with_custom_search, baseline);
    assert_eq!(searches.load(Ordering::SeqCst), 1);
}
