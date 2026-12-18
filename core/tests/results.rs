//! Results that always fit in one message (sections 5.3, 5.4, 8.4 and 8.10, revision 1.4):
//! evidence bounded per item and per revision where it enters, file lists of diff references
//! omitted when long, a `finish` whose result would not fit refused with `result_too_large`, and
//! pages of `events` cut by size.

mod support;

use reins_core::controller::{DecideCall, Decision, FnController};
use reins_core::engine::{Engine, ResultLimits};
use reins_core::tool::{FnTool, ToolOutput};
use reins_protocol::capability::{Capability, CapabilitySet};
use reins_protocol::common::{Evidence, RunStatus};
use reins_protocol::controller::Action;
use reins_protocol::host::ResultResult;
use reins_protocol::ident::Name;
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::{json, Value};
use support::*;

fn action(value: Value) -> Action {
    serde_json::from_value(value).unwrap()
}

fn call(name: &str, args: Value) -> Value {
    json!({"type": "tool", "name": name, "args": args})
}

fn finish(output: Value) -> Value {
    json!({"type": "finish", "output": output})
}

/// Perform `actions` in order, whatever each returned; a rejected `finish` counts as done. After
/// the last action, fail with `blocked`.
fn sequence(actions: Vec<Value>) -> FnController {
    let decide = move |call: DecideCall| -> Result<Decision, ErrorObject> {
        let mut state = call.state.clone();
        let done = state.get("done").and_then(Value::as_u64).unwrap_or(0) as usize;
        state.insert("done".into(), json!(done + 1));
        let next = actions.get(done).cloned().unwrap_or_else(
            || json!({"type": "fail", "error": {"code": "blocked", "message": "out of actions"}}),
        );
        Ok(Decision::new(state, action(next)))
    };
    FnController::new(decide).with_capabilities(CapabilitySet::base().with(Capability::Verify))
}

/// `observe` returns `items` evidence items named `tests` (passed unless `passed` is false), each
/// with `bytes` bytes of data.
fn observe() -> FnTool {
    let declaration = spec(json!({
        "name": "observe",
        "description": "Reports evidence of a given size.",
        "input_schema": {"type": "object"},
        "effects": ["fs.read"],
        "idempotent": true
    }));
    FnTool::new(declaration, |call, _progress, _cancel| async move {
        let bytes = call
            .args
            .get("bytes")
            .unwrap_or(&Value::Null)
            .as_u64()
            .unwrap_or(0) as usize;
        let items = call
            .args
            .get("items")
            .unwrap_or(&Value::Null)
            .as_u64()
            .unwrap_or(1);
        let passed = call
            .args
            .get("passed")
            .unwrap_or(&Value::Null)
            .as_bool()
            .unwrap_or(true);
        let mut output = ToolOutput::new(json!({"items": items}));
        for _ in 0..items {
            let mut item = Evidence::new(Name::new("tests").unwrap(), passed);
            item.data = Some(json!({"blob": "x".repeat(bytes)}));
            output.evidence.push(item);
        }
        Ok(output)
    })
}

/// `edit` writes `files` files named `<prefix><index>.txt`, or `count` bytes of `big`.
fn edit() -> FnTool {
    let declaration = spec(json!({
        "name": "edit",
        "description": "Writes files.",
        "input_schema": {"type": "object"},
        "effects": ["fs.read", "fs.write"],
        "idempotent": true
    }));
    FnTool::new(declaration, |call, _progress, _cancel| async move {
        let workspace = call
            .workspace
            .clone()
            .ok_or_else(|| ErrorObject::new(ErrorCode::ToolFailed, "no workspace"))?;
        let files = call
            .args
            .get("files")
            .unwrap_or(&Value::Null)
            .as_u64()
            .unwrap_or(1);
        let prefix = call
            .args
            .get("prefix")
            .unwrap_or(&Value::Null)
            .as_str()
            .unwrap_or("file")
            .to_owned();
        let mut revision = Value::Null;
        for index in 0..files {
            let written = workspace
                .write(&format!("{prefix}{index}.txt"), Some(b"text\n".to_vec()))
                .await?;
            revision = json!(written);
        }
        Ok(ToolOutput::new(json!({"revision": revision})))
    })
}

/// `big` returns a string of `bytes` bytes.
fn big() -> FnTool {
    let declaration = spec(json!({
        "name": "big",
        "description": "Returns a long string.",
        "input_schema": {"type": "object"},
        "effects": [],
        "idempotent": true
    }));
    FnTool::new(declaration, |call, _progress, _cancel| async move {
        let bytes = call
            .args
            .get("bytes")
            .unwrap_or(&Value::Null)
            .as_u64()
            .unwrap_or(0) as usize;
        Ok(ToolOutput::new(json!("y".repeat(bytes))))
    })
}

fn engine(harness: &Harness, limits: ResultLimits, actions: Vec<Value>) -> Engine {
    harness
        .builder()
        .result_limits(limits)
        .controller("c", controller(sequence(actions)))
        .tool(tool(observe()))
        .tool(tool(edit()))
        .tool(tool(big()))
        .build()
        .unwrap()
}

async fn run(engine: &Engine, name: &str, verify: bool) -> (ResultResult, Vec<Value>) {
    let mut config = json!({
        "version": 1,
        "controller": {"kind": "builtin", "name": "c"},
        "tools": ["observe", "edit", "big"],
        "policy": {"default": "allow"},
        "grants": ["fs.read", "fs.write", "exec"]
    });
    if verify {
        config["verify"] = json!({"require": ["tests"]});
    }
    let run = engine
        .start(start_params(
            name,
            json!({"task": TASK}),
            Some(shout_workspace(&all_grants())),
            support::config(config),
        ))
        .await
        .unwrap()
        .run;
    let result = ended(engine, &run).await;
    let events = all_events(engine, &run).await;
    (result, events)
}

/// The errors of the `tool.failed` events, in order.
fn tool_errors(events: &[Value]) -> Vec<ErrorObject> {
    events
        .iter()
        .filter(|event| event["type"] == "tool.failed")
        .map(|event| serde_json::from_value(event["error"].clone()).unwrap())
        .collect()
}

fn member<'a>(error: &'a ErrorObject, name: &str) -> &'a Value {
    error
        .data_member(name)
        .unwrap_or_else(|| panic!("no data.{name} in {error:?}"))
}

fn size(value: &impl serde::Serialize) -> u64 {
    serde_json::to_vec(value).unwrap().len() as u64
}

// ---------------------------------------------------------------------------------------------
// Settings

#[test]
fn result_limits_are_clamped_into_their_bounds_by_the_builder() {
    let harness = Harness::new();
    let engine = harness
        .builder()
        .result_limits(
            ResultLimits::default()
                .with_evidence_item_bytes(1)
                .with_result_bytes(u64::MAX),
        )
        .build()
        .unwrap();
    let limits = engine.result_limits();
    assert_eq!(limits.evidence_item_bytes, 1_024);
    assert_eq!(limits.result_bytes, ResultLimits::DEFAULT_RESULT_BYTES);
    assert_eq!(
        harness.builder().build().unwrap().result_limits(),
        ResultLimits::default()
    );
}

// ---------------------------------------------------------------------------------------------
// Evidence (section 5.3)

#[tokio::test]
async fn an_evidence_item_over_the_limit_fails_the_tool() {
    let harness = Harness::new();
    let engine = engine(
        &harness,
        ResultLimits::default(),
        vec![
            call("observe", json!({"bytes": 200_000})),
            call("observe", json!({"bytes": 300_000})),
            finish(json!("done")),
        ],
    );
    let (result, events) = run(&engine, "evidence-item", false).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(count(&events, "tool.completed"), 1);
    assert_eq!(count(&events, "evidence.recorded"), 1);

    let errors = tool_errors(&events);
    assert_eq!(errors.len(), 1, "{errors:?}");
    let error = &errors[0];
    assert_eq!(error.code, ErrorCode::ValidationFailed);
    assert_eq!(member(error, "stage"), "output");
    assert_eq!(member(error, "reason"), "evidence_limit");
    assert_eq!(member(error, "limit"), 262_144);
    assert_eq!(member(error, "bound"), "results.evidence_item_bytes");
    assert_eq!(member(error, "path"), "/evidence/0");
    let mut item = Evidence::new(Name::new("tests").unwrap(), true);
    item.data = Some(json!({"blob": "x".repeat(300_000)}));
    assert_eq!(member(error, "size"), size(&item));
    harness.check.assert_clean();
}

#[tokio::test]
async fn evidence_of_one_revision_is_bounded_in_total() {
    let harness = Harness::new();
    let limits = ResultLimits::default()
        .with_evidence_item_bytes(40_000)
        .with_revision_evidence_bytes(65_536);
    let engine = engine(
        &harness,
        limits,
        vec![
            call("observe", json!({"bytes": 30_000})),
            call("observe", json!({"bytes": 30_000})),
            // The third item would bind a third 30 000 bytes to the same revision.
            call("observe", json!({"bytes": 30_000})),
            // A new revision starts from nothing.
            call("edit", json!({"files": 1})),
            call("observe", json!({"bytes": 30_000})),
            finish(json!("done")),
        ],
    );
    let (result, events) = run(&engine, "evidence-revision", false).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(count(&events, "evidence.recorded"), 3);
    let errors = tool_errors(&events);
    assert_eq!(errors.len(), 1, "{errors:?}");
    let error = &errors[0];
    assert_eq!(error.code, ErrorCode::ValidationFailed);
    assert_eq!(member(error, "reason"), "evidence_limit");
    assert_eq!(member(error, "limit"), 65_536);
    assert_eq!(member(error, "bound"), "results.revision_evidence_bytes");
    assert_eq!(member(error, "path"), "/evidence/0");
    assert!(member(error, "size").as_u64().unwrap() > 65_536);
    // Only the item at the final revision is part of the result.
    assert_eq!(result.evidence.len(), 1);
    harness.check.assert_clean();
}

// ---------------------------------------------------------------------------------------------
// Diff references (section 5.4)

#[tokio::test]
async fn a_long_file_list_is_omitted_from_the_diff_ref() {
    let harness = Harness::new();
    let limits = ResultLimits::default().with_diff_files_bytes(1_024);
    let short = engine(
        &harness,
        limits,
        vec![
            call("edit", json!({"files": 2, "prefix": "short"})),
            finish(json!("done")),
        ],
    );
    let (result, _) = run(&short, "short-list", false).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    let files = result.diffs[0]
        .files
        .as_ref()
        .expect("a short list is kept");
    assert_eq!(files.len(), 2);

    let long = engine(
        &harness,
        limits,
        vec![
            call(
                "edit",
                json!({"files": 40, "prefix": "a-rather-long-name-for-a-file-"}),
            ),
            finish(json!("done")),
        ],
    );
    let (result, events) = run(&long, "long-list", false).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(result.diffs.len(), 1);
    assert_eq!(result.diffs[0].files, None, "{:?}", result.diffs[0]);
    // The diff artifact still lists every file.
    assert!(result.diffs[0].bytes.unwrap() > 1_024);
    let completed = events.last().unwrap();
    assert_eq!(completed["type"], "run.completed");
    assert!(completed["diffs"][0].get("files").is_none());
    harness.check.assert_clean();
}

// ---------------------------------------------------------------------------------------------
// The result (section 8.10)

#[tokio::test]
async fn a_result_that_would_not_fit_fails_the_run_at_finish() {
    let harness = Harness::new();
    let limits = ResultLimits::default()
        .with_result_bytes(2 * 1_048_576)
        .with_evidence_item_bytes(1_048_576);
    let actions = |output: usize| {
        vec![
            call("observe", json!({"bytes": 600_000, "items": 2})),
            finish(json!("z".repeat(output))),
        ]
    };

    // A small output fits next to the evidence.
    let fits = engine(&harness, limits, actions(1_000));
    let (result, _) = run(&fits, "result-fits", true).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");

    // 1 MiB of output and 1.2 MB of evidence do not fit in 2 MiB.
    let too_large = engine(&harness, limits, actions(1_048_576));
    let (result, events) = run(&too_large, "result-too-large", true).await;
    assert_eq!(result.status, RunStatus::Failed);
    let error = result.error.as_ref().unwrap();
    assert_eq!(error.code, ErrorCode::ControllerFailed, "{error:?}");
    assert_eq!(member(error, "reason"), "result_too_large");
    assert_eq!(member(error, "limit"), 2 * 1_048_576);
    assert_eq!(member(error, "bound"), "results.result_bytes");
    let measured = member(error, "size").as_u64().unwrap();
    assert!(
        measured > 2 * 1_048_576 && measured < 3 * 1_048_576,
        "{measured}"
    );
    assert_eq!(error.cause().unwrap().code, ErrorCode::Internal);
    assert_eq!(count(&events, "run.completed"), 0);
    assert_eq!(count(&events, "run.failed"), 1);
    // The failure itself fits.
    assert!(size(&result) < 2 * 1_048_576);
    harness.check.assert_clean();
}

#[tokio::test]
async fn the_gate_is_evaluated_before_the_size_check() {
    let harness = Harness::new();
    let limits = ResultLimits::default().with_result_bytes(1_048_576);
    let engine = engine(
        &harness,
        limits,
        vec![
            call("observe", json!({"bytes": 10, "passed": false})),
            // Too large, but the gate rejects it first: the controller is told, the run goes on.
            finish(json!("z".repeat(1_100_000))),
            call("observe", json!({"bytes": 10})),
            finish(json!("small")),
        ],
    );
    let (result, events) = run(&engine, "gate-first", true).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(result.output, Some(json!("small")));
    assert_eq!(count(&events, "run.failed"), 0);
    harness.check.assert_clean();
}

// ---------------------------------------------------------------------------------------------
// Pages of events (section 8.4)

#[tokio::test]
async fn an_events_page_stops_before_it_would_not_fit() {
    let harness = Harness::new();
    let limits = ResultLimits::default().with_result_bytes(1_048_576);
    let mut actions = vec![call("big", json!({"bytes": 60_000})); 20];
    actions.push(finish(json!("done")));
    let engine = engine(&harness, limits, actions);
    let (result, events) = run(&engine, "pages", false).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    let total = events.len();
    assert!(size(&events) > 1_048_576, "the events need several pages");

    let run = run_id("pages");
    let mut after = 0;
    let mut pages = Vec::new();
    loop {
        let page = engine.events(&run, after, Some(1000), None).await.unwrap();
        if page.events.is_empty() {
            break;
        }
        let reply = json!({"v": 1, "id": "h_1", "result": page});
        assert!(
            size(&reply) <= limits.result_bytes,
            "a page of {} events takes {} bytes",
            page.events.len(),
            size(&reply)
        );
        after = page.next;
        pages.push(page.events.len());
    }
    assert!(pages.len() > 1, "{pages:?}");
    assert_eq!(pages.iter().sum::<usize>(), total);

    // A page always holds an event when one is available: one event alone may take most of a
    // page.
    let single = engine.events(&run, 0, Some(1), None).await.unwrap();
    assert_eq!(single.events.len(), 1);
    harness.check.assert_clean();
}
