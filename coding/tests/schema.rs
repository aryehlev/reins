//! The JSON Schemas of the crate, option validation and the registered factories
//! (`config.controller = {"kind": "builtin", "name": "coding.repair", "options": ...}`).

mod support;

use std::sync::Arc;

use reins_coding::{register, RepairOptions, ReviewOptions, Schema, REPAIR, REVIEW};
use reins_core::engine::Engine;
use reins_core::model::ScriptedProvider;
use reins_core::tool::{ScriptedTool, Tool, ToolOutput};
use reins_core::wire::SchemaCheck;
use reins_core::workspace::{MemoryWorkspaces, WorkspaceProvider};
use reins_protocol::common::{EffectClass, RunStatus, ToolSpec};
use reins_protocol::config::RunConfig;
use reins_protocol::host::{StartParams, Task};
use reins_protocol::schema::CompiledSchema;
use reins_protocol::ErrorCode;
use serde_json::{json, Value};
use support::*;

#[test]
fn every_schema_compiles_and_names_draft_2020_12() {
    for schema in Schema::ALL {
        let value: Value = serde_json::from_str(schema.text()).unwrap();
        assert_eq!(
            value["$schema"],
            "https://json-schema.org/draft/2020-12/schema",
            "{}",
            schema.file_name()
        );
        let id = value["$id"].as_str().unwrap();
        assert!(id.ends_with(schema.file_name()), "{id}");
        CompiledSchema::compile(&value).unwrap();
        // The embedded text is the file on disk.
        let path = format!(
            "{}/schema/{}",
            env!("CARGO_MANIFEST_DIR"),
            schema.file_name()
        );
        assert_eq!(std::fs::read_to_string(path).unwrap(), schema.text());
    }
}

#[test]
fn the_defaults_are_valid_options() {
    Schema::RepairOptions
        .validate(&Value::Object(RepairOptions::default().to_json()), "config")
        .unwrap();
    Schema::ReviewOptions
        .validate(&Value::Object(ReviewOptions::default().to_json()), "config")
        .unwrap();
    Schema::RepairOptions
        .validate(&json!({}), "config")
        .unwrap();
    Schema::RepairOptions
        .validate(
            &json!({"checks": ["python.test", {"evidence": "parity", "tool": "parity", "args": {"strict": true}}]}),
            "config",
        )
        .unwrap();
}

#[test]
fn bad_options_name_the_member() {
    let cases = [
        (json!({"max_repairs": -1}), "/max_repairs"),
        (json!({"max_turns": 0}), "/max_turns"),
        (json!({"model": "not a role"}), "/model"),
        (json!({"checks": [{"tool": "check"}]}), "/checks/0"),
        (json!({"tools": ["a", "a"]}), "/tools"),
        (json!({"bogus": true}), "/bogus"),
    ];
    for (options, path) in cases {
        let error = RepairOptions::from_json(options.as_object()).unwrap_err();
        assert_eq!(error.code, ErrorCode::ValidationFailed, "{options}");
        assert_eq!(error.data_member("stage"), Some(&json!("config")));
        assert_eq!(error.data_member("path"), Some(&json!(path)), "{options}");
    }
    let error =
        ReviewOptions::from_json(json!({"allow_effects": ["root"]}).as_object()).unwrap_err();
    assert_eq!(error.data_member("path"), Some(&json!("/allow_effects/0")));
}

#[test]
fn outputs_follow_their_schemas() {
    Schema::RepairOutput
        .validate(
            &json!({"summary": "Fixed.", "checks": [{"name": "python.test", "passed": true, "summary": "2 passed"}], "attempts": 1}),
            "output",
        )
        .unwrap();
    assert!(Schema::RepairOutput
        .validate(
            &json!({"summary": "Fixed.", "checks": [], "attempts": 0}),
            "output"
        )
        .is_err());
    Schema::ReviewOutput
        .validate(
            &json!({"summary": "ok", "findings": [{"path": "a.py", "line": 1, "severity": "info", "title": "t", "detail": "d"}], "unverified": []}),
            "output",
        )
        .unwrap();
    assert!(Schema::ReviewOutput
        .validate(
            &json!({"summary": "ok", "findings": [], "unverified": [{"path": "a.py", "line": 1, "severity": "info", "title": "t", "detail": "d"}]}),
            "output",
        )
        .is_err(), "an unverified finding needs its problem");
}

fn read_tool() -> ScriptedTool {
    ScriptedTool::new("workspace.read", vec![EffectClass::FsRead], true)
        .then(ToolOutput::new(
            json!({"path": "calc.py", "content": CALC, "total_lines": 2}),
        ))
        .then(ToolOutput::new(
            json!({"path": "calc.py", "content": "def add(a, b):\n", "total_lines": 2}),
        ))
}

fn engine(provider: Arc<ScriptedProvider>) -> Engine {
    let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(read_tool())];
    let specs: Vec<ToolSpec> = tools.iter().map(|tool| tool.spec()).collect();
    let mut builder = Engine::builder()
        .workspaces(Arc::new(MemoryWorkspaces::new()) as Arc<dyn WorkspaceProvider>)
        .tap(Arc::new(SchemaCheck::new()))
        .model_provider("scripted", provider);
    for tool in tools {
        builder = builder.tool(tool);
    }
    register(builder, &specs).build().unwrap()
}

fn params(controller: &str, role: &str, options: Value) -> StartParams {
    let config: RunConfig = serde_json::from_value(json!({
        "version": 1,
        "controller": {"kind": "builtin", "name": controller, "options": options},
        "models": {role: {"provider": "scripted"}},
        "tools": ["workspace.read"],
        "policy": {"default": "allow"},
        "grants": ["fs.read"],
        "budget": {"max_steps": 20}
    }))
    .unwrap();
    let mut task = Task::new(json!({"task": "Look at calc.py."}));
    task.workspace = Some(MemoryWorkspaces::spec(
        &[("calc.py", CALC)],
        vec![EffectClass::FsRead],
    ));
    StartParams {
        task,
        config,
        run: None,
    }
}

async fn settle(engine: &Engine, params: StartParams) -> reins_protocol::host::ResultResult {
    let run = engine.start(params).await.unwrap().run;
    loop {
        let result = engine.result(&run, Some(1000)).await.unwrap();
        if result.status.is_final() {
            return result;
        }
    }
}

#[tokio::test]
async fn the_registered_repair_factory_builds_the_loop_from_options() {
    let provider = Arc::new(
        ScriptedProvider::new()
            .respond_value(
                "builder",
                call("c1", "workspace.read", json!({"path": "calc.py"})),
            )
            .respond_value("builder", out("add() subtracts.", &[], "end")),
    );
    let engine = engine(provider.clone());
    let result = settle(
        &engine,
        params(
            REPAIR,
            "builder",
            json!({"model": "builder", "tools": ["workspace.read"], "max_tokens": 500}),
        ),
    )
    .await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(
        result.output,
        Some(json!({"summary": "add() subtracts.", "checks": [], "attempts": 1}))
    );
    let requests = requests(&provider);
    assert_eq!(requests[0]["max_tokens"], 500);
    let offered: Vec<&str> = requests[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(offered, ["workspace.read"]);
}

#[tokio::test]
async fn the_registered_review_factory_builds_the_reviewer_from_options() {
    let provider = Arc::new(ScriptedProvider::new().respond_value(
        "critic",
        call(
            "s1",
            "review.submit",
            json!({"summary": "One bug.", "findings": [{"path": "calc.py", "line": 2, "severity": "major", "title": "Subtracts", "detail": "a - b"}]}),
        ),
    ));
    let engine = engine(provider);
    let result = settle(
        &engine,
        params(
            REVIEW,
            "critic",
            json!({"model": "critic", "max_corrections": 0}),
        ),
    )
    .await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    let output = result.output.unwrap();
    assert_eq!(output["findings"][0]["line"], 2);
    assert_eq!(output["unverified"], json!([]));
}

#[tokio::test]
async fn the_factories_refuse_bad_options_with_validation_failed() {
    let engine = engine(Arc::new(ScriptedProvider::new()));
    for (controller, options, needle) in [
        (REPAIR, json!({"max_repairs": -1}), "/max_repairs"),
        (
            REPAIR,
            json!({"tools": ["workspace.apply_patch"]}),
            "not known",
        ),
        (REPAIR, json!({"checks": ["python.test"]}), "check"),
        (
            REVIEW,
            json!({"allow_effects": ["root"]}),
            "/allow_effects/0",
        ),
        (REVIEW, json!({"tools": ["review.submit"]}), "pseudo-tool"),
    ] {
        let error = engine
            .start(params(controller, "coder", options.clone()))
            .await
            .unwrap_err()
            .into_object();
        assert_eq!(error.code, ErrorCode::ValidationFailed, "{options}");
        assert_eq!(
            error.data_member("stage"),
            Some(&json!("config")),
            "{options}"
        );
        let text = error.to_value().to_string();
        assert!(text.contains(needle), "{options}: {text}");
    }
}
