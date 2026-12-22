//! Nesting of free-form values (section 12, rule 8, revision 1.4): a value may nest 100 levels
//! (controller `state` 112), deeper ones are refused where they enter, with `data.reason`
//! `too_deep`, `data.limit` and `data.path`, and every message derived from a value within the
//! floor stays within the codec's 128 levels.

mod support;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use reins_core::context::{AssembledContext, ContextBuilder, ContextRequest};
use reins_core::controller::{DecideCall, Decision, FnController};
use reins_core::engine::{ChildSettings, Engine};
use reins_core::model::{ScriptedProvider, ScriptedResponse};
use reins_core::tool::{FnTool, ToolOutput};
use reins_core::wire::{MessageKind, SchemaCheck, Tap};
use reins_protocol::capability::CapabilitySet;
use reins_protocol::codec::{parse_text, MAX_NESTING_DEPTH};
use reins_protocol::common::{Evidence, RunStatus};
use reins_protocol::controller::{Action, ControllerEvent};
use reins_protocol::depth::{depth, MAX_STATE_DEPTH, MAX_VALUE_DEPTH};
use reins_protocol::host::{InputResponse, ResolveResponse, ResultResult};
use reins_protocol::ident::Name;
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::{json, Map, Value};
use support::*;

/// `levels` arrays around a scalar: a value of depth `levels`.
fn nested(levels: usize) -> Value {
    let mut value = json!(1);
    for _ in 0..levels {
        value = json!([value]);
    }
    value
}

/// `{"deep": …}`: an object of depth `levels`.
fn deep_map(levels: usize) -> Map<String, Value> {
    let mut map = Map::new();
    map.insert("deep".to_owned(), nested(levels - 1));
    map
}

/// An input schema of depth `levels` that accepts every array: `{"type": "array", "x_deep": …}`
/// (a member a validator ignores).
fn deep_schema(levels: usize) -> Value {
    json!({"type": "array", "x_deep": nested(levels - 1)})
}

/// `prefix` followed by `zeros` reference tokens `0`.
fn pointer(prefix: &str, zeros: usize) -> String {
    format!("{prefix}{}", "/0".repeat(zeros))
}

/// The members `reason`, `limit` and `path` of a refusal.
fn refusal(error: &ErrorObject) -> (Value, Value, Value) {
    let data = error.data.clone().unwrap_or_default();
    (
        data.get("reason").cloned().unwrap_or_default(),
        data.get("limit").cloned().unwrap_or_default(),
        data.get("path").cloned().unwrap_or_default(),
    )
}

fn action(value: Value) -> Action {
    serde_json::from_value(value).unwrap()
}

/// A tool that answers by its arguments: `mode` `value` returns a value of `levels`, `evidence`
/// evidence data of `levels`, `error` an error whose `data` is an object of `levels`.
fn deep_tool() -> FnTool {
    let declaration = spec(json!({
        "name": "deep",
        "description": "Returns values as deep as asked.",
        "input_schema": {"type": "object"},
        "effects": [],
        "idempotent": true
    }));
    FnTool::new(declaration, |call, progress, _cancel| async move {
        let levels = call.args.get("levels").and_then(Value::as_u64).unwrap_or(1) as usize;
        match call.args.get("mode").and_then(Value::as_str) {
            Some("evidence") => {
                let mut item = Evidence::new(Name::new("deep").unwrap(), true);
                item.data = Some(nested(levels));
                let mut output = ToolOutput::new(json!(1));
                output.evidence.push(item);
                Ok(output)
            }
            Some("error") => {
                let mut error = ErrorObject::new(ErrorCode::ToolFailed, "the tool broke");
                error.data = Some(deep_map(levels));
                Err(error)
            }
            Some("progress") => {
                // A delta of `levels`, then one level deeper.
                progress.send(nested(levels));
                progress.send(nested(levels + 1));
                Ok(ToolOutput::new(json!(1)))
            }
            _ => Ok(ToolOutput::new(nested(levels))),
        }
    })
}

fn run_config() -> reins_protocol::config::RunConfig {
    config(json!({
        "version": 1,
        "controller": {"kind": "builtin", "name": "c"},
        "tools": ["deep"],
        "models": {"coder": {"provider": "scripted"}},
        "policy": {"default": "allow"}
    }))
}

/// Start with `first` as the first decision, then finish with what the action returned: the
/// value, or the error.
fn first_then_finish(
    first: Decision,
) -> impl Fn(DecideCall) -> Result<Decision, ErrorObject> + Send + Sync + 'static {
    move |call: DecideCall| match &call.event {
        ControllerEvent::Start => Ok(first.clone()),
        ControllerEvent::Tool { result, .. } => Ok(Decision::new(
            Map::new(),
            action(match result {
                Ok(output) => json!({"type": "finish", "output": output.value}),
                Err(error) => json!({"type": "finish", "output": error}),
            }),
        )),
        ControllerEvent::Model { result, .. } => Ok(Decision::new(
            Map::new(),
            action(match result {
                Ok(value) => json!({"type": "finish", "output": value}),
                Err(error) => json!({"type": "finish", "output": error}),
            }),
        )),
        other => Err(ErrorObject::new(
            ErrorCode::Internal,
            format!("unexpected {}", other.event_type()),
        )),
    }
}

fn engine_for(harness: &Harness, decide: FnController, provider: ScriptedProvider) -> Engine {
    harness
        .builder()
        .controller("c", controller(decide))
        .tool(tool(deep_tool()))
        .model_provider("scripted", Arc::new(provider))
        .build()
        .unwrap()
}

async fn run_first(harness: &Harness, run: &str, first: Decision) -> ResultResult {
    let engine = engine_for(
        harness,
        FnController::new(first_then_finish(first)).with_capabilities(CapabilitySet::all()),
        ScriptedProvider::new(),
    );
    let run = engine
        .start(start_params(run, json!({}), None, run_config()))
        .await
        .unwrap()
        .run;
    ended(&engine, &run).await
}

/// The error a controller failure carries as its cause.
fn controller_cause(result: &ResultResult) -> ErrorObject {
    let error = result.error.as_ref().expect("the run failed");
    assert_eq!(error.code, ErrorCode::ControllerFailed, "{error:?}");
    error
        .cause()
        .expect("a controller failure carries its cause")
}

// ---------------------------------------------------------------------------------------------
// Where values enter from the host

#[tokio::test]
async fn a_start_with_input_101_levels_deep_is_refused_with_its_path() {
    let harness = Harness::new();
    let first = Decision::new(Map::new(), action(json!({"type": "finish", "output": 1})));
    let engine = engine_for(
        &harness,
        FnController::new(first_then_finish(first)),
        ScriptedProvider::new(),
    );

    let refused = engine
        .start(start_params(
            "deep-input",
            nested(MAX_VALUE_DEPTH + 1),
            None,
            run_config(),
        ))
        .await
        .unwrap_err();
    assert_eq!(code(&refused), "invalid_message", "{refused}");
    assert_eq!(
        refusal(refused.object()),
        (
            json!("too_deep"),
            json!(100),
            json!(pointer("/task/input", 100))
        )
    );
    // Nothing was created: the run is unknown.
    let unknown = engine
        .result(&run_id("deep-input"), None)
        .await
        .unwrap_err();
    assert_eq!(code(&unknown), "not_found", "{unknown}");

    // `options` are free-form values too, with the pointer into the params of `start`.
    let mut options = run_config();
    options.controller.options = Some(deep_map(MAX_VALUE_DEPTH + 1));
    let refused = engine
        .start(start_params("deep-input", json!({}), None, options))
        .await
        .unwrap_err();
    assert_eq!(
        refusal(refused.object()),
        (
            json!("too_deep"),
            json!(100),
            json!(pointer("/config/controller/options/deep", 99))
        )
    );

    // 100 levels are accepted, and the same run ID is still free.
    let run = engine
        .start(start_params(
            "deep-input",
            nested(MAX_VALUE_DEPTH),
            None,
            run_config(),
        ))
        .await
        .unwrap()
        .run;
    assert_eq!(ended(&engine, &run).await.status, RunStatus::Completed);
    harness.check.assert_clean();
}

#[tokio::test]
async fn a_signal_or_a_response_too_deep_is_refused_where_it_enters() {
    let harness = Harness::new();
    let decide = FnController::new(|call: DecideCall| {
        let next = match &call.event {
            ControllerEvent::Start => json!({"type": "input", "prompt": "?"}),
            ControllerEvent::Input { result: Ok(value) } => {
                let signals: Vec<Value> = call
                    .signals
                    .iter()
                    .flatten()
                    .map(|signal| signal.input.clone())
                    .collect();
                if signals == [nested(MAX_VALUE_DEPTH)] {
                    json!({"type": "finish", "output": value})
                } else {
                    json!({"type": "fail", "error": {"code": "internal", "message": "the signal was lost"}})
                }
            }
            other => json!({"type": "fail", "error": {"code": "internal", "message": other.event_type()}}),
        };
        Ok(Decision::new(Map::new(), action(next)))
    })
    .with_capabilities(CapabilitySet::all());
    let engine = engine_for(&harness, decide, ScriptedProvider::new());
    let run = engine
        .start(start_params("deep-signal", json!({}), None, run_config()))
        .await
        .unwrap()
        .run;
    let waiting = settle(&engine, &run).await;
    assert_eq!(waiting.status, RunStatus::AwaitingInput);
    let request = waiting.pending[0].id().clone();

    let refused = engine
        .signal(&run, nested(MAX_VALUE_DEPTH + 1))
        .await
        .unwrap_err();
    assert_eq!(code(&refused), "invalid_message", "{refused}");
    assert_eq!(
        refusal(refused.object()),
        (json!("too_deep"), json!(100), json!(pointer("/input", 100)))
    );
    engine.signal(&run, nested(MAX_VALUE_DEPTH)).await.unwrap();

    let refused = engine
        .resolve(
            &run,
            &request,
            ResolveResponse::Input(InputResponse::new(nested(MAX_VALUE_DEPTH + 1))),
        )
        .await
        .unwrap_err();
    assert_eq!(code(&refused), "invalid_message", "{refused}");
    assert_eq!(
        refusal(refused.object()),
        (
            json!("too_deep"),
            json!(100),
            json!(pointer("/response/value", 100))
        )
    );
    engine
        .resolve(
            &run,
            &request,
            ResolveResponse::Input(InputResponse::new(nested(MAX_VALUE_DEPTH))),
        )
        .await
        .unwrap();

    let result = ended(&engine, &run).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(result.output, Some(nested(MAX_VALUE_DEPTH)));
    harness.check.assert_clean();
}

// ---------------------------------------------------------------------------------------------
// Where values enter from a controller

#[tokio::test]
async fn state_112_levels_is_accepted_113_refused() {
    let harness = Harness::new();
    let mut state = Map::new();
    state.insert("s".to_owned(), nested(MAX_STATE_DEPTH - 1));
    let finish = action(json!({"type": "finish", "output": 1}));
    let accepted = run_first(&harness, "state-112", Decision::new(state, finish.clone())).await;
    assert_eq!(accepted.status, RunStatus::Completed, "{accepted:?}");

    let mut state = Map::new();
    state.insert("s".to_owned(), nested(MAX_STATE_DEPTH));
    let refused = run_first(&harness, "state-113", Decision::new(state, finish)).await;
    assert_eq!(refused.status, RunStatus::Failed, "{refused:?}");
    let cause = controller_cause(&refused);
    assert_eq!(cause.code, ErrorCode::InvalidMessage, "{cause:?}");
    assert_eq!(
        refusal(&cause),
        (
            json!("too_deep"),
            json!(112),
            json!(pointer("/state/s", 111))
        )
    );
    harness.check.assert_clean();
}

#[tokio::test]
async fn every_value_of_a_decision_is_checked_with_its_path() {
    let harness = Harness::new();
    let cases = [
        (
            json!({"type": "tool", "name": "deep", "args": {"v": nested(MAX_VALUE_DEPTH)}}),
            None,
            pointer("/action/args/v", 99),
        ),
        (
            json!({"type": "finish", "output": nested(MAX_VALUE_DEPTH + 1)}),
            None,
            pointer("/action/output", 100),
        ),
        (
            json!({"type": "fail", "error": {"code": "internal", "message": "no", "data": {"trace": nested(MAX_VALUE_DEPTH)}}}),
            None,
            pointer("/action/error/data/trace", 99),
        ),
        (
            json!({"type": "finish", "output": 1}),
            Some(nested(MAX_VALUE_DEPTH + 1)),
            pointer("/emit/0/data", 100),
        ),
        // The schema of an `input` action travels in `input.requested` and in `pending`.
        (
            json!({"type": "input", "prompt": "?", "schema": deep_schema(MAX_VALUE_DEPTH + 1)}),
            None,
            pointer("/action/schema/x_deep", 99),
        ),
        // As deep as a decide reply may carry it (the reply then nests 127 levels): in an
        // `events` page, `input.requested` would nest 129.
        (
            json!({"type": "input", "prompt": "?", "schema": deep_schema(125)}),
            None,
            pointer("/action/schema/x_deep", 99),
        ),
    ];
    for (index, (next, emit, path)) in cases.into_iter().enumerate() {
        let mut decision = Decision::new(Map::new(), action(next));
        if let Some(data) = emit {
            decision.emit = Some(vec![serde_json::from_value(
                json!({"name": "x_deep", "data": data}),
            )
            .unwrap()]);
        }
        let result = run_first(&harness, &format!("decision-{index}"), decision).await;
        assert_eq!(result.status, RunStatus::Failed, "{result:?}");
        let cause = controller_cause(&result);
        assert_eq!(cause.code, ErrorCode::InvalidMessage, "{cause:?}");
        assert_eq!(
            refusal(&cause),
            (json!("too_deep"), json!(100), json!(path))
        );
    }

    // An error reply of the controller: its `data`.
    let engine = engine_for(
        &harness,
        FnController::new(|_call: DecideCall| {
            let mut error = ErrorObject::new(ErrorCode::Internal, "the controller broke");
            error.data = Some(deep_map(MAX_VALUE_DEPTH + 1));
            Err(error)
        }),
        ScriptedProvider::new(),
    );
    let run = engine
        .start(start_params("decide-error", json!({}), None, run_config()))
        .await
        .unwrap()
        .run;
    let result = ended(&engine, &run).await;
    let cause = controller_cause(&result);
    assert_eq!(cause.code, ErrorCode::InvalidMessage, "{cause:?}");
    assert_eq!(
        refusal(&cause),
        (
            json!("too_deep"),
            json!(100),
            json!(pointer("/error/data/deep", 99))
        )
    );
    harness.check.assert_clean();
}

/// The input of a child enters with the decision that spawns it: 100 levels reach the child and
/// come back, a deeper input fails the decision, naming the child, and creates no run.
#[tokio::test]
async fn a_childs_input_is_checked_where_it_is_spawned() {
    let harness = Harness::new();
    let parent = FnController::new(|call: DecideCall| {
        let next = match &call.event {
            ControllerEvent::Start => json!({"type": "spawn", "children": [
                {"key": "flat", "controller": "child", "input": 1},
                {"key": "deep", "controller": "child",
                    "input": nested(call.input["levels"].as_u64().unwrap() as usize)},
            ]}),
            ControllerEvent::Spawn { result: Ok(_) } => json!({"type": "join"}),
            ControllerEvent::Join { result: Ok(joined) } => {
                json!({"type": "finish", "output": joined.children[1].output})
            }
            other => panic!("unexpected {other:?}"),
        };
        Ok(Decision::new(Map::new(), action(next)))
    })
    .with_capabilities(CapabilitySet::all());
    let child = FnController::new(|call: DecideCall| {
        Ok(Decision::new(
            Map::new(),
            action(json!({"type": "finish", "output": call.input})),
        ))
    });
    let engine = harness
        .builder()
        .watch_ms(5)
        .children(ChildSettings::default())
        .controller("c", controller(parent))
        .controller("child", controller(child))
        .build()
        .unwrap();
    let spawning = |levels: usize| {
        let config = config(json!({"version": 1, "controller": {"kind": "builtin", "name": "c"}}));
        let run = format!("spawn-{levels}");
        let started = engine.start(start_params(&run, json!({"levels": levels}), None, config));
        async {
            let run = started.await.unwrap().run;
            ended(&engine, &run).await
        }
    };

    let fine = spawning(MAX_VALUE_DEPTH).await;
    assert_eq!(fine.status, RunStatus::Completed, "{fine:?}");
    assert_eq!(fine.output, Some(nested(MAX_VALUE_DEPTH)));

    for levels in [101, 105, 115, 123] {
        let result = spawning(levels).await;
        assert_eq!(result.status, RunStatus::Failed, "{levels}: {result:?}");
        let cause = controller_cause(&result);
        assert_eq!(cause.code, ErrorCode::InvalidMessage, "{levels}: {cause:?}");
        assert_eq!(
            refusal(&cause),
            (
                json!("too_deep"),
                json!(100),
                json!(pointer("/action/children/1/input", 100))
            )
        );
        for key in ["flat", "deep"] {
            let child = run_id(&format!("spawn-{levels}/1/{key}"));
            let error = engine.result(&child, None).await.unwrap_err();
            assert_eq!(error.code(), &ErrorCode::NotFound, "{child}");
        }
    }
    harness.check.assert_clean();
}

// ---------------------------------------------------------------------------------------------
// Where values enter from tools and models

#[tokio::test]
async fn a_tool_value_too_deep_fails_validation() {
    let harness = Harness::new();
    let call = |mode: &str, levels: usize| {
        Decision::new(
            Map::new(),
            action(
                json!({"type": "tool", "name": "deep", "args": {"mode": mode, "levels": levels}}),
            ),
        )
    };

    // Within the floor, the value is returned as it is.
    let fine = run_first(&harness, "tool-100", call("value", MAX_VALUE_DEPTH)).await;
    assert_eq!(fine.status, RunStatus::Completed, "{fine:?}");
    assert_eq!(fine.output, Some(nested(MAX_VALUE_DEPTH)));

    for (mode, path) in [
        ("value", pointer("/value", 100)),
        ("evidence", pointer("/evidence/0/data", 100)),
    ] {
        let result = run_first(&harness, &format!("tool-{mode}"), call(mode, 101)).await;
        assert_eq!(result.status, RunStatus::Completed, "{result:?}");
        let error: ErrorObject = serde_json::from_value(result.output.unwrap()).unwrap();
        assert_eq!(error.code, ErrorCode::ValidationFailed, "{error:?}");
        assert_eq!(error.data_member("stage"), Some(&json!("output")));
        assert_eq!(
            refusal(&error),
            (json!("too_deep"), json!(100), json!(path))
        );
    }

    // An error of the tool whose `data` is too deep: the same code, the error without its data
    // as the cause.
    let result = run_first(&harness, "tool-error", call("error", 101)).await;
    let error: ErrorObject = serde_json::from_value(result.output.unwrap()).unwrap();
    assert_eq!(error.code, ErrorCode::ToolFailed, "{error:?}");
    assert_eq!(
        refusal(&error),
        (
            json!("too_deep"),
            json!(100),
            json!(pointer("/data/deep", 99))
        )
    );
    let cause = error.cause().unwrap();
    assert_eq!(
        (cause.message.as_str(), cause.data),
        ("the tool broke", None)
    );
    harness.check.assert_clean();
}

/// A context builder whose error carries `data` as deep as its arguments ask.
struct DeepBuilder;

#[async_trait]
impl ContextBuilder for DeepBuilder {
    async fn assemble(&self, request: ContextRequest) -> Result<AssembledContext, ErrorObject> {
        let levels = request.args["levels"].as_u64().unwrap() as usize;
        let mut error = ErrorObject::new(ErrorCode::Internal, "the builder broke");
        error.data = Some(deep_map(levels));
        Err(error)
    }
}

/// The `data` of a context builder's error is bounded as that of a model adapter's: the model
/// call fails with the error without its data as the cause.
#[tokio::test]
async fn a_context_builders_error_too_deep_is_the_cause_without_its_data() {
    let harness = Harness::new();
    let mut config = run_config();
    config.context = Some(serde_json::from_value(json!({"builder": "deep"})).unwrap());
    for levels in [MAX_VALUE_DEPTH, MAX_VALUE_DEPTH + 1, 125] {
        let engine = harness
            .builder()
            .controller(
                "c",
                controller(FnController::new(first_then_finish(Decision::new(
                    Map::new(),
                    action(json!({"type": "model", "name": "coder", "args": {"levels": levels}})),
                )))),
            )
            .tool(tool(deep_tool()))
            .model_provider("scripted", Arc::new(ScriptedProvider::new()))
            .context_builder("deep", Arc::new(DeepBuilder))
            .build()
            .unwrap();
        let run = format!("builder-{levels}");
        let run = engine
            .start(start_params(&run, json!({}), None, config.clone()))
            .await
            .unwrap()
            .run;
        ended(&engine, &run).await;
        let failed = all_events(&engine, &run)
            .await
            .into_iter()
            .find(|event| event["type"] == "model.failed")
            .expect("the model call failed");
        let error: ErrorObject = serde_json::from_value(failed["error"].clone()).unwrap();
        if levels == MAX_VALUE_DEPTH {
            assert_eq!(error.code, ErrorCode::Internal, "{error:?}");
            assert_eq!(error.data, Some(deep_map(levels)));
            continue;
        }
        assert_eq!(error.code, ErrorCode::ModelFailed, "{error:?}");
        assert_eq!(
            refusal(&error),
            (
                json!("too_deep"),
                json!(100),
                json!(pointer("/data/deep", 99))
            )
        );
        let cause = error.cause().unwrap();
        assert_eq!(
            (cause.code, cause.message.as_str(), cause.data),
            (ErrorCode::Internal, "the builder broke", None)
        );
    }
    harness.check.assert_clean();
}

#[tokio::test]
async fn a_model_value_too_deep_fails_validation() {
    let harness = Harness::new();
    let engine = engine_for(
        &harness,
        FnController::new(first_then_finish(Decision::new(
            Map::new(),
            action(json!({"type": "model", "name": "coder", "args": {}})),
        ))),
        ScriptedProvider::new().respond_value("coder", nested(MAX_VALUE_DEPTH + 1)),
    );
    let run = engine
        .start(start_params("model-deep", json!({}), None, run_config()))
        .await
        .unwrap()
        .run;
    let result = ended(&engine, &run).await;
    let error: ErrorObject = serde_json::from_value(result.output.unwrap()).unwrap();
    assert_eq!(error.code, ErrorCode::ValidationFailed, "{error:?}");
    assert_eq!(error.data_member("stage"), Some(&json!("output")));
    assert_eq!(
        refusal(&error),
        (json!("too_deep"), json!(100), json!(pointer("/value", 100)))
    );

    // An error of the provider whose `data` is too deep: `model_failed`, the error without its
    // data as the cause.
    let mut broken = ErrorObject::new(ErrorCode::ModelFailed, "the provider broke");
    broken.data = Some(deep_map(MAX_VALUE_DEPTH + 1));
    let engine = engine_for(
        &harness,
        FnController::new(first_then_finish(Decision::new(
            Map::new(),
            action(json!({"type": "model", "name": "coder", "args": {}})),
        ))),
        ScriptedProvider::new().respond("coder", ScriptedResponse::error(broken)),
    );
    let run = engine
        .start(start_params("model-error", json!({}), None, run_config()))
        .await
        .unwrap()
        .run;
    let result = ended(&engine, &run).await;
    let error: ErrorObject = serde_json::from_value(result.output.unwrap()).unwrap();
    assert_eq!(error.code, ErrorCode::ModelFailed, "{error:?}");
    assert_eq!(
        refusal(&error),
        (
            json!("too_deep"),
            json!(100),
            json!(pointer("/data/deep", 99))
        )
    );
    let cause = error.cause().unwrap();
    assert_eq!(
        (cause.message.as_str(), cause.data),
        ("the provider broke", None)
    );
    harness.check.assert_clean();
}

// ---------------------------------------------------------------------------------------------
// The property behind the rule

/// Records every message the engine produces, and checks it against the schemas.
struct Recorder {
    check: Arc<SchemaCheck>,
    seen: Mutex<Vec<(MessageKind, Value)>>,
}

impl Tap for Recorder {
    fn message(&self, kind: MessageKind, message: &Value) {
        self.check.message(kind, message);
        self.seen.lock().unwrap().push((kind, message.clone()));
    }
}

/// The messages a message is carried in: itself, and for an event its notification and a page
/// of `events`; for a decide or invoke request, the remote-worker `lease` that hands it out.
fn carriers(kind: MessageKind, message: &Value) -> Vec<Value> {
    let mut carriers = vec![message.clone()];
    match kind {
        MessageKind::Event => {
            carriers.push(json!({"v": 1, "op": "event", "sub": "s_1", "event": message}));
            carriers.push(json!({"v": 1, "id": "h_1", "result": {"events": [message], "next": 1, "status": "running", "done": false}}));
        }
        MessageKind::DecideRequest | MessageKind::InvokeRequest => {
            carriers.push(json!({"v": 1, "id": "h_1", "result": {"lease": "l_1", "expires_in_ms": 1000, "request": message}}));
        }
        _ => {}
    }
    carriers
}

#[tokio::test]
async fn a_delta_too_deep_is_dropped_and_its_events_stay_within_the_limit() {
    // A stream item may carry a delta as deep as its line allows; the ephemeral event derived
    // from it wraps it in more levels. Deltas within the floor are forwarded, deeper ones are
    // dropped (the call goes on).
    let harness = Harness::new();
    let recorder = Arc::new(Recorder {
        check: harness.check.clone(),
        seen: Mutex::new(Vec::new()),
    });
    let decide = FnController::new(move |call: DecideCall| {
        let next = match &call.event {
            ControllerEvent::Start => json!({"type": "tool", "name": "deep",
                "args": {"mode": "progress", "levels": MAX_VALUE_DEPTH}}),
            ControllerEvent::Tool { result: Ok(_), .. } => {
                json!({"type": "model", "name": "coder", "args": {}})
            }
            ControllerEvent::Model {
                result: Ok(value), ..
            } => {
                json!({"type": "finish", "output": value})
            }
            other => {
                json!({"type": "fail", "error": {"code": "internal", "message": other.event_type()}})
            }
        };
        Ok(Decision::new(Map::new(), action(next)))
    });
    let provider = ScriptedProvider::new().respond(
        "coder",
        ScriptedResponse::value(json!("done")).streaming(vec![
            nested(MAX_VALUE_DEPTH),
            nested(MAX_VALUE_DEPTH + 1),
            // As deep as a stream item's line may carry it.
            nested(MAX_NESTING_DEPTH - 1),
        ]),
    );
    let engine = harness
        .builder()
        .tap(recorder.clone())
        .controller("c", controller(decide))
        .tool(tool(deep_tool()))
        .model_provider("scripted", Arc::new(provider))
        .build()
        .unwrap();
    let run = engine
        .start(start_params("deltas", json!({}), None, run_config()))
        .await
        .unwrap()
        .run;
    let result = ended(&engine, &run).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(result.output, Some(json!("done")));

    let seen = recorder.seen.lock().unwrap().clone();
    let deltas = |kind: &str| -> Vec<usize> {
        seen.iter()
            .filter(|(seen, message)| *seen == MessageKind::Event && message["type"] == kind)
            .map(|(_, message)| depth(&message["delta"]))
            .collect()
    };
    // The delta at the floor is forwarded; the deeper ones are dropped.
    assert_eq!(deltas("tool.progress"), [MAX_VALUE_DEPTH]);
    assert_eq!(deltas("model.delta"), [MAX_VALUE_DEPTH]);
    for (kind, message) in &seen {
        for carrier in carriers(*kind, message) {
            let levels = depth(&carrier);
            assert!(
                levels <= MAX_NESTING_DEPTH,
                "a {kind:?} {} carrier nests {levels} levels",
                message["type"]
            );
        }
    }
    harness.check.assert_clean();
}

#[tokio::test]
async fn a_100_level_value_survives_every_derived_message() {
    let harness = Harness::new();
    let recorder = Arc::new(Recorder {
        check: harness.check.clone(),
        seen: Mutex::new(Vec::new()),
    });
    let decide = FnController::new(move |call: DecideCall| {
        let args = |mode: &str| json!({"mode": mode, "levels": MAX_VALUE_DEPTH, "v": nested(MAX_VALUE_DEPTH - 1)});
        let next = match &call.event {
            ControllerEvent::Start => json!({"type": "tool", "name": "deep", "args": args("value")}),
            ControllerEvent::Tool { result: Ok(output), .. } if output.evidence.is_none() => {
                json!({"type": "tool", "name": "deep", "args": args("evidence")})
            }
            ControllerEvent::Tool { result: Ok(_), .. } => {
                json!({"type": "tool", "name": "deep", "args": args("error")})
            }
            ControllerEvent::Tool { result: Err(_), .. } => {
                json!({"type": "model", "name": "coder", "args": {"v": nested(MAX_VALUE_DEPTH - 1)}})
            }
            ControllerEvent::Model { .. } => {
                json!({"type": "input", "prompt": "?", "schema": deep_schema(MAX_VALUE_DEPTH)})
            }
            ControllerEvent::Input { result: Ok(value) } => {
                json!({"type": "finish", "output": value})
            }
            other => json!({"type": "fail", "error": {"code": "internal", "message": other.event_type()}}),
        };
        // The deepest state a controller may keep.
        let mut state = Map::new();
        state.insert("s".to_owned(), nested(MAX_STATE_DEPTH - 1));
        let mut decision = Decision::new(state, action(next));
        decision.emit = Some(vec![serde_json::from_value(
            json!({"name": "x_deep", "data": nested(MAX_VALUE_DEPTH)}),
        )
        .unwrap()]);
        Ok(decision)
    })
    .with_capabilities(CapabilitySet::all());
    let engine = harness
        .builder()
        .tap(recorder.clone())
        .controller("c", controller(decide))
        .tool(tool(deep_tool()))
        .model_provider(
            "scripted",
            Arc::new(ScriptedProvider::new().respond_value("coder", nested(MAX_VALUE_DEPTH))),
        )
        .build()
        .unwrap();
    let run = engine
        .start(start_params(
            "derived",
            nested(MAX_VALUE_DEPTH),
            None,
            run_config(),
        ))
        .await
        .unwrap()
        .run;
    let waiting = settle(&engine, &run).await;
    assert_eq!(waiting.status, RunStatus::AwaitingInput, "{waiting:?}");
    engine.signal(&run, nested(MAX_VALUE_DEPTH)).await.unwrap();
    let request = waiting.pending[0].id().clone();
    engine
        .resolve(
            &run,
            &request,
            ResolveResponse::Input(InputResponse::new(nested(MAX_VALUE_DEPTH))),
        )
        .await
        .unwrap();
    let result = ended(&engine, &run).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(result.output, Some(nested(MAX_VALUE_DEPTH)));
    // Read every event once more, as a host replaying the run does.
    let events = all_events(&engine, &run).await;
    for (kind, times) in [
        ("tool.completed", 2),
        ("tool.failed", 1),
        ("model.completed", 1),
        ("input.resolved", 1),
        ("signal.accepted", 1),
        ("evidence.recorded", 1),
        ("custom", 6),
    ] {
        assert_eq!(count(&events, kind), times, "{kind}: {:?}", types(&events));
    }

    let seen = recorder.seen.lock().unwrap().clone();
    let mut deepest = 0;
    for (kind, message) in &seen {
        for carrier in carriers(*kind, message) {
            let text = serde_json::to_string(&carrier).unwrap();
            if let Err(error) = parse_text(&text) {
                panic!("a {kind:?} message does not parse: {error:?}");
            }
            deepest = deepest.max(depth(&carrier));
        }
    }
    assert!(deepest <= MAX_NESTING_DEPTH);
    // The test means something only if the deepest values travelled: the state in a decide
    // request handed out by a lease.
    assert!(
        deepest > MAX_STATE_DEPTH + 2,
        "the deepest message has {deepest} levels"
    );
    for kind in [
        MessageKind::DecideRequest,
        MessageKind::InvokeRequest,
        MessageKind::InvokeReply,
        MessageKind::Event,
    ] {
        assert!(seen.iter().any(|(seen, _)| *seen == kind), "no {kind:?}");
    }
    harness.check.assert_clean();
}
