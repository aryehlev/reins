//! What a run tells its controller (section 6.1, revision 1.4): `run_info` on every decide
//! request of a run that negotiated it, run-aware controller factories, and the bound
//! `controllers.run_info_bytes`.

mod support;

use std::sync::{Arc, Mutex};

use reins_core::controller::{
    ControllerSetup, DecideCall, Decision, FnController, RunControllerFactory,
};
use reins_core::engine::{ChildSettings, Engine, EngineBuilder};
use reins_core::model::ScriptedProvider;
use reins_core::store::Store;
use reins_core::tool::{ScriptedTool, ToolOutput};
use reins_core::wire::{MessageKind, SchemaCheck, Tap};
use reins_protocol::capability::{Capability, CapabilitySet};
use reins_protocol::common::{ChatFeature, ChatFeatureSet, EffectClass, RunStatus};
use reins_protocol::controller::{Action, ControllerEvent, RunInfo};
use reins_protocol::ErrorObject;
use serde_json::{json, Map, Value};
use support::*;

/// The decide requests the engine sends, each also checked against the schemas.
#[derive(Default)]
struct Requests {
    check: SchemaCheck,
    decide: Mutex<Vec<Value>>,
}

impl Tap for Requests {
    fn message(&self, kind: MessageKind, message: &Value) {
        self.check.message(kind, message);
        if matches!(kind, MessageKind::DecideRequest) {
            self.decide.lock().unwrap().push(message.clone());
        }
    }
}

fn action(value: Value) -> Action {
    serde_json::from_value(value).unwrap()
}

fn with_run_info() -> CapabilitySet {
    CapabilitySet::base().with(Capability::RunInfo)
}

/// Finish at once, keeping the `run_info` of every call.
fn recording(seen: Arc<Mutex<Vec<Option<Arc<RunInfo>>>>>) -> FnController {
    FnController::new(move |call: DecideCall| {
        seen.lock().unwrap().push(call.run_info.clone());
        Ok(Decision::new(
            Map::new(),
            action(json!({"type": "finish", "output": {}})),
        ))
    })
}

fn named_tool(name: &str) -> ScriptedTool {
    ScriptedTool::new(name, vec![EffectClass::FsRead], true).then(ToolOutput::new(json!({})))
}

fn base_config(extra: Value) -> reins_protocol::config::RunConfig {
    let mut value = json!({"version": 1, "controller": {"kind": "builtin", "name": "c"}});
    for (key, member) in extra.as_object().unwrap() {
        value[key] = member.clone();
    }
    config(value)
}

fn names(info: &RunInfo) -> Vec<String> {
    info.tools
        .iter()
        .map(|spec| spec.name.to_string())
        .collect()
}

fn features(set: &[ChatFeature]) -> ChatFeatureSet {
    set.iter().copied().collect()
}

#[tokio::test]
async fn run_info_lists_exactly_the_runs_tools() {
    let harness = Harness::new();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let requests = Arc::new(Requests::default());
    let engine = harness
        .builder()
        .tap(requests.clone())
        .controller(
            "c",
            controller(recording(seen.clone()).with_capabilities(with_run_info())),
        )
        .tool(tool(named_tool("alpha")))
        .tool(tool(named_tool("beta")))
        .tool(tool(named_tool("gamma")))
        .model_provider(
            "p",
            Arc::new(ScriptedProvider::new().with_features(features(&[ChatFeature::Image]))),
        )
        .build()
        .unwrap();
    let mut config = base_config(json!({
        "tools": ["gamma", "alpha"],
        "models": {"coder": {"provider": "p"}},
        "verify": {"require": ["tests"]},
        "grants": ["fs.read"]
    }));
    config.controller.options = Some(json!({"depth": 2}).as_object().unwrap().clone());
    let run = engine
        .start(start_params("r", json!({}), None, config))
        .await
        .unwrap()
        .run;
    // The gate refuses the controller's finish (no `tests` evidence); what counts is what the
    // controller was told.
    settle(&engine, &run).await;

    let seen = seen.lock().unwrap();
    let info = seen[0].as_ref().expect("run_info on the first request");
    // The run's tools in the order of `config.tools`; `beta` is the engine's, not the run's.
    assert_eq!(names(info), ["gamma", "alpha"]);
    assert_eq!(info.models.len(), 1);
    assert_eq!(info.models[0].role.as_str(), "coder");
    assert_eq!(
        info.models[0].feature_set(),
        features(&[ChatFeature::Image])
    );
    assert_eq!(info.verify.as_ref().unwrap().require[0].as_str(), "tests");
    assert_eq!(info.grants.len(), 1);
    assert_eq!(info.options.as_ref().unwrap()["depth"], 2);
    // The wire request carries it too, and passes the schema check.
    requests.check.assert_clean();
    let decide = requests.decide.lock().unwrap();
    assert_eq!(decide[0]["run_info"]["tools"][0]["name"], "gamma");
    assert_eq!(
        decide[0]["run_info"]["models"][0]["features"],
        json!(["image"])
    );
}

#[tokio::test]
async fn run_info_is_absent_when_not_declared() {
    let harness = Harness::new();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let requests = Arc::new(Requests::default());
    let engine = harness
        .builder()
        .tap(requests.clone())
        .controller("c", controller(recording(seen.clone())))
        .tool(tool(named_tool("alpha")))
        .build()
        .unwrap();
    let run = engine
        .start(start_params(
            "r",
            json!({}),
            None,
            base_config(json!({"tools": ["alpha"]})),
        ))
        .await
        .unwrap()
        .run;
    assert_eq!(settle(&engine, &run).await.status, RunStatus::Completed);
    assert!(seen.lock().unwrap()[0].is_none());
    requests.check.assert_clean();
    assert!(requests.decide.lock().unwrap()[0].get("run_info").is_none());
}

/// What the factory saw: tool names, options, verify.require and recovering.
type SetupSeen = (Vec<String>, Option<Value>, Vec<String>, bool);

#[tokio::test]
async fn run_aware_factory_sees_per_run_tools() {
    let harness = Harness::new();
    let setups: Arc<Mutex<Vec<SetupSeen>>> = Arc::default();
    let factory: Arc<RunControllerFactory> = {
        let setups = setups.clone();
        Arc::new(move |setup: ControllerSetup<'_>| {
            setups.lock().unwrap().push((
                setup
                    .tools
                    .iter()
                    .map(|spec| spec.name.to_string())
                    .collect(),
                setup.options.map(|options| Value::Object(options.clone())),
                setup
                    .verify_require()
                    .iter()
                    .map(|name| name.to_string())
                    .collect(),
                setup.run.recovering,
            ));
            Ok(controller(recording(Arc::default())))
        })
    };
    let engine = harness
        .builder()
        .run_controller_factory("c", factory)
        .tool(tool(named_tool("alpha")))
        .tool(tool(named_tool("beta")))
        .build()
        .unwrap();
    for (run, tools, depth) in [
        ("one", json!(["alpha"]), 1),
        ("two", json!(["beta", "alpha"]), 2),
    ] {
        let mut config = base_config(json!({"tools": tools, "verify": {"require": [run]}}));
        config.controller.options = Some(json!({"depth": depth}).as_object().unwrap().clone());
        let id = engine
            .start(start_params(run, json!({}), None, config))
            .await
            .unwrap()
            .run;
        settle(&engine, &id).await;
    }
    let setups = setups.lock().unwrap();
    assert_eq!(
        *setups,
        vec![
            (
                vec!["alpha".to_owned()],
                Some(json!({"depth": 1})),
                vec!["one".to_owned()],
                false
            ),
            (
                vec!["beta".to_owned(), "alpha".to_owned()],
                Some(json!({"depth": 2})),
                vec!["two".to_owned()],
                false
            ),
        ]
    );
}

#[tokio::test]
async fn a_run_aware_factory_that_refuses_refuses_start() {
    let harness = Harness::new();
    let engine = harness
        .builder()
        .run_controller_factory(
            "c",
            Arc::new(|_: ControllerSetup<'_>| {
                Err(reins_core::error::errors::validation_failed_at(
                    "config",
                    "/depth",
                    "depth must be positive",
                ))
            }),
        )
        .build()
        .unwrap();
    let error = engine
        .start(start_params("r", json!({}), None, base_config(json!({}))))
        .await
        .unwrap_err()
        .into_object();
    assert_eq!(error.code.as_str(), "validation_failed");
    assert_eq!(
        error.data_member("path").and_then(Value::as_str),
        Some("/config/controller/options/depth")
    );
    assert!(harness.store.runs().await.unwrap().is_empty());
}

#[tokio::test]
async fn run_info_features_are_the_intersection_of_bindings() {
    let harness = Harness::new();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let engine = harness
        .builder()
        .controller(
            "c",
            controller(recording(seen.clone()).with_capabilities(with_run_info())),
        )
        .model_provider(
            "rich",
            Arc::new(
                ScriptedProvider::new()
                    .with_features(features(&[ChatFeature::Image, ChatFeature::Structured])),
            ),
        )
        .model_provider(
            "images",
            Arc::new(ScriptedProvider::new().with_features(features(&[ChatFeature::Image]))),
        )
        .build()
        .unwrap();
    let config = base_config(json!({"models": {
        "coder": {"provider": "rich", "fallback": [{"provider": "images"}]},
        "solo": {"provider": "rich"}
    }}));
    let run = engine
        .start(start_params("r", json!({}), None, config))
        .await
        .unwrap()
        .run;
    assert_eq!(settle(&engine, &run).await.status, RunStatus::Completed);
    let seen = seen.lock().unwrap();
    let info = seen[0].as_ref().unwrap();
    // Every target of a role must declare a feature; a provider that is not there declares none.
    assert_eq!(
        info.features("coder"),
        Some(features(&[ChatFeature::Image]))
    );
    assert_eq!(
        info.features("solo"),
        Some(features(&[ChatFeature::Image, ChatFeature::Structured]))
    );
    assert_eq!(info.features("ghost"), None);
}

/// A controller option of `bytes` bytes: what makes `run_info` large in these tests.
fn large_options(bytes: usize) -> Map<String, Value> {
    json!({"notes": "x".repeat(bytes)})
        .as_object()
        .unwrap()
        .clone()
}

#[tokio::test]
async fn run_info_over_the_bound_refuses_start() {
    let harness = Harness::new();
    let engine = harness
        .builder()
        .run_info_limit(*EngineBuilder::RUN_INFO_BYTES.start())
        .controller(
            "c",
            controller(recording(Arc::default()).with_capabilities(with_run_info())),
        )
        .build()
        .unwrap();
    let mut config = base_config(json!({}));
    config.controller.options = Some(large_options(70_000));
    let error = engine
        .start(start_params("r", json!({}), None, config.clone()))
        .await
        .unwrap_err()
        .into_object();
    assert_eq!(error.code.as_str(), "validation_failed");
    let data = |member: &str| error.data_member(member).cloned();
    assert_eq!(data("stage"), Some(json!("config")));
    assert_eq!(data("path"), Some(json!("/config/tools")));
    assert_eq!(data("reason"), Some(json!("too_large")));
    assert_eq!(data("limit"), Some(json!(65_536)));
    assert_eq!(data("bound"), Some(json!("controllers.run_info_bytes")));
    assert!(data("size").unwrap().as_u64().unwrap() > 70_000);
    // Nothing was created.
    assert!(harness.store.runs().await.unwrap().is_empty());

    // A controller that does not use `run_info` is not measured.
    let other = harness
        .builder()
        .run_info_limit(65_536)
        .controller("c", controller(recording(Arc::default())))
        .build()
        .unwrap();
    let run = other
        .start(start_params("r", json!({}), None, config))
        .await
        .unwrap()
        .run;
    assert_eq!(settle(&other, &run).await.status, RunStatus::Completed);
}

#[test]
fn run_info_limit_and_join_bytes_are_clamped_together() {
    let build = |limit: u64, join: u64| -> Engine {
        let mut children = ChildSettings::default();
        children.join_bytes = join;
        Engine::builder()
            .run_info_limit(limit)
            .children(children)
            .build()
            .unwrap()
    };
    // Into the bounds of `controllers.run_info_bytes`.
    assert_eq!(build(1, 1_048_576).run_info_limit(), 65_536);
    assert_eq!(build(u64::MAX, 1_048_576).run_info_limit(), 8_388_608);
    assert_eq!(
        Engine::builder().build().unwrap().run_info_limit(),
        EngineBuilder::DEFAULT_RUN_INFO_BYTES
    );
    // Together with `children.join_bytes` at most 14 MiB: join_bytes gives way.
    let engine = build(8_388_608, 14_680_064);
    assert_eq!(engine.child_settings().join_bytes, 14_680_064 - 8_388_608);
    let engine = build(2_097_152, 4_194_304);
    assert_eq!(engine.child_settings().join_bytes, 4_194_304);
}

#[test]
fn a_controller_registered_twice_is_refused() {
    let factory = || -> Arc<RunControllerFactory> {
        Arc::new(|_: ControllerSetup<'_>| Ok(controller(recording(Arc::default()))))
    };
    for builder in [
        Engine::builder()
            .controller("c", controller(recording(Arc::default())))
            .run_controller_factory("c", factory()),
        Engine::builder()
            .run_controller_factory("c", factory())
            .controller("c", controller(recording(Arc::default()))),
        Engine::builder()
            .run_controller_factory("c", factory())
            .controller_factory(
                "c",
                Arc::new(|_: Option<&Map<String, Value>>| -> Result<_, ErrorObject> {
                    Ok(controller(recording(Arc::default())))
                }),
            ),
    ] {
        let error = builder.build().unwrap_err().into_object();
        assert_eq!(error.code.as_str(), "validation_failed");
        assert!(
            error.message.contains("registered twice"),
            "{}",
            error.message
        );
    }
    // Registering the same kind again replaces it, as before.
    Engine::builder()
        .controller("c", controller(recording(Arc::default())))
        .controller("c", controller(recording(Arc::default())))
        .build()
        .unwrap();
}

#[tokio::test]
async fn the_store_never_holds_run_info() {
    let harness = Harness::new();
    let engine = harness
        .builder()
        .controller(
            "c",
            controller(recording(Arc::default()).with_capabilities(with_run_info())),
        )
        .tool(tool(named_tool("alpha")))
        .build()
        .unwrap();
    let run = engine
        .start(start_params(
            "r",
            json!({}),
            None,
            base_config(json!({"tools": ["alpha"]})),
        ))
        .await
        .unwrap()
        .run;
    assert_eq!(settle(&engine, &run).await.status, RunStatus::Completed);
    // The capability is recorded (as negotiated); the value is not, anywhere.
    let stored = harness.store.load(&run).await.unwrap().unwrap();
    assert!(stored.record["capabilities"]
        .as_array()
        .unwrap()
        .contains(&json!("run_info")));
    assert!(!has_member(&stored.record, "run_info"));
    for event in all_events(&engine, &run).await {
        assert!(!has_member(&event, "run_info"));
    }
}

/// Whether `value` has an object member named `name` at any depth.
fn has_member(value: &Value, name: &str) -> bool {
    match value {
        Value::Object(members) => members
            .iter()
            .any(|(key, member)| key == name || has_member(member, name)),
        Value::Array(items) => items.iter().any(|item| has_member(item, name)),
        _ => false,
    }
}

#[tokio::test]
async fn every_decide_request_of_the_run_carries_the_same_run_info() {
    let harness = Harness::new();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let engine = harness
        .builder()
        .controller(
            "c",
            controller(
                FnController::new({
                    let seen = seen.clone();
                    move |call: DecideCall| {
                        seen.lock().unwrap().push(call.run_info.clone());
                        let next = match &call.event {
                            ControllerEvent::Start => {
                                json!({"type": "tool", "name": "alpha", "args": {}})
                            }
                            _ => json!({"type": "finish", "output": {}}),
                        };
                        Ok(Decision::new(Map::new(), action(next)))
                    }
                })
                .with_capabilities(with_run_info()),
            ),
        )
        .tool(tool(named_tool("alpha")))
        .build()
        .unwrap();
    let run = engine
        .start(start_params(
            "r",
            json!({}),
            None,
            base_config(
                json!({"tools": ["alpha"], "policy": {"default": "allow"}, "grants": ["fs.read"]}),
            ),
        ))
        .await
        .unwrap()
        .run;
    assert_eq!(settle(&engine, &run).await.status, RunStatus::Completed);
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    let (first, second) = (seen[0].as_ref().unwrap(), seen[1].as_ref().unwrap());
    // One value per activation, shared by every request.
    assert!(Arc::ptr_eq(first, second));
}

// ---------------------------------------------------------------------------------------------
// Recovery: `run_info` is rebuilt at every activation and never stored.

/// More than the engine's lease (60 s): the crashed owner's lease has expired.
const AFTER_LEASE_MS: u64 = 61_000;

/// Deploy, then finish; every `run_info` the controller sees is kept.
fn deploy_then_finish(
    seen: Arc<Mutex<Vec<Option<Arc<RunInfo>>>>>,
) -> Arc<dyn reins_core::controller::Controller> {
    controller(
        FnController::new(move |call: DecideCall| {
            seen.lock().unwrap().push(call.run_info.clone());
            let next = match &call.event {
                ControllerEvent::Start => json!({"type": "tool", "name": "deploy", "args": {}}),
                _ => json!({"type": "finish", "output": {"done": true}}),
            };
            Ok(Decision::new(Map::new(), action(next)))
        })
        .with_capabilities(with_run_info()),
    )
}

/// A run whose engine crashed while its `deploy` call (idempotent) was in flight, left in the
/// harness's store with an expired lease.
async fn crashed_run(
    harness: &Harness,
    deploy: &Arc<ScriptedTool>,
    options: Map<String, Value>,
) -> reins_protocol::ident::RunId {
    let first = harness
        .builder()
        .controller("c", deploy_then_finish(Arc::default()))
        .tool(deploy.clone())
        .build()
        .unwrap();
    let mut config = base_config(
        json!({"tools": ["deploy"], "policy": {"default": "allow"}, "grants": ["net"]}),
    );
    config.controller.options = Some(options);
    let run = first
        .start(start_params("crashed", json!({}), None, config))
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
    harness.clock.advance(AFTER_LEASE_MS);
    run
}

#[tokio::test]
async fn run_info_over_the_bound_after_recovery_fails_the_run() {
    let harness = Harness::new();
    let deploy = Arc::new(
        ScriptedTool::new("deploy", vec![EffectClass::Net], true)
            .then(ToolOutput::new(json!({"deployed": true})))
            .crash_after_effect(1),
    );
    // Within the first engine's bound (the default), over the second's.
    let run = crashed_run(&harness, &deploy, large_options(70_000)).await;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let second = harness
        .builder()
        .run_info_limit(65_536)
        .controller("c", deploy_then_finish(seen.clone()))
        .tool(deploy.clone())
        .build()
        .unwrap();
    assert_eq!(second.recover_all().await.unwrap(), vec![run.clone()]);
    let result = ended(&second, &run).await;
    assert_eq!(result.status, RunStatus::Failed);
    let error = result.error.expect("the run's error");
    assert_eq!(error.code.as_str(), "controller_failed");
    let cause = error.data_member("cause").expect("data.cause");
    assert_eq!(cause["code"], "validation_failed");
    assert_eq!(cause["data"]["reason"], "too_large");
    assert_eq!(cause["data"]["limit"], 65_536);
    assert_eq!(cause["data"]["bound"], "controllers.run_info_bytes");
    // The controller was never asked with a run_info over the bound.
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn run_info_after_recovery_describes_the_new_resolution() {
    let harness = Harness::new();
    let deploy = Arc::new(
        ScriptedTool::new("deploy", vec![EffectClass::Net], true)
            .then(ToolOutput::new(json!({"deployed": true})))
            .crash_after_effect(1),
    );
    let run = crashed_run(&harness, &deploy, Map::new()).await;
    // The engine that recovers the run serves `deploy` with another specification.
    let served = spec(json!({
        "name": "deploy",
        "description": "Deploys, as the recovering engine serves it.",
        "input_schema": {"type": "object"},
        "effects": ["net"],
        "idempotent": true
    }));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let second = harness
        .builder()
        .controller("c", deploy_then_finish(seen.clone()))
        .tool(Arc::new(
            ScriptedTool::with_spec(served.clone())
                .then(ToolOutput::new(json!({"deployed": true}))),
        ))
        .build()
        .unwrap();
    assert_eq!(second.recover_all().await.unwrap(), vec![run.clone()]);
    assert_eq!(ended(&second, &run).await.status, RunStatus::Completed);
    let seen = seen.lock().unwrap();
    let info = seen
        .last()
        .unwrap()
        .as_ref()
        .expect("run_info after the recovery");
    assert_eq!(info.tools, vec![served]);
    assert_eq!(info.options.as_ref(), Some(&Map::new()));
}
