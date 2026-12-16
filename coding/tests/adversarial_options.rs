//! Every option of `coding.repair` and `coding.review` at its bounds and with values of the
//! wrong type, through the factories that [`reins_coding::register`] installs, and through an
//! engine's `start`: what the schema refuses never builds a controller, and what it accepts
//! builds one whose requests are canonical.

mod support;

use std::sync::Arc;

use reins_coding::register::{repair_factory, review_factory};
use reins_coding::{register, Repair};
use reins_core::controller::{ControllerFactory, DecideCall};
use reins_core::engine::Engine;
use reins_core::model::ScriptedProvider;
use reins_core::store::MemoryStore;
use reins_core::tool::{ScriptedTool, Tool};
use reins_protocol::common::{EffectClass, ToolSpec};
use reins_protocol::config::RunConfig;
use reins_protocol::controller::{Action, ControllerEvent};
use reins_protocol::host::{StartParams, Task};
use reins_protocol::ident::{Id, RunId};
use reins_protocol::ErrorCode;
use serde_json::{json, Map, Value};
use support::driver::assert_well_formed;

fn tools() -> Vec<Arc<dyn Tool>> {
    use EffectClass::*;
    [
        ("workspace.read", vec![FsRead]),
        ("workspace.list", vec![FsRead]),
        ("workspace.search", vec![FsRead]),
        ("workspace.diff", vec![FsRead]),
        ("workspace.apply_patch", vec![FsRead, FsWrite]),
        ("check", vec![FsRead, Exec]),
        ("check.list", vec![FsRead]),
        ("lint", vec![FsRead, Exec]),
    ]
    .into_iter()
    .map(|(name, effects)| Arc::new(ScriptedTool::new(name, effects, true)) as Arc<dyn Tool>)
    .collect()
}

fn specs() -> Vec<ToolSpec> {
    tools().iter().map(|tool| tool.spec()).collect()
}

fn object(value: &Value) -> Map<String, Value> {
    value.as_object().cloned().expect("options are an object")
}

/// Build through the factory and, when it builds, take the first decision on a task (the first
/// model request must be canonical and acceptable to a provider).
fn build(
    factory: &Arc<ControllerFactory>,
    options: &Value,
) -> Result<(), reins_protocol::ErrorObject> {
    let controller = factory(Some(&object(options)))?;
    let call = DecideCall {
        id: Id::new("run_1/0").unwrap(),
        run: Id::new("run_1").unwrap(),
        revision: 0,
        controller: None,
        input: json!({"task": "Fix it."}),
        state: Map::new(),
        event: ControllerEvent::Start,
        signals: None,
        budget: None,
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let decision = runtime.block_on(controller.decide(call)).unwrap();
    match &decision.action {
        Action::Model { args, .. } => assert_well_formed(args),
        Action::Tool { .. } => {}
        other => panic!("{options}: the first decision is {other:?}"),
    }
    Ok(())
}

fn refused(factory: &Arc<ControllerFactory>, options: Value, path: Option<&str>) {
    let error = match build(factory, &options) {
        Ok(()) => panic!("{options} was accepted"),
        Err(error) => error,
    };
    assert_eq!(
        error.code,
        ErrorCode::ValidationFailed,
        "{options}: {error:?}"
    );
    assert_eq!(
        error.data_member("stage"),
        Some(&json!("config")),
        "{options}: {error:?}"
    );
    if let Some(path) = path {
        assert_eq!(
            error.data_member("path"),
            Some(&json!(path)),
            "{options}: {error:?}"
        );
    }
}

fn accepted(factory: &Arc<ControllerFactory>, options: Value) {
    if let Err(error) = build(factory, &options) {
        panic!("{options} was refused: {error:?}");
    }
}

/// `(member, minimum, maximum)` of the integer options both controllers share.
const SHARED_INTEGERS: [(&str, u64, Option<u64>); 4] = [
    ("max_turns", 1, Some(1000)),
    ("max_tool_result_bytes", 256, Some(1_048_576)),
    ("max_history_bytes", 4096, Some(6_291_456)),
    ("max_tokens", 1, None),
];

/// Values of the wrong type for an integer option.
fn not_integers() -> Vec<Value> {
    vec![
        json!("5"),
        json!(1.5),
        json!(true),
        json!(null),
        json!([5]),
        json!({"value": 5}),
        json!(-1),
        json!(1e300),
    ]
}

fn integers(factory: &Arc<ControllerFactory>, integers: &[(&str, u64, Option<u64>)]) {
    for (member, minimum, maximum) in integers {
        let path = format!("/{member}");
        accepted(factory, json!({ *member: minimum }));
        if *minimum > 0 {
            refused(factory, json!({ *member: minimum - 1 }), Some(&path));
        }
        match maximum {
            Some(maximum) => {
                accepted(factory, json!({ *member: maximum }));
                refused(factory, json!({ *member: maximum + 1 }), Some(&path));
            }
            None => accepted(factory, json!({ *member: u64::MAX })),
        }
        for value in not_integers() {
            refused(factory, json!({ *member: value }), None);
        }
    }
}

/// The options both controllers share, besides the integers.
fn shared(factory: &Arc<ControllerFactory>) {
    // model: a protocol name.
    accepted(factory, json!({"model": "coder_2.fast-1"}));
    for bad in [
        json!(""),
        json!(".hidden"),
        json!("-x"),
        json!("a b"),
        json!("x".repeat(129)),
        json!("ünicode"),
        json!(5),
        json!(null),
    ] {
        refused(factory, json!({ "model": bad }), Some("/model"));
    }
    accepted(factory, json!({"model": "x".repeat(128)}));
    // system and instructions: strings (empty is allowed and means "none").
    for member in ["system", "instructions"] {
        accepted(factory, json!({ member: "" }));
        accepted(factory, json!({ member: "Be brief.\u{202e}" }));
        for bad in [json!(5), json!(null), json!(["a"]), json!({"text": "a"})] {
            refused(factory, json!({ member: bad }), Some(&format!("/{member}")));
        }
    }
    // tools: unique names of known tools.
    accepted(factory, json!({"tools": ["workspace.read"]}));
    for (bad, path) in [
        (json!("workspace.read"), "/tools"),
        (json!([5]), "/tools/0"),
        (json!(["workspace.read", "workspace.read"]), "/tools"),
        (json!(["bad name"]), "/tools/0"),
        (json!(["workspace.read", "workspace.teleport"]), "/tools/1"),
    ] {
        refused(factory, json!({ "tools": bad }), Some(path));
    }
    // model_options: an object of objects.
    accepted(factory, json!({"model_options": {}}));
    accepted(
        factory,
        json!({"model_options": {"anthropic": {"output_config": {"effort": "high"}}}}),
    );
    for bad in [
        json!([]),
        json!("high"),
        json!({"anthropic": 5}),
        json!({"anthropic": []}),
        json!({"anthropic": null}),
    ] {
        refused(factory, json!({ "model_options": bad }), None);
    }
    // Unknown members, in any spelling.
    for member in ["max_repair", "Model", "maxTurns", "verify", ""] {
        refused(factory, json!({ member: 1 }), None);
    }
    integers(factory, &SHARED_INTEGERS);
}

#[test]
fn repair_options_at_their_bounds_and_with_wrong_types() {
    let factory = repair_factory(&specs());
    accepted(&factory, json!({}));
    shared(&factory);
    integers(
        &factory,
        &[
            ("max_repairs", 0, Some(100)),
            ("max_denials", 1, Some(1000)),
        ],
    );
    // checks: names, or {evidence, tool, args}.
    accepted(&factory, json!({"checks": []}));
    accepted(&factory, json!({"checks": ["python.test", "lint"]}));
    accepted(
        &factory,
        json!({"checks": [{"evidence": "style", "tool": "lint", "args": {"fix": false}}]}),
    );
    for (bad, path) in [
        (json!("python.test"), Some("/checks")),
        (json!([5]), None),
        (json!(["bad name"]), None),
        (json!([{}]), None),
        (json!([{"evidence": "x"}]), None),
        (json!([{"tool": "check"}]), None),
        (
            json!([{"evidence": "x", "tool": "check", "args": []}]),
            None,
        ),
        (
            json!([{"evidence": "x", "tool": "check", "extra": 1}]),
            None,
        ),
        (
            json!([{"evidence": "x", "tool": "teleport"}]),
            Some("/checks/0"),
        ),
    ] {
        refused(&factory, json!({ "checks": bad }), path);
    }
    // baseline: a boolean.
    accepted(&factory, json!({"baseline": false, "checks": ["lint"]}));
    for bad in [json!("yes"), json!(1), json!(null)] {
        refused(&factory, json!({ "baseline": bad }), Some("/baseline"));
    }
    // Members of the reviewer are not options of the loop.
    for member in ["allow_effects", "max_corrections"] {
        refused(&factory, json!({ member: [] }), None);
    }
}

#[test]
fn review_options_at_their_bounds_and_with_wrong_types() {
    let factory = review_factory(&specs());
    accepted(&factory, json!({}));
    shared(&factory);
    integers(&factory, &[("max_corrections", 0, Some(100))]);
    // allow_effects: unique effect classes.
    accepted(&factory, json!({"allow_effects": []}));
    accepted(&factory, json!({"allow_effects": ["fs.read"]}));
    for (bad, path) in [
        (json!("exec"), "/allow_effects"),
        (json!(["teleport"]), "/allow_effects/0"),
        (json!([5]), "/allow_effects/0"),
        (json!(["exec", "exec"]), "/allow_effects"),
    ] {
        refused(&factory, json!({ "allow_effects": bad }), Some(path));
    }
    // A writing tool is refused unless allowed, and then only that effect.
    refused(
        &factory,
        json!({"tools": ["workspace.apply_patch"]}),
        Some("/tools/0"),
    );
    accepted(
        &factory,
        json!({"tools": ["workspace.apply_patch"], "allow_effects": ["fs.write"]}),
    );
    refused(
        &factory,
        json!({"tools": ["check"], "allow_effects": ["fs.write"]}),
        Some("/tools/0"),
    );
    // review.submit is the reviewer's own.
    refused(
        &factory,
        json!({"tools": ["review.submit"]}),
        Some("/tools/0"),
    );
    // Members of the loop are not options of the reviewer.
    for member in ["checks", "baseline", "max_repairs", "max_denials"] {
        refused(&factory, json!({ member: 1 }), None);
    }
}

#[test]
fn duplicate_checks_run_once() {
    let lp = Repair::from_options(
        json!({"checks": ["lint", "python.test", "lint", {"evidence": "lint", "tool": "lint"}]})
            .as_object(),
    )
    .unwrap()
    .tools(&specs())
    .build_loop()
    .unwrap();
    let evidence: Vec<&str> = lp
        .checks()
        .iter()
        .map(|check| check.evidence.as_str())
        .collect();
    assert_eq!(evidence, ["lint", "python.test"]);
}

#[tokio::test]
async fn an_engine_refuses_to_start_a_run_with_bad_options() {
    let mut builder = Engine::builder()
        .store(Arc::new(MemoryStore::new()))
        .model_provider("scripted", Arc::new(ScriptedProvider::new()));
    for tool in tools() {
        builder = builder.tool(tool);
    }
    let engine = register(builder, &specs()).build().unwrap();
    let start = |controller: &str, options: Value| {
        let config: RunConfig = serde_json::from_value(json!({
            "version": 1,
            "controller": {"kind": "builtin", "name": controller, "options": options},
            "models": {"coder": {"provider": "scripted"}, "reviewer": {"provider": "scripted"}},
            "tools": ["workspace.read", "workspace.apply_patch", "check", "lint"],
            "policy": {"default": "allow"},
            "budget": {"max_steps": 5}
        }))
        .unwrap();
        StartParams {
            task: Task::new(json!({"task": "Fix it."})),
            config,
            run: Some(RunId::new(format!("run_{}", controller.replace('.', "_"))).unwrap()),
        }
    };
    for (controller, options, path) in [
        ("coding.repair", json!({"max_turns": 0}), "/max_turns"),
        ("coding.repair", json!({"checks": ["nope!"]}), "/checks/0"),
        ("coding.repair", json!({"tools": ["exec.run"]}), "/tools/0"),
        (
            "coding.review",
            json!({"max_corrections": 101}),
            "/max_corrections",
        ),
        (
            "coding.review",
            json!({"tools": ["workspace.apply_patch"]}),
            "/tools/0",
        ),
    ] {
        let error = engine
            .start(start(controller, options.clone()))
            .await
            .unwrap_err();
        assert_eq!(error.code().as_str(), "validation_failed", "{options}");
        let error = error.into_object();
        assert_eq!(error.data_member("stage"), Some(&json!("config")));
        // The engine keeps the factory's pointer, relative to the params of start, and the
        // factory's error as the cause; the message names the member as well.
        assert_eq!(
            error.data_member("path"),
            Some(&json!(format!("/config/controller/options{path}"))),
            "{controller} {options}: {error:?}"
        );
        assert_eq!(
            error
                .cause()
                .and_then(|cause| cause.data_member("path").cloned()),
            Some(json!(path)),
            "{controller} {options}: {error:?}"
        );
        assert!(
            error.message.contains(path),
            "{controller} {options}: {}",
            error.message
        );
    }
    // Good options start.
    engine
        .start(start(
            "coding.repair",
            json!({"checks": ["lint"], "max_repairs": 0}),
        ))
        .await
        .unwrap();
}
