//! Child runs as the engine executes `spawn` and `join` (revision 1.4; specification sections
//! 6.2, 6.4, 10.8, 10.10 and 10.11): derived run IDs, the configuration a child inherits, the
//! checks that refuse a spawn before any child exists, the marks a child copies, the revision a
//! child starts from, the join and its bounds, and a foreign run that is never touched.
//!
//! The engine drives the children it admits by itself; `core/tests/children.rs` covers
//! admission, supervision and the cancellation cascade.

mod support;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use reins_core::controller::{DecideCall, Decision, FnController};
use reins_core::engine::{ChildSettings, Engine};
use reins_core::store::{
    ArtifactRecord, Commit, EffectRecord, FinalRuns, LeaseChange, MemoryStore, Reclaimed, RunHead,
    Store, StoreError, StoredRun,
};
use reins_core::tool::{FnTool, ToolOutput};
use reins_protocol::capability::CapabilitySet;
use reins_protocol::common::{ArtifactKind, RunStatus};
use reins_protocol::controller::{Action, ControllerEvent};
use reins_protocol::host::{InputResponse, ResolveResponse, ResultResult};
use reins_protocol::ident::{EffectId, RunId};
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::{json, Map, Value};
use support::*;

fn action(value: Value) -> Action {
    serde_json::from_value(value).unwrap()
}

/// A controller that proposes `actions` in order and records every event after `start` in
/// `state.events`; a `finish` outputs them, and running out of actions fails with `blocked`.
fn sequence(actions: Vec<Value>) -> FnController {
    FnController::new(move |call: DecideCall| -> Result<Decision, ErrorObject> {
        let mut state = call.state.clone();
        let mut events = state.get("events").cloned().unwrap_or_else(|| json!([]));
        if !matches!(call.event, ControllerEvent::Start) {
            events
                .as_array_mut()
                .unwrap()
                .push(serde_json::to_value(&call.event).unwrap());
        }
        let done = events.as_array().unwrap().len();
        state.insert("events".into(), events.clone());
        let mut next = actions.get(done).cloned().unwrap_or_else(
            || json!({"type": "fail", "error": {"code": "blocked", "message": "out of actions"}}),
        );
        if next["type"] == "finish" && next.get("output").is_none() {
            next["output"] = events;
        }
        Ok(Decision::new(state, action(next)))
    })
    .with_capabilities(CapabilitySet::all())
}

/// A child controller that finishes at once with `{"echo": input}`.
fn echo() -> FnController {
    FnController::new(|call: DecideCall| -> Result<Decision, ErrorObject> {
        Ok(Decision::new(
            Map::new(),
            action(json!({"type": "finish", "output": {"echo": call.input}})),
        ))
    })
}

/// A child controller that finishes with its input as the output.
fn verbatim() -> FnController {
    FnController::new(|call: DecideCall| -> Result<Decision, ErrorObject> {
        Ok(Decision::new(
            Map::new(),
            action(json!({"type": "finish", "output": call.input})),
        ))
    })
}

/// A child controller that asks the host for an input and finishes with the answer.
fn asker() -> FnController {
    FnController::new(|call: DecideCall| -> Result<Decision, ErrorObject> {
        let next = match &call.event {
            ControllerEvent::Start => json!({"type": "input", "prompt": "?"}),
            ControllerEvent::Input { result: Ok(value) } => {
                json!({"type": "finish", "output": value})
            }
            other => {
                json!({"type": "fail", "error": {"code": "blocked", "message": other.event_type()}})
            }
        };
        Ok(Decision::new(Map::new(), action(next)))
    })
    .with_capabilities(CapabilitySet::all())
}

/// Answer the one pending input request of `run` with `value`.
async fn answer(engine: &Engine, run: &RunId, value: Value) {
    let waiting = wait_for_status(engine, run, RunStatus::AwaitingInput).await;
    let request = waiting.pending[0].id().clone();
    engine
        .resolve(
            run,
            &request,
            ResolveResponse::Input(InputResponse::new(value)),
        )
        .await
        .unwrap();
}

/// Wait until `run` has `status`.
async fn wait_for_status(engine: &Engine, run: &RunId, status: RunStatus) -> ResultResult {
    for _ in 0..2_000 {
        if let Ok(result) = engine.result(run, None).await {
            if result.status == status {
                return result;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    panic!("{run} never reached {status:?}");
}

fn spawn(children: Value) -> Value {
    json!({"type": "spawn", "children": children})
}

fn finish() -> Value {
    json!({"type": "finish"})
}

fn planner_config(extra: Value) -> reins_protocol::config::RunConfig {
    let mut value = json!({"version": 1, "controller": {"kind": "builtin", "name": "planner"}});
    for (key, member) in extra.as_object().unwrap() {
        value[key] = member.clone();
    }
    config(value)
}

fn engine_with(harness: &Harness, actions: Vec<Value>, children: ChildSettings) -> Engine {
    harness
        .builder()
        .watch_ms(5)
        .children(children)
        .controller("planner", controller(sequence(actions)))
        .controller("echo", controller(echo()))
        .controller("verbatim", controller(verbatim()))
        .controller("asker", controller(asker()))
        .build()
        .unwrap()
}

async fn start(engine: &Engine, run: &str, config: reins_protocol::config::RunConfig) -> RunId {
    engine
        .start(start_params(run, json!({}), None, config))
        .await
        .unwrap()
        .run
}

/// Wait until the run decided its `index`-th action (from 0).
async fn decided(engine: &Engine, run: &RunId, index: usize) -> Vec<Value> {
    wait_for_events(engine, run, |events| count(events, "step.decided") > index).await
}

async fn stored(store: &dyn Store, run: &str) -> Option<Value> {
    store
        .load(&run_id(run))
        .await
        .unwrap()
        .map(|stored| stored.record)
}

/// The events the sequence controller received, from a run's output.
fn received(output: &Value) -> &Vec<Value> {
    output.as_array().expect("the output lists the events")
}

#[tokio::test]
async fn spawn_creates_children_under_derived_ids_and_join_returns_their_results() {
    let harness = Harness::new();
    let children = json!([
        {"key": "a", "controller": "echo", "input": 1},
        {"key": "b", "controller": "echo", "input": 2, "grants": []}
    ]);
    let engine = engine_with(
        &harness,
        vec![spawn(children), json!({"type": "join"}), finish()],
        ChildSettings::default(),
    );
    let parent = start(
        &engine,
        "tree",
        planner_config(json!({"budget": {"max_steps": 20}, "grants": ["fs.read"]})),
    )
    .await;
    // The engine drives both children: each decides once and completes, with no
    // `run.resumed` (its first activation is not a recovery).
    let result = ended(&engine, &parent).await;
    let events = all_events(&engine, &parent).await;
    assert_eq!(
        types(&events)[..5],
        [
            "run.started",
            "step.decided",
            "child.started",
            "child.started",
            "step.decided"
        ]
    );
    for (event, key) in events[2..4].iter().zip(["a", "b"]) {
        assert_eq!(event["child"], format!("tree/0/{key}"));
        assert_eq!(event["key"], key);
        assert_eq!(event["effect"], "tree/0");
    }
    for key in ["a", "b"] {
        let child = run_id(&format!("tree/0/{key}"));
        let log = all_events(&engine, &child).await;
        assert_eq!(
            types(&log),
            ["run.started", "step.decided", "run.completed"]
        );
        assert_eq!(log[0]["parent"], "tree");
        assert_eq!(log[0]["controller"], "echo");
        // The parent's configuration with a share of its steps: 20 less the spawn step, less
        // two kept, divided among two children and the parent.
        let record = stored(&harness.store, child.as_str()).await.unwrap();
        assert_eq!(record["config"]["budget"], json!({"max_steps": 5}));
        assert_eq!(record["parent"]["run"], "tree");
        assert_eq!(record["parent"]["depth"], 1);
        assert_eq!(record["task"]["controller"], "echo");
        let grants = if key == "a" {
            json!(["fs.read"])
        } else {
            json!([])
        };
        assert_eq!(record["config"]["grants"], grants);
    }
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    let output = result.output.unwrap();
    let joined = &received(&output)[1];
    assert_eq!(joined["type"], "join");
    let results = joined["value"]["children"].as_array().unwrap();
    assert_eq!(results.len(), 2);
    for (result, (key, input)) in results.iter().zip([("a", 1), ("b", 2)]) {
        assert_eq!(result["key"], key);
        assert_eq!(result["run"], format!("tree/0/{key}"));
        assert_eq!(result["status"], "completed");
        assert_eq!(result["output"], json!({"echo": input}));
        assert_eq!(result["diffs"], json!([]));
        assert_eq!(result["evidence"], json!([]));
    }
    // The spawn event named both children.
    assert_eq!(
        received(&output)[0]["value"]["children"],
        json!([{"key": "a", "run": "tree/0/a"}, {"key": "b", "run": "tree/0/b"}])
    );
    // The parent's usage includes its children's steps: three of its own and one each.
    assert_eq!(result.usage.steps, 5);
    let events = all_events(&engine, &parent).await;
    assert_eq!(count(&events, "child.finished"), 2);
    assert_eq!(
        types(&events)[7..],
        ["step.decided".to_owned(), "run.completed".to_owned()]
    );
    let stored_parent = stored(&harness.store, "tree").await.unwrap();
    assert_eq!(stored_parent["child_usage"]["steps"], 2);
    assert!(stored_parent["children"]
        .as_array()
        .unwrap()
        .iter()
        .all(|child| child["state"] == "joined"));
    harness.check.assert_clean();
}

/// The `spawn` error the sequence controller received first.
fn spawn_error(output: &Value) -> &Value {
    let event = &received(output)[0];
    assert_eq!(event["type"], "spawn", "{event}");
    &event["error"]
}

#[tokio::test]
async fn a_refused_spawn_reports_its_check_and_creates_no_run() {
    let harness = Harness::new();
    // A run that is not a child already holds the identifier of `exists`'s child.
    let foreign = Engine::builder()
        .store(Arc::new(harness.store.clone()) as Arc<dyn Store>)
        .controller("verbatim", controller(verbatim()))
        .build()
        .unwrap();
    let held = foreign
        .start(start_params(
            "exists/0/a",
            json!("mine"),
            None,
            config(json!({"version": 1, "controller": {"kind": "builtin", "name": "verbatim"}})),
        ))
        .await
        .unwrap()
        .run;
    assert_eq!(ended(&foreign, &held).await.status, RunStatus::Completed);
    let before = harness.store.load(&held).await.unwrap().unwrap();

    // (run, configuration, children, path, reason, extra data)
    let cases = vec![
        (
            "wide",
            json!({}),
            json!([{"key": "a", "input": 1}, {"key": "b", "input": 2}, {"key": "c", "input": 3}]),
            "/children",
            "fan_out",
            json!({"bound": "children.per_spawn", "limit": 2, "size": 3}),
        ),
        (
            "twins",
            json!({}),
            json!([{"key": "a", "input": 1}, {"key": "a", "input": 2}]),
            "/children/1/key",
            "duplicate_key",
            json!({}),
        ),
        (
            "greedy",
            json!({"grants": ["fs.read"]}),
            json!([{"key": "a", "input": 1, "grants": ["fs.read", "exec"]}]),
            "/children/0/grants/1",
            "grant_not_held",
            json!({}),
        ),
        (
            "stranger",
            json!({}),
            json!([{"key": "a", "input": 1}, {"key": "b", "controller": "nobody", "input": 2}]),
            "/children/1/controller",
            "unknown_controller",
            json!({}),
        ),
        (
            "poor",
            json!({"budget": {"max_steps": 3}}),
            json!([{"key": "a", "input": 1, "budget": {"max_steps": 2}}]),
            "/children/0/budget/max_steps",
            "budget",
            json!({"bound": "max_steps", "limit": 0}),
        ),
        (
            "crowded",
            json!({"budget": {"max_tokens": 2}}),
            json!([{"key": "a", "input": 1}, {"key": "b", "input": 2}]),
            "/children/0",
            "budget",
            json!({"bound": "max_tokens", "limit": 2}),
        ),
        (
            "exists",
            json!({}),
            json!([{"key": "a", "input": 1}]),
            "/children/0/key",
            "run_exists",
            json!({}),
        ),
    ];
    for (run, extra, children, path, reason, data) in cases {
        let keys: Vec<String> = children
            .as_array()
            .unwrap()
            .iter()
            .map(|child| child["key"].as_str().unwrap().to_owned())
            .collect();
        let engine = engine_with(
            &harness,
            vec![spawn(children), finish()],
            ChildSettings::default().with_per_spawn(2),
        );
        let parent = start(&engine, run, planner_config(extra)).await;
        let result = ended(&engine, &parent).await;
        assert_eq!(result.status, RunStatus::Completed, "{run}: {result:?}");
        let output = result.output.unwrap();
        let error = spawn_error(&output);
        assert_eq!(error["code"], "validation_failed", "{run}");
        assert_eq!(error["data"]["stage"], "input", "{run}");
        assert_eq!(error["data"]["path"], path, "{run}: {error}");
        assert_eq!(error["data"]["reason"], reason, "{run}");
        for (member, value) in data.as_object().unwrap() {
            assert_eq!(&error["data"][member], value, "{run}: {member}");
        }
        // No child was created, and the parent's log has no child.started.
        let events = all_events(&engine, &parent).await;
        assert_eq!(
            types(&events),
            [
                "run.started",
                "step.decided",
                "step.decided",
                "run.completed"
            ],
            "{run}"
        );
        if run != "exists" {
            for key in keys {
                assert!(
                    stored(&harness.store, &format!("{run}/0/{key}"))
                        .await
                        .is_none(),
                    "{run}: a child was created"
                );
            }
        }
    }
    // The foreign run was never touched.
    let after = harness.store.load(&held).await.unwrap().unwrap();
    assert_eq!(after.version, before.version);
    assert_eq!(after.record, before.record);
    harness.check.assert_clean();
}

#[tokio::test]
async fn a_child_at_the_depth_bound_cannot_spawn() {
    let harness = Harness::new();
    // The child is a planner too: it tries to spawn, then finishes with what it received.
    let engine = engine_with(
        &harness,
        vec![
            spawn(json!([{"key": "inner", "input": 0}])),
            json!({"type": "join"}),
            finish(),
        ],
        ChildSettings::default().with_depth(1),
    );
    let parent = start(&engine, "deep", planner_config(json!({}))).await;
    decided(&engine, &parent, 1).await;
    let child = run_id("deep/0/inner");
    engine.resume(&child).await.unwrap();
    let child_result = ended(&engine, &child).await;
    // Its spawn was refused for depth (the whole action), so it moved on to its join, which
    // found no child, and finished.
    assert_eq!(
        child_result.status,
        RunStatus::Completed,
        "{child_result:?}"
    );
    let output = child_result.output.unwrap();
    let error = spawn_error(&output);
    assert_eq!(error["data"]["path"], "");
    assert_eq!(error["data"]["reason"], "fan_out");
    assert_eq!(error["data"]["bound"], "children.depth");
    assert_eq!(error["data"]["limit"], 1);
    assert_eq!(error["data"]["size"], 2);
    assert_eq!(
        received(&output)[1],
        json!({"type": "join", "value": {"children": []}})
    );
    assert!(stored(&harness.store, "deep/0/inner/0/inner")
        .await
        .is_none());
    assert_eq!(ended(&engine, &parent).await.status, RunStatus::Completed);
    harness.check.assert_clean();
}

#[tokio::test]
async fn joins_are_checked_against_the_runs_children() {
    let harness = Harness::new();
    let engine = engine_with(
        &harness,
        vec![
            json!({"type": "join", "runs": ["elsewhere"]}),
            spawn(json!([{"key": "a", "controller": "echo", "input": 1}])),
            json!({"type": "join", "runs": ["joins/1/a"]}),
            json!({"type": "join", "runs": ["joins/1/a"]}),
            json!({"type": "join"}),
            finish(),
        ],
        ChildSettings::default(),
    );
    let parent = start(&engine, "joins", planner_config(json!({}))).await;
    decided(&engine, &parent, 2).await;
    engine.resume(&run_id("joins/1/a")).await.unwrap();
    let result = ended(&engine, &parent).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    let output = result.output.unwrap();
    let events = received(&output);
    assert_eq!(events[0]["error"]["data"]["path"], "/runs/0");
    assert_eq!(events[0]["error"]["data"]["reason"], "not_a_child");
    assert_eq!(events[2]["value"]["children"][0]["run"], "joins/1/a");
    assert_eq!(events[3]["error"]["data"]["path"], "/runs/0");
    assert_eq!(events[3]["error"]["data"]["reason"], "already_joined");
    // Without `runs`, a join waits for the children not joined yet: none.
    assert_eq!(
        events[4],
        json!({"type": "join", "value": {"children": []}})
    );
    harness.check.assert_clean();
}

#[tokio::test]
async fn an_oversized_join_is_refused_and_smaller_ones_succeed() {
    let harness = Harness::new();
    let big = "x".repeat(40_000);
    let engine = engine_with(
        &harness,
        vec![
            spawn(json!([
                {"key": "a", "controller": "verbatim", "input": big},
                {"key": "b", "controller": "verbatim", "input": big}
            ])),
            json!({"type": "join"}),
            json!({"type": "join", "runs": ["big/0/b"]}),
            json!({"type": "join", "runs": ["big/0/a"]}),
            json!({"type": "finish", "output": "done"}),
        ],
        ChildSettings::default().with_join_bytes(65_536),
    );
    let parent = start(&engine, "big", planner_config(json!({}))).await;
    decided(&engine, &parent, 1).await;
    for key in ["a", "b"] {
        engine
            .resume(&run_id(&format!("big/0/{key}")))
            .await
            .unwrap();
    }
    let result = ended(&engine, &parent).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    let record = stored(&harness.store, "big").await.unwrap();
    let events = record["state"]["events"].as_array().unwrap();
    let refused = &events[1]["error"];
    assert_eq!(refused["code"], "validation_failed");
    assert_eq!(refused["data"]["path"], "/runs");
    assert_eq!(refused["data"]["reason"], "too_large");
    assert_eq!(refused["data"]["bound"], "children.join_bytes");
    assert_eq!(refused["data"]["limit"], 65_536);
    assert!(refused["data"]["size"].as_u64().unwrap() > 65_536);
    // Nothing was joined by the refusal; one child at a time fits, in the order asked.
    assert_eq!(events[2]["value"]["children"][0]["key"], "b");
    assert_eq!(events[3]["value"]["children"][0]["key"], "a");
    assert_eq!(events[3]["value"]["children"][0]["output"], json!(big));
    harness.check.assert_clean();
}

#[tokio::test]
async fn an_oversized_child_output_fails_the_child() {
    let harness = Harness::new();
    let big = "y".repeat(2_000);
    let engine = engine_with(
        &harness,
        vec![
            spawn(json!([{"key": "a", "controller": "verbatim", "input": big}])),
            json!({"type": "join"}),
            finish(),
        ],
        ChildSettings::default().with_output_bytes(1_024),
    );
    let parent = start(&engine, "loud", planner_config(json!({}))).await;
    decided(&engine, &parent, 1).await;
    let child = run_id("loud/0/a");
    engine.resume(&child).await.unwrap();
    let child_result = ended(&engine, &child).await;
    assert_eq!(child_result.status, RunStatus::Failed);
    let error = child_result.error.unwrap();
    assert_eq!(error.code, ErrorCode::ControllerFailed);
    let cause = &error.data.unwrap()["cause"];
    assert_eq!(cause["code"], "validation_failed");
    assert_eq!(cause["data"]["stage"], "output");
    assert_eq!(cause["data"]["path"], "/output");
    assert_eq!(cause["data"]["reason"], "too_large");
    assert_eq!(cause["data"]["bound"], "children.output_bytes");
    assert_eq!(cause["data"]["limit"], 1_024);
    assert_eq!(cause["data"]["size"], 2_002);
    // A failed child is a result of the join, not an error of it.
    let result = ended(&engine, &parent).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    let output = result.output.unwrap();
    let joined = &received(&output)[1]["value"]["children"][0];
    assert_eq!(joined["status"], "failed");
    assert_eq!(joined["error"]["code"], "controller_failed");
    assert!(joined.get("output").is_none());

    // A run without a parent is not bound by the setting.
    let root = engine
        .start(start_params(
            "root",
            json!(big),
            None,
            config(json!({"version": 1, "controller": {"kind": "builtin", "name": "verbatim"}})),
        ))
        .await
        .unwrap()
        .run;
    assert_eq!(ended(&engine, &root).await.status, RunStatus::Completed);
    harness.check.assert_clean();
}

#[tokio::test]
async fn failed_and_cancelled_children_are_results() {
    let harness = Harness::new();
    let engine = engine_with(
        &harness,
        vec![
            spawn(json!([
                {"key": "quits", "controller": "verbatim", "input": 1, "budget": {"max_steps": 1}},
                {"key": "waits", "controller": "asker", "input": 2}
            ])),
            json!({"type": "join"}),
            finish(),
        ],
        ChildSettings::default(),
    );
    let parent = start(
        &engine,
        "mixed",
        planner_config(json!({"budget": {"max_steps": 10}})),
    )
    .await;
    decided(&engine, &parent, 1).await;
    // The engine drives both children; the host cancels the one that waits for it.
    let waits = run_id("mixed/0/waits");
    wait_for_status(&engine, &waits, RunStatus::AwaitingInput).await;
    engine
        .cancel(&waits, Some("not needed".into()))
        .await
        .unwrap();
    let result = ended(&engine, &parent).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    let output = result.output.unwrap();
    let results = received(&output)[1]["value"]["children"]
        .as_array()
        .unwrap();
    assert_eq!(results[0]["key"], "quits");
    assert_eq!(results[0]["status"], "completed");
    assert_eq!(results[1]["key"], "waits");
    assert_eq!(results[1]["status"], "cancelled");
    assert_eq!(
        results[1]["error"],
        json!({"code": "cancelled", "message": "the run was cancelled: not needed"})
    );
    assert!(results[1].get("output").is_none());
    let events = all_events(&engine, &parent).await;
    let finished: Vec<(&Value, &Value)> = events
        .iter()
        .filter(|event| event["type"] == "child.finished")
        .map(|event| (&event["key"], &event["status"]))
        .collect();
    assert_eq!(finished.len(), 2);
    assert!(finished.contains(&(&json!("waits"), &json!("cancelled"))));
    harness.check.assert_clean();
}

#[tokio::test]
async fn a_join_ends_when_the_parents_active_time_runs_out() {
    let harness = Harness::new();
    let engine = engine_with(
        &harness,
        vec![
            spawn(json!([{"key": "a", "controller": "asker", "input": 1}])),
            json!({"type": "join"}),
            finish(),
        ],
        ChildSettings::default(),
    );
    let parent = start(
        &engine,
        "late",
        planner_config(json!({"budget": {"max_elapsed_ms": 60_000}})),
    )
    .await;
    decided(&engine, &parent, 1).await;
    let record = stored(&harness.store, "late/0/a").await.unwrap();
    // The child's active time is capped by the parent's.
    assert_eq!(record["config"]["budget"]["max_elapsed_ms"], 60_000);
    wait_for_status(&engine, &run_id("late/0/a"), RunStatus::AwaitingInput).await;
    harness.clock.advance(60_000);
    let result = ended(&engine, &parent).await;
    assert_eq!(result.status, RunStatus::Failed);
    let error = result.error.unwrap();
    assert_eq!(error.code, ErrorCode::BudgetExceeded);
    assert_eq!(error.data.unwrap()["limit"], "max_elapsed_ms");
    // The child that still waited is cancelled with its parent.
    let child = ended(&engine, &run_id("late/0/a")).await;
    assert_eq!(child.status, RunStatus::Cancelled);
    harness.check.assert_clean();
}

#[tokio::test]
async fn inherited_marks_are_created_with_the_child() {
    let harness = Harness::new();
    let asked = Arc::new(AtomicU64::new(0));
    let seen = asked.clone();
    let engine = harness
        .builder()
        .watch_ms(5)
        .inherited_marks(Arc::new(move |config| {
            // The hook gets the child's configuration.
            let steps = config.budget.and_then(|budget| budget.max_steps);
            seen.store(steps.unwrap_or(0), Ordering::SeqCst);
            vec!["x-origin".into(), "x-absent".into()]
        }))
        .controller(
            "planner",
            controller(sequence(vec![
                spawn(json!([{"key": "a", "controller": "echo", "input": 1}])),
                json!({"type": "join"}),
                finish(),
            ])),
        )
        .controller("echo", controller(echo()))
        .build()
        .unwrap();
    let mut origin = ArtifactRecord::json(&json!({"transport": "pipe"}));
    origin.descriptor.reference = "x-origin".parse().unwrap();
    let mut owner = ArtifactRecord::new(ArtifactKind::Text, None, b"principal".to_vec());
    owner.descriptor.reference = "x-owner".parse().unwrap();
    let parent = engine
        .start_marked(
            start_params(
                "marked",
                json!({}),
                None,
                planner_config(json!({"budget": {"max_steps": 10}})),
            ),
            vec![origin.clone(), owner],
        )
        .await
        .unwrap()
        .run;
    decided(&engine, &parent, 1).await;
    let child = run_id("marked/0/a");
    let copied = harness
        .store
        .artifact(&child, "x-origin")
        .await
        .unwrap()
        .expect("the mark is copied");
    assert_eq!(copied.content, origin.content);
    assert!(harness
        .store
        .artifact(&child, "x-owner")
        .await
        .unwrap()
        .is_none());
    // A share of the parent's steps: 10 less the spawn step, less two kept, divided by two.
    let record = stored(&harness.store, child.as_str()).await.unwrap();
    assert_eq!(record["config"]["budget"]["max_steps"], 3);
    assert_eq!(asked.load(Ordering::SeqCst), 3);
    engine.resume(&child).await.unwrap();
    assert_eq!(ended(&engine, &parent).await.status, RunStatus::Completed);
    harness.check.assert_clean();
}

#[tokio::test]
async fn a_child_starts_at_the_parents_revision() {
    let harness = Harness::new();
    let first = "def shout(text):\n    return text.upper()\n";
    let later = "def shout(text):\n    return text\n";
    let write = |content: &str| json!({"type": "tool", "name": "write", "args": {"path": "shout.py", "content": content}});
    let reader = FnController::new(|call: DecideCall| -> Result<Decision, ErrorObject> {
        let next = match &call.event {
            ControllerEvent::Start => {
                json!({"type": "tool", "name": "read", "args": {"path": "shout.py"}})
            }
            ControllerEvent::Tool { result, .. } => {
                json!({"type": "finish", "output": result.as_ref().unwrap().value})
            }
            other => panic!("unexpected event {other:?}"),
        };
        Ok(Decision::new(Map::new(), action(next)))
    });
    let engine = harness
        .builder()
        .watch_ms(5)
        .controller(
            "planner",
            controller(sequence(vec![
                write(first),
                spawn(json!([{"key": "reader", "controller": "reader", "input": {}}])),
                write(later),
                json!({"type": "join"}),
                finish(),
            ])),
        )
        .controller("reader", controller(reader))
        .tool(tool(write_tool()))
        .tool(tool(read_tool()))
        .build()
        .unwrap();
    let parent = engine
        .start(start_params(
            "forked",
            json!({}),
            Some(shout_workspace(&all_grants())),
            planner_config(json!({
                "tools": ["write", "read"], "policy": {"default": "allow"},
                "grants": ["fs.read", "fs.write"]
            })),
        ))
        .await
        .unwrap()
        .run;
    // The parent changed the file again after the spawn.
    decided(&engine, &parent, 3).await;
    let child = run_id("forked/1/reader");
    let log = all_events(&engine, &child).await;
    let revision = reins_core::testing::revision_of_files(&[("shout.py", first)]);
    assert_eq!(log[0]["workspace_revision"], json!(revision));
    let record = stored(&harness.store, child.as_str()).await.unwrap();
    assert_eq!(record["workspaces"][0]["source"]["run"], "forked");
    assert_eq!(record["workspaces"][0]["base_revision"], json!(revision));
    // The child's workspace grants are limited to the child's grants.
    assert_eq!(
        record["task"]["workspace"]["grants"],
        json!(["fs.read", "fs.write"])
    );
    engine.resume(&child).await.unwrap();
    let child_result = ended(&engine, &child).await;
    assert_eq!(
        child_result.status,
        RunStatus::Completed,
        "{child_result:?}"
    );
    // It sees the revision it started from, not the parent's later change.
    assert_eq!(child_result.output, Some(json!({"content": first})));
    assert_eq!(ended(&engine, &parent).await.status, RunStatus::Completed);
    harness.check.assert_clean();
}

/// `write` sets `args.path` to `args.content`.
fn write_tool() -> FnTool {
    let declaration = spec(json!({
        "name": "write", "description": "Writes a file.", "input_schema": {"type": "object"},
        "effects": ["fs.read", "fs.write"], "idempotent": true
    }));
    FnTool::new(declaration, |call, _progress, _cancel| async move {
        let workspace = call.workspace.clone().unwrap();
        let path = call.args["path"].as_str().unwrap().to_owned();
        let content = call.args["content"].as_str().unwrap().as_bytes().to_vec();
        let revision = workspace.write(&path, Some(content)).await?;
        Ok(ToolOutput::new(json!({"revision": revision})))
    })
}

/// `read` returns the content of `args.path`.
fn read_tool() -> FnTool {
    let declaration = spec(json!({
        "name": "read", "description": "Reads a file.", "input_schema": {"type": "object"},
        "effects": ["fs.read"], "idempotent": true
    }));
    FnTool::new(declaration, |call, _progress, _cancel| async move {
        let workspace = call.workspace.clone().unwrap();
        let path = call.args["path"].as_str().unwrap().to_owned();
        let bytes = workspace.read(&path).await?.unwrap_or_default();
        Ok(ToolOutput::new(
            json!({"content": String::from_utf8(bytes).unwrap()}),
        ))
    })
}

// ---------------------------------------------------------------------------------------------
// A foreign run that appears between the plan and the creation

/// A memory store that creates a run of its own under `target` just before the engine creates
/// it.
struct Intruding {
    inner: MemoryStore,
    target: RunId,
    done: AtomicBool,
}

#[async_trait]
impl Store for Intruding {
    async fn create(&self, commit: Commit) -> Result<u64, StoreError> {
        if commit.run == self.target && !self.done.swap(true, Ordering::SeqCst) {
            let foreign = Commit {
                run: self.target.clone(),
                owner: "someone else".into(),
                expected_version: 0,
                now_ms: commit.now_ms,
                record: json!({"run": self.target, "status": "running", "note": "not a child"}),
                events: vec![json!({"seq": 1, "type": "x_mine"})],
                effects: Vec::new(),
                artifacts: Vec::new(),
                lease: LeaseChange::Release,
                force: false,
            };
            self.inner.create(foreign).await?;
        }
        self.inner.create(commit).await
    }
    async fn load(&self, run: &RunId) -> Result<Option<StoredRun>, StoreError> {
        self.inner.load(run).await
    }
    async fn head(&self, run: &RunId) -> Result<Option<RunHead>, StoreError> {
        self.inner.head(run).await
    }
    async fn commit(&self, commit: Commit) -> Result<u64, StoreError> {
        self.inner.commit(commit).await
    }
    async fn events(
        &self,
        run: &RunId,
        after: u64,
        limit: usize,
    ) -> Result<Vec<Value>, StoreError> {
        self.inner.events(run, after, limit).await
    }
    async fn effect(
        &self,
        run: &RunId,
        effect: &EffectId,
    ) -> Result<Option<EffectRecord>, StoreError> {
        self.inner.effect(run, effect).await
    }
    async fn artifact(
        &self,
        run: &RunId,
        reference: &str,
    ) -> Result<Option<ArtifactRecord>, StoreError> {
        self.inner.artifact(run, reference).await
    }
    async fn put_artifact(&self, run: &RunId, artifact: ArtifactRecord) -> Result<(), StoreError> {
        self.inner.put_artifact(run, artifact).await
    }
    async fn acquire(
        &self,
        run: &RunId,
        owner: &str,
        now_ms: u64,
        until_ms: u64,
    ) -> Result<u64, StoreError> {
        self.inner.acquire(run, owner, now_ms, until_ms).await
    }
    async fn release(&self, run: &RunId, owner: &str) -> Result<(), StoreError> {
        self.inner.release(run, owner).await
    }
    async fn runs(&self) -> Result<Vec<RunId>, StoreError> {
        self.inner.runs().await
    }
    async fn final_runs(
        &self,
        ended_before_ms: u64,
        after: Option<&RunId>,
        limit: usize,
    ) -> Result<FinalRuns, StoreError> {
        self.inner.final_runs(ended_before_ms, after, limit).await
    }
    async fn reclaim(&self, pages: u32) -> Result<Reclaimed, StoreError> {
        self.inner.reclaim(pages).await
    }
}

#[tokio::test]
async fn a_foreign_run_created_after_the_plan_is_never_touched() {
    let harness = Harness::new();
    let store = Arc::new(Intruding {
        inner: harness.store.clone(),
        target: run_id("race/0/a"),
        done: AtomicBool::new(false),
    });
    let engine = harness
        .builder()
        .store(store.clone() as Arc<dyn Store>)
        .watch_ms(5)
        .controller(
            "planner",
            controller(sequence(vec![
                spawn(json!([
                    {"key": "a", "controller": "echo", "input": 1},
                    {"key": "b", "controller": "echo", "input": 2}
                ])),
                json!({"type": "join"}),
                finish(),
            ])),
        )
        .controller("echo", controller(echo()))
        .build()
        .unwrap();
    let parent = start(&engine, "race", planner_config(json!({}))).await;
    let events = decided(&engine, &parent, 1).await;
    // Only the child that was created is announced.
    let started: Vec<&Value> = events
        .iter()
        .filter(|event| event["type"] == "child.started")
        .collect();
    assert_eq!(started.len(), 1);
    assert_eq!(started[0]["child"], "race/0/b");
    let foreign = harness
        .store
        .load(&run_id("race/0/a"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(foreign.version, 1);
    assert_eq!(foreign.record["note"], "not a child");

    engine.resume(&run_id("race/0/b")).await.unwrap();
    let result = ended(&engine, &parent).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    let output = result.output.unwrap();
    // The spawn event lists both, so that a join can name them.
    assert_eq!(
        received(&output)[0]["value"]["children"],
        json!([{"key": "a", "run": "race/0/a"}, {"key": "b", "run": "race/0/b"}])
    );
    let results = received(&output)[1]["value"]["children"]
        .as_array()
        .unwrap();
    assert_eq!(results[0]["status"], "failed");
    assert_eq!(results[0]["error"]["code"], "conflict");
    assert_eq!(results[0]["error"]["data"]["reason"], "run_exists");
    assert_eq!(results[1]["status"], "completed");
    // The foreign run is as it was.
    let after = harness
        .store
        .load(&run_id("race/0/a"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.version, foreign.version);
    assert_eq!(after.record, foreign.record);
    harness.check.assert_clean();
}

#[tokio::test]
async fn children_are_offered_only_when_enabled() {
    let harness = Harness::new();
    let actions = vec![
        spawn(json!([{"key": "a", "controller": "echo", "input": 1}])),
        finish(),
    ];
    let engine = engine_with(
        &harness,
        actions,
        ChildSettings::default().with_enabled(false),
    );
    let run = start(&engine, "plain", planner_config(json!({}))).await;
    let result = ended(&engine, &run).await;
    assert_eq!(result.status, RunStatus::Failed);
    assert_eq!(result.error.unwrap().code, ErrorCode::ControllerFailed);
    let record = stored(&harness.store, "plain").await.unwrap();
    assert!(!record["capabilities"]
        .as_array()
        .unwrap()
        .contains(&json!("children")));
    assert_eq!(
        engine.child_settings(),
        ChildSettings::default().with_enabled(false)
    );
    // By default they are offered to a controller that declares them.
    let engine = engine_with(&harness, vec![finish()], ChildSettings::default());
    let run = start(&engine, "offered", planner_config(json!({}))).await;
    assert_eq!(ended(&engine, &run).await.status, RunStatus::Completed);
    let record = stored(&harness.store, "offered").await.unwrap();
    assert!(record["capabilities"]
        .as_array()
        .unwrap()
        .contains(&json!("children")));
    harness.check.assert_clean();
}

#[tokio::test]
async fn a_new_engine_finishes_a_join_another_engine_was_waiting_in() {
    let harness = Harness::new();
    let actions = vec![
        spawn(json!([
            {"key": "a", "controller": "asker", "input": 1},
            {"key": "b", "controller": "asker", "input": 2}
        ])),
        json!({"type": "join"}),
        finish(),
    ];
    let first = engine_with(&harness, actions.clone(), ChildSettings::default());
    let parent = start(&first, "moved", planner_config(json!({}))).await;
    decided(&first, &parent, 1).await;
    answer(&first, &run_id("moved/0/a"), json!({"echo": 1})).await;
    assert_eq!(
        ended(&first, &run_id("moved/0/a")).await.status,
        RunStatus::Completed
    );
    first.shutdown().await;

    // The second engine recovers the parent, still joining, and observes both ends.
    let second = engine_with(&harness, actions, ChildSettings::default());
    second.resume(&parent).await.unwrap();
    answer(&second, &run_id("moved/0/b"), json!({"echo": 2})).await;
    let result = ended(&second, &parent).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    let output = result.output.unwrap();
    let results = received(&output)[1]["value"]["children"]
        .as_array()
        .unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["output"], json!({"echo": 1}));
    assert_eq!(results[1]["output"], json!({"echo": 2}));
    let events = all_events(&second, &parent).await;
    assert_eq!(count(&events, "child.finished"), 2);
    assert_eq!(count(&events, "run.resumed"), 1);
    harness.check.assert_clean();
}
