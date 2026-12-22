//! What a run's extensions see and return (revision 1.4, section 7.9): observers a resolver serves
//! for one run, and the checks of an assembled context (`context.items`, a chat request that
//! stays one).

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use reins_core::context::{AssembledContext, ContextBuilder, ContextRequest};
use reins_core::controller::{DecideCall, Decision, FnController};
use reins_core::engine::Engine;
use reins_core::extensions::{Extensions, RunInfo};
use reins_core::model::{ScriptedProvider, ScriptedResponse};
use reins_core::observer::{FnObserver, Observer};
use reins_core::store::Store;
use reins_core::tool::{ScriptedTool, ToolOutput};
use reins_protocol::common::{EffectClass, RunStatus};
use reins_protocol::controller::{Action, ControllerEvent};
use reins_protocol::events::{ContextItem, Event};
use reins_protocol::host::ResultResult;
use reins_protocol::ident::{Name, RunId};
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::{json, Map, Value};
use support::*;

fn action(value: Value) -> Action {
    serde_json::from_value(value).unwrap()
}

/// Ask the role `coder` with `input.args`; finish with the value, fail with the error as
/// `data.cause`.
fn asking(call: DecideCall) -> Result<Decision, ErrorObject> {
    let next = match &call.event {
        ControllerEvent::Start => {
            json!({"type": "model", "name": "coder", "args": call.input["args"]})
        }
        ControllerEvent::Model {
            result: Ok(value), ..
        } => json!({"type": "finish", "output": value}),
        ControllerEvent::Model {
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

fn chat(text: &str) -> Value {
    json!({"messages": [{"role": "user", "content": text}]})
}

/// Records every event it sees, serialized.
#[derive(Default)]
struct Seen(Mutex<Vec<Value>>);

impl Seen {
    fn observer(self: &Arc<Self>) -> Arc<dyn Observer> {
        let seen = self.clone();
        Arc::new(FnObserver(move |event: &Event| {
            seen.0
                .lock()
                .unwrap()
                .push(serde_json::to_value(event).unwrap());
        }))
    }

    fn events(&self) -> Vec<Value> {
        self.0.lock().unwrap().clone()
    }

    fn runs(&self) -> Vec<String> {
        let mut runs: Vec<String> = self
            .events()
            .iter()
            .map(|event| event["run"].as_str().unwrap().to_owned())
            .collect();
        runs.dedup();
        runs
    }
}

// ---------------------------------------------------------------------------------------------
// Observers of one run

/// Serves an observer for the run `watched` only, and refuses the observers of the run `refused`.
struct Watching {
    seen: Arc<Seen>,
    asked: Mutex<Vec<String>>,
}

#[async_trait]
impl Extensions for Watching {
    async fn observers(
        &self,
        run: RunInfo<'_>,
    ) -> Result<Vec<(Name, Arc<dyn Observer>)>, ErrorObject> {
        self.asked.lock().unwrap().push(run.run.to_string());
        match run.run.as_str() {
            "watched" => Ok(vec![(
                Name::new("telemetry").unwrap(),
                self.seen.observer(),
            )]),
            "refused" => Err(ErrorObject::new(
                ErrorCode::Internal,
                "the telemetry worker is gone",
            )),
            _ => Ok(Vec::new()),
        }
    }
}

#[tokio::test]
async fn observers_from_extensions_receive_only_their_runs_events() {
    let harness = Harness::new();
    let own = Arc::new(Seen::default());
    let everything = Arc::new(Seen::default());
    let watching = Arc::new(Watching {
        seen: own.clone(),
        asked: Mutex::default(),
    });
    let secret = "the answer is in the payload";
    let engine = harness
        .builder()
        .controller("c", controller(FnController::new(asking)))
        .model_provider(
            "p",
            provider(&[
                ("coder", json!({"text": secret})),
                ("coder", json!({"text": secret})),
            ]),
        )
        .observer(everything.observer())
        .extensions(watching.clone())
        .build()
        .unwrap();
    let (watched, result) = run(&engine, "watched", json!({"args": chat("?")}), json!({})).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    let (_, result) = run(&engine, "other", json!({"args": chat("?")}), json!({})).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");

    assert_eq!(*watching.asked.lock().unwrap(), ["watched", "other"]);
    // The run's observer saw its run only, and all of it.
    assert_eq!(own.runs(), ["watched"]);
    let durable = all_events(&engine, &watched).await;
    let seen = own.events();
    assert_eq!(seen.len(), durable.len());
    assert_eq!(types(&seen), types(&durable));
    // Redacted exactly as the engine's own observers see the run.
    let engine_view: Vec<Value> = everything
        .events()
        .into_iter()
        .filter(|event| event["run"] == "watched")
        .collect();
    assert_eq!(seen, engine_view);
    assert!(!Value::Array(seen).to_string().contains(secret));
    assert_eq!(everything.runs(), ["watched", "other"]);
}

/// Section 7.9: a run's observer receives the run's events "exactly as the host's event stream
/// carries them", and never ephemeral deltas. The engine's own observers do get them.
#[tokio::test]
async fn observers_of_one_run_never_receive_deltas() {
    let harness = Harness::new();
    let own = Arc::new(Seen::default());
    let everything = Arc::new(Seen::default());
    let watching = Arc::new(Watching {
        seen: own.clone(),
        asked: Mutex::default(),
    });
    let streaming = ScriptedProvider::new().respond(
        "coder",
        ScriptedResponse::value(json!({"text": "done"}))
            .streaming(vec![json!({"text": "do"}), json!({"text": "ne"})]),
    );
    let engine = harness
        .builder()
        .controller("c", controller(FnController::new(asking)))
        .model_provider("p", Arc::new(streaming))
        .observer(everything.observer())
        .extensions(watching)
        .build()
        .unwrap();
    let (watched, result) = run(&engine, "watched", json!({"args": chat("?")}), json!({})).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    // The provider streamed: the engine's own observer saw both deltas.
    assert_eq!(count(&everything.events(), "model.delta"), 2);
    // The run's observer saw the durable events and nothing else.
    let seen = own.events();
    assert_eq!(count(&seen, "model.delta"), 0);
    let durable = all_events(&engine, &watched).await;
    assert_eq!(types(&seen), types(&durable));
}

#[tokio::test]
async fn observers_that_cannot_be_served_refuse_start() {
    let harness = Harness::new();
    let watching = Arc::new(Watching {
        seen: Arc::default(),
        asked: Mutex::default(),
    });
    let engine = harness
        .builder()
        .controller("c", controller(FnController::new(asking)))
        .model_provider("p", provider(&[("coder", json!({}))]))
        .extensions(watching)
        .build()
        .unwrap();
    let error = engine
        .start(start_params(
            "refused",
            json!({"args": chat("?")}),
            None,
            run_config(json!({})),
        ))
        .await
        .unwrap_err()
        .into_object();
    assert_eq!(error.code, ErrorCode::ValidationFailed, "{error:?}");
    assert_eq!(error.data_member("stage").unwrap(), "config");
    assert_eq!(
        error.data_member("cause").unwrap()["code"],
        "internal",
        "{error:?}"
    );
    assert!(harness
        .store
        .load(&run_id("refused"))
        .await
        .unwrap()
        .is_none());
}

/// Serves an observer at the first activation and fails at every later one.
struct Flaky {
    seen: Arc<Seen>,
    calls: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl Extensions for Flaky {
    async fn observers(
        &self,
        _run: RunInfo<'_>,
    ) -> Result<Vec<(Name, Arc<dyn Observer>)>, ErrorObject> {
        if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            Ok(vec![(
                Name::new("telemetry").unwrap(),
                self.seen.observer(),
            )])
        } else {
            Err(ErrorObject::new(
                ErrorCode::Internal,
                "the telemetry worker is gone",
            ))
        }
    }
}

/// Calls `deploy`, then finishes.
fn deploying(call: DecideCall) -> Result<Decision, ErrorObject> {
    let next = match &call.event {
        ControllerEvent::Start => json!({"type": "tool", "name": "deploy", "args": {}}),
        ControllerEvent::Tool { result: Ok(_), .. } => json!({"type": "finish", "output": "done"}),
        other => {
            json!({"type": "fail", "error": {"code": "internal", "message": format!("unexpected {}", other.event_type())}})
        }
    };
    Ok(Decision::new(Map::new(), action(next)))
}

/// Section 7.9 and the resolver's contract: observers are strict at start and lenient at a
/// recovery, where one that cannot be served is skipped and the run goes on.
#[tokio::test]
async fn observers_that_cannot_be_served_at_recovery_are_skipped() {
    let harness = Harness::new();
    let seen = Arc::new(Seen::default());
    let flaky = Arc::new(Flaky {
        seen: seen.clone(),
        calls: Default::default(),
    });
    let deploy = Arc::new(
        ScriptedTool::new("deploy", vec![EffectClass::Net], true)
            .then(ToolOutput::new(json!({"deployed": true})))
            .crash_after_effect(1),
    );
    let first = harness
        .builder()
        .controller("c", controller(FnController::new(deploying)))
        .tool(deploy.clone())
        .extensions(flaky.clone())
        .build()
        .unwrap();
    let config = config(json!({
        "version": 1,
        "controller": {"kind": "builtin", "name": "c"},
        "tools": ["deploy"],
        "policy": {"default": "allow"},
        "grants": ["net"]
    }));
    let run = first
        .start(start_params("flaky", json!({}), None, config))
        .await
        .unwrap()
        .run;
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        deploy.crashed().notified(),
    )
    .await
    .expect("the tool crashed the engine");
    drop(first);
    harness.clock.advance(61_000);
    let second = harness
        .builder()
        .controller("c", controller(FnController::new(deploying)))
        .tool(Arc::new(
            ScriptedTool::new("deploy", vec![EffectClass::Net], true)
                .then(ToolOutput::new(json!({"deployed": true}))),
        ))
        .extensions(flaky.clone())
        .build()
        .unwrap();
    assert_eq!(second.recover_all().await.unwrap(), vec![run.clone()]);
    assert_eq!(ended(&second, &run).await.status, RunStatus::Completed);
    assert_eq!(flaky.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    // The observer of the first activation saw its events; nothing was served after the recovery.
    let seen = types(&seen.events());
    assert_eq!(seen.first().map(String::as_str), Some("run.started"));
    assert!(!seen.iter().any(|kind| kind == "run.completed"), "{seen:?}");
}

// ---------------------------------------------------------------------------------------------
// The assembled context

/// A builder that returns `items` candidate items and, when `flatten`, the messages as one
/// string.
struct Serving {
    items: usize,
    flatten: bool,
}

#[async_trait]
impl ContextBuilder for Serving {
    async fn assemble(&self, request: ContextRequest) -> Result<AssembledContext, ErrorObject> {
        let mut args = request.args;
        if self.flatten {
            args.insert("messages".into(), json!("user: ?"));
        }
        let items = (0..self.items)
            .map(|index| ContextItem {
                source: Name::new("file").unwrap(),
                reference: Some(format!("src/{index}.rs")),
                bytes: 1,
                tokens: None,
                selected: index == 0,
                reason: None,
            })
            .collect();
        Ok(AssembledContext {
            args,
            items,
            tokens: None,
        })
    }
}

fn serving_engine(
    harness: &Harness,
    builder: Serving,
    items: usize,
) -> (Engine, Arc<ScriptedProvider>) {
    let provider = provider(&[
        ("coder", json!({"text": "ok"})),
        ("coder", json!({"text": "ok"})),
    ]);
    let engine = harness
        .builder()
        .controller("c", controller(FnController::new(asking)))
        .model_provider("p", provider.clone())
        .context_builder("served", Arc::new(builder))
        .context_items(items)
        .build()
        .unwrap();
    (engine, provider)
}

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

#[tokio::test]
async fn served_builder_items_are_checked() {
    let harness = Harness::new();
    let (engine, provider) = serving_engine(
        &harness,
        Serving {
            items: 4,
            flatten: false,
        },
        3,
    );
    assert_eq!(engine.context_items(), 3);
    let served = json!({"context": {"builder": "served"}});
    let (many, result) = run(&engine, "many", json!({"args": chat("?")}), served.clone()).await;
    let error = cause(&result);
    assert_eq!(error["code"], "model_failed", "{error}");
    let cause = &error["data"]["cause"];
    assert_eq!(cause["code"], "validation_failed");
    assert_eq!(cause["data"]["stage"], "output");
    assert_eq!(cause["data"]["path"], "/items");
    assert_eq!(cause["data"]["reason"], "too_many");
    assert_eq!(cause["data"]["limit"], 3);
    assert_eq!(cause["data"]["bound"], "context.items");
    assert_eq!(cause["data"]["size"], 4);
    assert!(provider.calls().is_empty());
    let events = all_events(&engine, &many).await;
    assert_eq!(count(&events, "context.assembled"), 0);
    assert_eq!(count(&events, "model.started"), 0);

    // At the bound, the call goes ahead.
    let (engine, provider) = serving_engine(
        &harness,
        Serving {
            items: 3,
            flatten: false,
        },
        3,
    );
    let (enough, result) = run(&engine, "enough", json!({"args": chat("?")}), served).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(provider.calls().len(), 1);
    let events = all_events(&engine, &enough).await;
    let assembled = events
        .iter()
        .find(|event| event["type"] == "context.assembled")
        .unwrap();
    assert_eq!(assembled["items"].as_array().unwrap().len(), 3);

    // The setting is clamped into its bounds.
    let bounds = |items: usize| {
        Engine::builder()
            .context_items(items)
            .build()
            .unwrap()
            .context_items()
    };
    assert_eq!((bounds(0), bounds(usize::MAX)), (1, 65_536));
    assert_eq!(Engine::builder().build().unwrap().context_items(), 4_096);
}

#[tokio::test]
async fn assembled_chat_request_must_stay_canonical() {
    let harness = Harness::new();
    let (engine, provider) = serving_engine(
        &harness,
        Serving {
            items: 1,
            flatten: true,
        },
        4_096,
    );
    let served = json!({"context": {"builder": "served"}});
    let (_, result) = run(&engine, "flat", json!({"args": chat("?")}), served.clone()).await;
    let error = cause(&result);
    assert_eq!(error["code"], "model_failed", "{error}");
    let cause = &error["data"]["cause"];
    assert_eq!(cause["code"], "validation_failed");
    assert_eq!(cause["data"]["stage"], "output");
    assert_eq!(cause["data"]["path"], "/args");
    assert!(provider.calls().is_empty());

    // Arguments that were not a chat request to begin with are the provider's business.
    let (_, result) = run(&engine, "free", json!({"args": {"prompt": "?"}}), served).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(provider.calls().len(), 1);
}

// ---------------------------------------------------------------------------------------------
// The deadline a builder is given

/// A builder that records the deadline of every request and returns the args unchanged.
#[derive(Default)]
struct Timed(Mutex<Vec<Option<u64>>>);

#[async_trait]
impl ContextBuilder for Timed {
    async fn assemble(&self, request: ContextRequest) -> Result<AssembledContext, ErrorObject> {
        self.0.lock().unwrap().push(request.deadline_ms);
        Ok(AssembledContext {
            args: request.args,
            items: Vec::new(),
            tokens: None,
        })
    }
}

/// The request carries what remains of the model call's deadline when the builder is asked
/// (section 7.9): the role's `model_ms`, or what the run's `budget.max_elapsed_ms` leaves when
/// that is less. Here the first decision takes 1.5 s, so a 5 s budget leaves 3.5 s; a served
/// builder is sent no more than that.
#[tokio::test]
async fn the_builder_is_given_what_remains_of_the_model_calls_deadline() {
    let harness = Harness::new();
    let timed = Arc::new(Timed::default());
    let clock = harness.clock.clone();
    let slow = move |call: DecideCall| {
        if matches!(call.event, ControllerEvent::Start) {
            clock.advance(1_500);
        }
        asking(call)
    };
    let engine = harness
        .builder()
        .controller("c", controller(FnController::new(slow)))
        .model_provider(
            "p",
            provider(&[
                ("coder", json!({"text": "ok"})),
                ("coder", json!({"text": "ok"})),
            ]),
        )
        .context_builder("timed", timed.clone())
        .build()
        .unwrap();

    // No elapsed budget: the whole of the role's model_ms.
    let config = json!({"context": {"builder": "timed"}, "deadlines": {"model_ms": 90_000}});
    let (_, result) = run(&engine, "plain", json!({"args": chat("?")}), config).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");

    // An elapsed budget of 5 s, 1.5 s of it spent deciding: 3.5 s remain.
    let config = json!({
        "context": {"builder": "timed"},
        "deadlines": {"model_ms": 90_000},
        "budget": {"max_elapsed_ms": 5_000},
    });
    let (_, result) = run(&engine, "budgeted", json!({"args": chat("?")}), config).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");

    assert_eq!(*timed.0.lock().unwrap(), vec![Some(90_000), Some(3_500)]);
}

/// Counts its calls, and fails when `broken`.
struct Counting {
    calls: Arc<AtomicUsize>,
    broken: bool,
}

#[async_trait]
impl ContextBuilder for Counting {
    async fn assemble(&self, request: ContextRequest) -> Result<AssembledContext, ErrorObject> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.broken {
            return Err(ErrorObject::new(ErrorCode::ModelFailed, "no context"));
        }
        Ok(AssembledContext {
            args: request.args,
            items: Vec::new(),
            tokens: None,
        })
    }
}

/// A fallback replaces a provider that failed (section 7.7), not a context builder that did.
#[tokio::test]
async fn a_builder_that_fails_tries_no_fallback() {
    let config = json!({
        "context": {"builder": "counting"},
        "models": {"coder": {"provider": "p", "fallback": [{"provider": "q"}]}},
    });
    for (broken, asked) in [(true, (1, 0, 0)), (false, (2, 1, 1))] {
        let harness = Harness::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let failing = Arc::new(ScriptedProvider::new().respond(
            "coder",
            ScriptedResponse::error(ErrorObject::new(ErrorCode::ModelFailed, "p is down")),
        ));
        let other = provider(&[("coder", json!({"text": "ok"}))]);
        let builder = Counting {
            calls: calls.clone(),
            broken,
        };
        let engine = harness
            .builder()
            .controller("c", controller(FnController::new(asking)))
            .model_provider("p", failing.clone())
            .model_provider("q", other.clone())
            .context_builder("counting", Arc::new(builder))
            .build()
            .unwrap();
        let (_, result) = run(&engine, "r", json!({"args": chat("?")}), config.clone()).await;
        let status = if broken {
            assert_eq!(cause(&result)["message"], "no context");
            RunStatus::Failed
        } else {
            RunStatus::Completed
        };
        assert_eq!(result.status, status, "{result:?}");
        let seen = (
            calls.load(Ordering::SeqCst),
            failing.calls().len(),
            other.calls().len(),
        );
        assert_eq!(seen, asked, "broken: {broken}");
    }
}
