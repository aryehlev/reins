//! Races between host operations and between engines that share one store (sections 8.7, 10.2,
//! 10.3 and 10.7): resolve against cancel, resolve and signal through an engine that does not own
//! the run, two engines resuming one run at once, a decision from an engine that lost the run,
//! a cancel accepted by another engine while a call is in flight, and two engines that share a
//! parent run and its children (revision 1.4).

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reins_core::call::CancelToken;
use reins_core::controller::{Controller, DecideCall, Decision, FnController};
use reins_core::engine::{ChildSettings, Engine, Notification};
use reins_core::store::Store;
use reins_core::time::ManualClock;
use reins_core::tool::{FnTool, ScriptedTool, ToolOutput};
use reins_protocol::common::{EffectClass, RunStatus};
use reins_protocol::controller::{Action, ControllerEvent};
use reins_protocol::host::{ApprovalResponse, ResolveResponse};
use reins_protocol::ident::{RequestId, RunId};
use reins_protocol::ErrorObject;
use serde_json::{json, Map, Value};
use support::*;
use tokio::sync::Notify;

const AFTER_LEASE_MS: u64 = 61_000;

fn action(value: Value) -> Action {
    serde_json::from_value(value).unwrap()
}

fn allow() -> ResolveResponse {
    ResolveResponse::Approval(ApprovalResponse::allow())
}

fn deny() -> ResolveResponse {
    ResolveResponse::Approval(ApprovalResponse::deny())
}

fn data(error: &reins_core::Error, member: &str) -> Option<Value> {
    error
        .object()
        .data
        .as_ref()
        .and_then(|data| data.get(member))
        .cloned()
}

/// Patch, then finish with the patch tool's value.
fn patch_then_finish(call: DecideCall) -> Result<Decision, ErrorObject> {
    let next = match &call.event {
        ControllerEvent::Start => {
            json!({"type": "tool", "name": "apply_patch", "args": {"patch": SECOND_PATCH}})
        }
        ControllerEvent::Tool {
            result: Ok(output), ..
        } => json!({"type": "finish", "output": output.value}),
        ControllerEvent::Tool {
            result: Err(error), ..
        } => {
            json!({"type": "fail", "error": {"code": "blocked", "message": "not applied", "data": {"cause": error.to_value()}}})
        }
        other => {
            json!({"type": "fail", "error": {"code": "internal", "message": format!("unexpected {}", other.event_type())}})
        }
    };
    Ok(Decision::new(Map::new(), action(next)))
}

fn patch_engine(harness: &Harness, patch: &Counting) -> Engine {
    harness
        .builder()
        .controller("c", controller(FnController::new(patch_then_finish)))
        .tool(tool(patch.share()))
        .build()
        .unwrap()
}

fn deferred_patch_config() -> reins_protocol::config::RunConfig {
    config(json!({
        "version": 1, "controller": {"kind": "builtin", "name": "c"}, "tools": ["apply_patch"],
        "policy": {"default": "defer"}, "grants": ["fs.read", "fs.write"]
    }))
}

/// Start a run that waits for the approval of its patch; returns the request.
async fn waiting(harness: &Harness, engine: &Engine, name: &str) -> (RunId, RequestId) {
    let run = engine
        .start(start_params(
            name,
            json!({}),
            Some(shout_workspace(&all_grants())),
            deferred_patch_config(),
        ))
        .await
        .unwrap()
        .run;
    let result = settle(engine, &run).await;
    assert_eq!(result.status, RunStatus::AwaitingApproval, "{result:?}");
    let _ = harness;
    (run, result.pending[0].id().clone())
}

/// The log ends exactly once: one final event, and it is the last.
fn ends_once(events: &[Value]) -> String {
    let finals: Vec<usize> = events
        .iter()
        .enumerate()
        .filter(|(_, event)| {
            matches!(
                event["type"].as_str(),
                Some("run.completed" | "run.failed" | "run.cancelled")
            )
        })
        .map(|(index, _)| index)
        .collect();
    assert_eq!(
        finals,
        [events.len() - 1],
        "exactly one final event, and nothing after it: {:#?}",
        types(events)
    );
    events.last().unwrap()["type"].as_str().unwrap().to_owned()
}

fn position(events: &[Value], kind: &str) -> Option<usize> {
    events.iter().position(|event| event["type"] == kind)
}

// ---------------------------------------------------------------------------------------------
// resolve against cancel

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resolve_racing_with_cancel_in_one_engine_never_executes_after_the_cancel() {
    let mut outcomes = std::collections::BTreeSet::new();
    for round in 0..40 {
        let harness = Harness::new();
        let patch = Counting::new(apply_patch_tool());
        let engine = Arc::new(patch_engine(&harness, &patch));
        let (run, request) = waiting(&harness, &engine, &format!("race-{round}")).await;
        let (resolved, cancelled) = tokio::join!(
            {
                let (engine, run, request) = (engine.clone(), run.clone(), request.clone());
                tokio::spawn(async move { engine.resolve(&run, &request, allow()).await })
            },
            {
                let (engine, run) = (engine.clone(), run.clone());
                tokio::spawn(async move { engine.cancel(&run, Some("race".into())).await })
            }
        );
        let (resolved, cancelled) = (resolved.unwrap(), cancelled.unwrap().unwrap());
        let result = ended(&engine, &run).await;
        let events = all_events(&engine, &run).await;
        let last = ends_once(&events);
        assert_eq!(
            result.status.as_str(),
            last.trim_start_matches("run."),
            "the result agrees with the log"
        );
        assert!(patch.executions() <= 1);
        match &resolved {
            Ok(_) => {
                // The allow was accepted first: it is recorded before any cancellation.
                let allowed =
                    position(&events, "approval.resolved").expect("an accepted allow is recorded");
                if let Some(end) = position(&events, "run.cancelled") {
                    assert!(allowed < end);
                }
                assert_eq!(count(&events, "approval.invalidated"), 0);
            }
            Err(error) => {
                // The cancel was accepted first: the request was invalidated with the run, and
                // nothing ran.
                assert_eq!(code(error), "request_not_pending", "{error}");
                assert_eq!(data(error, "state"), Some(json!("invalidated")));
                assert_eq!(patch.executions(), 0);
                assert_eq!(count(&events, "approval.resolved"), 0);
                assert_eq!(count(&events, "tool.started"), 0);
                assert_eq!(last, "run.cancelled");
            }
        }
        if cancelled.status == RunStatus::Cancelled {
            assert_eq!(last, "run.cancelled");
            assert!(
                events
                    .iter()
                    .skip_while(|event| event["type"] != "run.cancelled")
                    .count()
                    == 1
            );
        }
        // The count is of invocations: a cancel may close the call before the patch is written
        // (the run then ends without tool.completed), but nothing is written without one.
        let patched = file(&harness, &run, "shout.py")
            .await
            .unwrap()
            .contains("if not text");
        assert!(!patched || patch.executions() == 1);
        if patch.executions() == 1 && !patched {
            assert_eq!(count(&events, "tool.completed"), 0);
            assert_eq!(last, "run.cancelled");
        }
        outcomes.insert(format!(
            "resolve {} / {}",
            if resolved.is_ok() { "ok" } else { "refused" },
            last
        ));
        harness.check.assert_clean();
    }
    println!("outcomes seen: {outcomes:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resolve_in_one_engine_racing_with_cancel_in_another() {
    for round in 0..25 {
        let harness = Harness::new();
        let patch = Counting::new(apply_patch_tool());
        let owner = Arc::new(patch_engine(&harness, &patch));
        let other = Arc::new(patch_engine(&harness, &patch));
        let (run, request) = waiting(&harness, &owner, &format!("cross-{round}")).await;
        let (resolved, cancelled) = tokio::join!(
            {
                let (owner, run, request) = (owner.clone(), run.clone(), request.clone());
                tokio::spawn(async move { owner.resolve(&run, &request, allow()).await })
            },
            {
                let (other, run) = (other.clone(), run.clone());
                tokio::spawn(async move { other.cancel(&run, None).await })
            }
        );
        let resolved = resolved.unwrap();
        cancelled.unwrap().unwrap();
        // Both engines report the same, durable outcome.
        let seen_by_owner = ended(&owner, &run).await;
        let seen_by_other = ended(&other, &run).await;
        assert_eq!(seen_by_owner.status, seen_by_other.status, "round {round}");
        let events = all_events(&other, &run).await;
        let last = ends_once(&events);
        assert_eq!(
            seen_by_owner.status.as_str(),
            last.trim_start_matches("run.")
        );
        assert!(patch.executions() <= 1);
        match &resolved {
            Ok(_) => assert!(position(&events, "approval.resolved").is_some()),
            Err(error) => {
                assert_eq!(code(error), "request_not_pending", "round {round}: {error}");
                assert_eq!(patch.executions(), 0);
                assert_eq!(count(&events, "tool.started"), 0);
            }
        }
        harness.check.assert_clean();
    }
}

// ---------------------------------------------------------------------------------------------
// Operations through an engine that does not own the run

#[tokio::test]
async fn an_engine_whose_waiting_run_was_taken_over_reports_what_the_store_says() {
    let harness = Harness::new();
    let patch = Counting::new(apply_patch_tool());
    let first = patch_engine(&harness, &patch);
    let second = patch_engine(&harness, &patch);
    let (run, request) = waiting(&harness, &first, "taken-over").await;
    let mut subscription = first.subscribe(&run, 0).await.unwrap();

    // The host answers through the other engine, which recovers the run and finishes it.
    second.resolve(&run, &request, allow()).await.unwrap();
    let done = ended(&second, &run).await;
    assert_eq!(done.status, RunStatus::Completed);
    assert_eq!(patch.executions(), 1);

    // The engine that asked must not report its stale copy.
    let seen = first.result(&run, None).await.unwrap();
    assert_eq!(seen.status, RunStatus::Completed, "{seen:?}");
    assert!(seen.pending.is_empty());
    let page = first.events(&run, 0, Some(1000), None).await.unwrap();
    assert!(
        page.done && page.status == RunStatus::Completed,
        "{:?} {}",
        page.status,
        page.done
    );
    assert!(first.pending(&run).await.unwrap().is_empty());
    // A repeated answer is a duplicate, whichever engine receives it.
    let again = first.resolve(&run, &request, allow()).await.unwrap_err();
    assert_eq!(code(&again), "already_resolved", "{again}");
    let stale = first.resolve(&run, &request, deny()).await.unwrap_err();
    assert_eq!(code(&stale), "request_not_pending");
    // Its subscription delivers the whole log and ends.
    let mut delivered = Vec::new();
    while let Some(Notification::Event(event)) =
        tokio::time::timeout(Duration::from_secs(5), subscription.next())
            .await
            .expect("the subscription never ended")
    {
        delivered.push(serde_json::to_value(&*event).unwrap());
    }
    assert_eq!(delivered, all_events(&second, &run).await);
    assert_eq!(patch.executions(), 1);
    harness.check.assert_clean();
}

/// A tool that blocks until the test releases it, honouring cancellation.
struct Blocking {
    entered: Arc<Notify>,
    release: Arc<Notify>,
    token: Arc<Mutex<Option<CancelToken>>>,
    executions: Arc<AtomicUsize>,
}

impl Blocking {
    fn new() -> Self {
        Self {
            entered: Arc::default(),
            release: Arc::default(),
            token: Arc::default(),
            executions: Arc::default(),
        }
    }

    fn tool(&self, name: &str) -> FnTool {
        let (entered, release, token, executions) = (
            self.entered.clone(),
            self.release.clone(),
            self.token.clone(),
            self.executions.clone(),
        );
        let declaration = spec(
            json!({"name": name, "description": "Blocks until released.", "input_schema": {"type": "object"}, "effects": ["fs.read"], "idempotent": true}),
        );
        FnTool::new(declaration, move |_call, _progress, cancel| {
            let (entered, release, token, executions) = (
                entered.clone(),
                release.clone(),
                token.clone(),
                executions.clone(),
            );
            async move {
                executions.fetch_add(1, Ordering::SeqCst);
                *token.lock().unwrap() = Some(cancel.clone());
                entered.notify_one();
                tokio::select! {
                    _ = release.notified() => Ok(ToolOutput::new(json!({"released": true}))),
                    _ = cancel.cancelled() => Err(ErrorObject::new(reins_protocol::ErrorCode::Cancelled, "cancelled")),
                }
            }
        })
    }

    fn cancelled(&self) -> bool {
        self.token
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(CancelToken::is_cancelled)
    }
}

#[tokio::test]
async fn while_another_engine_executes_the_run_a_repeated_resolve_is_a_duplicate_and_a_signal_a_conflict(
) {
    let harness = Harness::new();
    let blocking = Blocking::new();
    let decide = |call: DecideCall| -> Result<Decision, ErrorObject> {
        let next = match &call.event {
            ControllerEvent::Start => json!({"type": "tool", "name": "slow", "args": {}}),
            _ => json!({"type": "finish", "output": {"done": true}}),
        };
        Ok(Decision::new(Map::new(), action(next)))
    };
    let capabilities = reins_protocol::capability::CapabilitySet::base()
        .with(reins_protocol::capability::Capability::Signal);
    let build = |tool_impl: FnTool| {
        harness
            .builder()
            .controller(
                "c",
                controller(FnController::new(decide).with_capabilities(capabilities)),
            )
            .tool(tool(tool_impl))
            .build()
            .unwrap()
    };
    let owner = build(blocking.tool("slow"));
    let other = build(blocking.tool("slow"));
    let config = config(
        json!({"version": 1, "controller": {"kind": "builtin", "name": "c"}, "tools": ["slow"], "policy": {"default": "defer"}, "grants": ["fs.read"]}),
    );
    let run = owner
        .start(start_params(
            "owned",
            json!({}),
            Some(shout_workspace(&all_grants())),
            config,
        ))
        .await
        .unwrap()
        .run;
    let asked = settle(&owner, &run).await;
    let request = asked.pending[0].id().clone();
    owner.resolve(&run, &request, allow()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), blocking.entered.notified())
        .await
        .unwrap();

    // The owner executes the tool and holds the lease. The other engine must not take over.
    let duplicate = other.resolve(&run, &request, allow()).await.unwrap_err();
    assert_eq!(code(&duplicate), "already_resolved", "{duplicate}");
    let stale = other.resolve(&run, &request, deny()).await.unwrap_err();
    assert_eq!(
        (code(&stale), data(&stale, "state")),
        ("request_not_pending".to_owned(), Some(json!("resolved")))
    );
    let signal = other.signal(&run, json!("hi")).await.unwrap_err();
    assert_eq!(code(&signal), "conflict", "{signal}");
    let resume = other.resume(&run).await.unwrap_err();
    assert_eq!(code(&resume), "conflict");
    assert_eq!(blocking.executions.load(Ordering::SeqCst), 1);

    blocking.release.notify_one();
    let result = ended(&owner, &run).await;
    assert_eq!(result.status, RunStatus::Completed);
    assert_eq!(
        other.result(&run, None).await.unwrap().status,
        RunStatus::Completed
    );
    let events = all_events(&other, &run).await;
    assert_eq!(count(&events, "run.resumed"), 0, "nobody recovered the run");
    assert_eq!(count(&events, "signal.accepted"), 0);
    ends_once(&events);
    harness.check.assert_clean();
}

// ---------------------------------------------------------------------------------------------
// Two engines resume one run at once

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_engines_resuming_an_orphaned_run_at_once_execute_it_once() {
    for round in 0..20 {
        let harness = Harness::new();
        let deploy = Arc::new(
            ScriptedTool::new("deploy", vec![EffectClass::Net], false)
                .then(ToolOutput::new(json!({"deployed": round})))
                .crash_after_effect(1),
        );
        let decide = |call: DecideCall| -> Result<Decision, ErrorObject> {
            let next = match &call.event {
                ControllerEvent::Start => json!({"type": "tool", "name": "deploy", "args": {}}),
                ControllerEvent::Tool {
                    result: Ok(output), ..
                } => json!({"type": "finish", "output": output.value}),
                _ => json!({"type": "fail", "error": {"code": "blocked", "message": "no"}}),
            };
            Ok(Decision::new(Map::new(), action(next)))
        };
        let build = || {
            Arc::new(
                harness
                    .builder()
                    .controller("c", controller(FnController::new(decide)))
                    .tool(deploy.clone())
                    .build()
                    .unwrap(),
            )
        };
        let config = config(
            json!({"version": 1, "controller": {"kind": "builtin", "name": "c"}, "tools": ["deploy"], "policy": {"default": "allow"}, "grants": ["net"]}),
        );
        let dead = build();
        let run = dead
            .start(start_params("orphan", json!({}), None, config))
            .await
            .unwrap()
            .run;
        tokio::time::timeout(Duration::from_secs(5), deploy.crashed().notified())
            .await
            .unwrap();
        drop(dead);
        harness.clock.advance(AFTER_LEASE_MS);

        let (a, b) = (build(), build());
        let (first, second) = tokio::join!(
            {
                let (a, run) = (a.clone(), run.clone());
                tokio::spawn(async move { a.resume(&run).await })
            },
            {
                let (b, run) = (b.clone(), run.clone());
                tokio::spawn(async move { b.resume(&run).await })
            }
        );
        // The engine that loses the race is refused (`conflict`), unless the winner finished the
        // run before the loser looked: `resume` of an ended run reports it and recovers nothing.
        for outcome in [first.unwrap(), second.unwrap()] {
            match outcome {
                Ok(snapshot) => assert!(
                    snapshot.status == RunStatus::Running
                        || snapshot.status == RunStatus::Completed,
                    "{snapshot:?}"
                ),
                Err(error) => assert_eq!(code(&error), "conflict", "round {round}"),
            }
        }
        let result = ended(&a, &run).await;
        assert_eq!(result.status, RunStatus::Completed, "{result:?}");
        assert_eq!(
            b.result(&run, None).await.unwrap().status,
            RunStatus::Completed
        );
        assert_eq!(deploy.total_executions(), 1, "never executed twice");
        assert_eq!(
            deploy.reconciled().len(),
            1,
            "reconciled once, by the winner"
        );
        let events = all_events(&a, &run).await;
        assert_eq!(count(&events, "run.resumed"), 1);
        assert_eq!(count(&events, "effect.reconciled"), 1);
        ends_once(&events);
        harness.check.assert_clean();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_engines_resuming_a_waiting_run_at_once_still_apply_the_approval_once() {
    for round in 0..20 {
        let harness = Harness::new();
        let patch = Counting::new(apply_patch_tool());
        let first = patch_engine(&harness, &patch);
        let (run, request) = waiting(&harness, &first, &format!("waiting-{round}")).await;
        first.shutdown().await;

        let (a, b) = (
            Arc::new(patch_engine(&harness, &patch)),
            Arc::new(patch_engine(&harness, &patch)),
        );
        let (ra, rb) = tokio::join!(
            {
                let (a, run) = (a.clone(), run.clone());
                tokio::spawn(async move { a.resume(&run).await })
            },
            {
                let (b, run) = (b.clone(), run.clone());
                tokio::spawn(async move { b.resume(&run).await })
            }
        );
        for outcome in [ra.unwrap(), rb.unwrap()] {
            match outcome {
                Ok(snapshot) => assert_eq!(snapshot.status, RunStatus::AwaitingApproval),
                Err(error) => assert_eq!(code(&error), "conflict"),
            }
        }
        // The host answers through either engine, then again through the other one.
        let (answer, repeat) = if round % 2 == 0 { (&a, &b) } else { (&b, &a) };
        answer.resolve(&run, &request, allow()).await.unwrap();
        let repeated = repeat.resolve(&run, &request, allow()).await.unwrap_err();
        assert_eq!(
            code(&repeated),
            "already_resolved",
            "round {round}: {repeated}"
        );
        let result = ended(&a, &run).await;
        assert_eq!(result.status, RunStatus::Completed, "{result:?}");
        assert_eq!(ended(&b, &run).await.status, RunStatus::Completed);
        assert_eq!(patch.executions(), 1);
        let events = all_events(&a, &run).await;
        assert_eq!(count(&events, "approval.resolved"), 1);
        assert_eq!(count(&events, "tool.started"), 1);
        ends_once(&events);
        harness.check.assert_clean();
    }
}

// ---------------------------------------------------------------------------------------------
// One decision per revision across engines

/// A controller that blocks in its decision for revision 1 until released, and records what it
/// proposed.
struct Slow {
    entered: Arc<Notify>,
    release: Arc<Notify>,
    tool: &'static str,
}

#[async_trait::async_trait]
impl Controller for Slow {
    async fn decide(&self, call: DecideCall) -> Result<Decision, ErrorObject> {
        let next = match &call.event {
            ControllerEvent::Start => json!({"type": "tool", "name": "first", "args": {}}),
            ControllerEvent::Tool { name, .. } if name.as_str() == "first" => {
                self.entered.notify_one();
                self.release.notified().await;
                json!({"type": "tool", "name": self.tool, "args": {}})
            }
            _ => json!({"type": "finish", "output": {"by": self.tool}}),
        };
        Ok(Decision::new(Map::new(), action(next)))
    }
}

#[tokio::test]
async fn a_decision_from_an_engine_that_lost_the_run_is_not_accepted() {
    let harness = Harness::new();
    let first = Arc::new(ScriptedTool::new("first", vec![], true).then(ToolOutput::new(json!(1))));
    let by_a = Arc::new(ScriptedTool::new("by_a", vec![], true).then(ToolOutput::new(json!("a"))));
    let by_b = Arc::new(ScriptedTool::new("by_b", vec![], true).then(ToolOutput::new(json!("b"))));
    let slow_a = Slow {
        entered: Arc::default(),
        release: Arc::default(),
        tool: "by_a",
    };
    let (entered, release) = (slow_a.entered.clone(), slow_a.release.clone());
    let a = harness
        .builder()
        .controller("c", Arc::new(slow_a))
        .tool(first.clone())
        .tool(by_a.clone())
        .tool(by_b.clone())
        .build()
        .unwrap();
    let config = config(
        json!({"version": 1, "controller": {"kind": "builtin", "name": "c"}, "tools": ["first", "by_a", "by_b"], "policy": {"default": "allow"}}),
    );
    let run = a
        .start(start_params("partitioned", json!({}), None, config))
        .await
        .unwrap()
        .run;
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();

    // Engine A is cut off (its clock and lease renewal stand still) while it waits for the
    // decision of revision 1. Engine B, whose clock is past A's lease, recovers the run and
    // decides revision 1 itself.
    let later = Arc::new(ManualClock::at_example_time());
    later.advance(AFTER_LEASE_MS);
    let slow_b = Slow {
        entered: Arc::default(),
        release: Arc::default(),
        tool: "by_b",
    };
    slow_b.release.notify_one();
    let b = harness
        .builder()
        .clock(later.clone())
        .controller("c", Arc::new(slow_b))
        .tool(first.clone())
        .tool(by_a.clone())
        .tool(by_b.clone())
        .build()
        .unwrap();
    b.resume(&run).await.unwrap();
    let result = ended(&b, &run).await;
    assert_eq!(result.output, Some(json!({"by": "by_b"})));

    // A's controller answers at last. Its decision is for a revision that was decided already.
    release.notify_one();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let events = all_events(&b, &run).await;
    let revision_1: Vec<&Value> = events
        .iter()
        .filter(|event| event["type"] == "step.decided" && event["revision"] == 1)
        .collect();
    assert_eq!(revision_1.len(), 1, "one decision per revision");
    assert_eq!(revision_1[0]["action"]["name"], "by_b");
    assert_eq!(
        by_a.total_executions(),
        0,
        "the superseded decision was never dispatched"
    );
    assert_eq!(by_b.total_executions(), 1);
    assert_eq!(first.total_executions(), 1);
    ends_once(&events);
    assert_eq!(
        a.result(&run, None).await.unwrap().status,
        RunStatus::Completed,
        "A reports the durable state"
    );
    harness.check.assert_clean();
}

// ---------------------------------------------------------------------------------------------
// A cancel accepted elsewhere reaches the call in flight

#[tokio::test]
async fn a_cancel_accepted_by_another_engine_closes_the_call_in_flight() {
    let harness = Harness::new();
    let blocking = Blocking::new();
    let decide = |call: DecideCall| -> Result<Decision, ErrorObject> {
        let next = match &call.event {
            ControllerEvent::Start => json!({"type": "tool", "name": "slow", "args": {}}),
            _ => json!({"type": "finish", "output": {"unexpected": true}}),
        };
        Ok(Decision::new(Map::new(), action(next)))
    };
    let owner = harness
        .builder()
        .controller("c", controller(FnController::new(decide)))
        .tool(tool(blocking.tool("slow")))
        .build()
        .unwrap();
    let other = harness
        .builder()
        .controller("c", controller(FnController::new(decide)))
        .tool(tool(blocking.tool("slow")))
        .build()
        .unwrap();
    let config = config(
        json!({"version": 1, "controller": {"kind": "builtin", "name": "c"}, "tools": ["slow"], "policy": {"default": "allow"}, "grants": ["fs.read"]}),
    );
    let run = owner
        .start(start_params(
            "elsewhere",
            json!({}),
            Some(shout_workspace(&all_grants())),
            config,
        ))
        .await
        .unwrap()
        .run;
    tokio::time::timeout(Duration::from_secs(5), blocking.entered.notified())
        .await
        .unwrap();

    let cancelled = other
        .cancel(&run, Some("from the other process".into()))
        .await
        .unwrap();
    assert_eq!(cancelled.status, RunStatus::Cancelled);
    // The owner learns of it no later than its next lease renewal (a third of the lease).
    harness.clock.advance(20_000);
    for _ in 0..200 {
        if blocking.cancelled() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(blocking.cancelled(), "the call in flight was told to stop");
    assert_eq!(
        owner.result(&run, None).await.unwrap().status,
        RunStatus::Cancelled
    );
    tokio::time::sleep(Duration::from_millis(30)).await;
    let events = all_events(&owner, &run).await;
    assert_eq!(ends_once(&events), "run.cancelled");
    assert_eq!(
        count(&events, "tool.failed") + count(&events, "tool.completed"),
        0,
        "the late outcome changed nothing"
    );
    assert_eq!(blocking.executions.load(Ordering::SeqCst), 1);
    harness.check.assert_clean();
}

// ---------------------------------------------------------------------------------------------
// Two engines share a parent and its children (revision 1.4, sections 10.8 and 10.11)

/// The keys of the tree's children; two slots, so two of them wait for one.
const KEYS: [&str; 4] = ["k0", "k1", "k2", "k3"];

/// spawn the four → join → finish with what was joined.
fn spawning_parent(call: DecideCall) -> Result<Decision, ErrorObject> {
    let mut state = call.state.clone();
    let step = state.get("step").and_then(Value::as_u64).unwrap_or(0);
    state.insert("step".into(), json!(step + 1));
    let event = serde_json::to_value(&call.event).unwrap();
    let next = match (step, event.get("error")) {
        (0, _) => {
            let children: Vec<Value> = KEYS
                .iter()
                .map(|key| json!({"key": key, "controller": "worker", "input": key}))
                .collect();
            json!({"type": "spawn", "children": children})
        }
        (1, None) => json!({"type": "join"}),
        (2, None) => {
            let joined: Vec<Value> = event["value"]["children"]
                .as_array()
                .unwrap()
                .iter()
                .map(|child| json!({"key": child["key"], "status": child["status"], "output": child["output"]}))
                .collect();
            json!({"type": "finish", "output": joined})
        }
        _ => {
            json!({"type": "fail", "error": {"code": "internal", "message": format!("unexpected at step {step}: {event}")}})
        }
    };
    Ok(Decision::new(state, action(next)))
}

/// work → finish with its key.
fn worker(call: DecideCall) -> Result<Decision, ErrorObject> {
    let next = match &call.event {
        ControllerEvent::Start => {
            json!({"type": "tool", "name": "work", "args": {"key": call.input}})
        }
        ControllerEvent::Tool { result: Ok(_), .. } => {
            json!({"type": "finish", "output": {"key": call.input}})
        }
        other => {
            json!({"type": "fail", "error": {"code": "internal", "message": format!("unexpected {}", other.event_type())}})
        }
    };
    Ok(Decision::new(Map::new(), action(next)))
}

/// The children's tool: counts its executions per key, and while `held` returns only once it
/// is released or its call is cancelled (idempotent: a recovery calls it again).
#[derive(Clone, Default)]
struct Work {
    executions: Arc<Mutex<std::collections::BTreeMap<String, usize>>>,
    held: Arc<std::sync::atomic::AtomicBool>,
}

impl Work {
    fn tool(&self) -> FnTool {
        let declaration = spec(json!({
            "name": "work", "description": "Works for a while.", "input_schema": {"type": "object"},
            "effects": ["fs.read"], "idempotent": true
        }));
        let work = self.clone();
        FnTool::new(declaration, move |call, _progress, cancel| {
            let work = work.clone();
            async move {
                let key = call.args["key"].as_str().unwrap().to_owned();
                *work
                    .executions
                    .lock()
                    .unwrap()
                    .entry(key.clone())
                    .or_default() += 1;
                while work.held.load(Ordering::SeqCst) {
                    if cancel.is_cancelled() {
                        return Err(ErrorObject::new(
                            reins_protocol::ErrorCode::Cancelled,
                            "the call was cancelled",
                        ));
                    }
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
                Ok(ToolOutput::new(json!({"key": key})))
            }
        })
    }

    fn executions(&self) -> std::collections::BTreeMap<String, usize> {
        self.executions.lock().unwrap().clone()
    }
}

/// An engine of the tree whose supervisor drives at most `engine_active` children at once.
fn tree_engine(harness: &Harness, work: &Work, engine_active: u64) -> Arc<Engine> {
    Arc::new(
        harness
            .builder()
            .watch_ms(5)
            .children(ChildSettings::default().with_engine_active(engine_active))
            .controller(
                "parent",
                controller(
                    FnController::new(spawning_parent)
                        .with_capabilities(reins_protocol::capability::CapabilitySet::all()),
                ),
            )
            .controller(
                "worker",
                controller(
                    FnController::new(worker)
                        .with_capabilities(reins_protocol::capability::CapabilitySet::all()),
                ),
            )
            .tool(tool(work.tool()))
            .build()
            .unwrap(),
    )
}

async fn start_tree(engine: &Engine, name: &str) -> RunId {
    let config = config(json!({
        "version": 1,
        "controller": {"kind": "builtin", "name": "parent"},
        "tools": ["work"],
        "policy": {"default": "allow"},
        "grants": ["fs.read"],
        "budget": {"max_steps": 40, "max_concurrency": 2}
    }));
    let workspace = reins_core::workspace::MemoryWorkspaces::spec(
        &[("notes.txt", "notes\n")],
        vec![EffectClass::FsRead],
    );
    engine
        .start(start_params(name, json!({}), Some(workspace), config))
        .await
        .unwrap()
        .run
}

fn tree_child(parent: &str, key: &str) -> RunId {
    RunId::new(format!("{parent}/0/{key}")).unwrap()
}

/// What the tree's results must have, whichever engine drove what: the parent completed with
/// every child joined, each child created and ended once, and nothing else created.
async fn check_tree(
    harness: &Harness,
    engine: &Engine,
    parent: &RunId,
    baseline: &Value,
    case: &str,
) -> Vec<Vec<Value>> {
    let result = ended(engine, parent).await;
    assert_eq!(result.status, RunStatus::Completed, "{case}: {result:?}");
    assert_eq!(result.output.as_ref(), Some(baseline), "{case}");
    assert_eq!(result.usage.steps, 3 + 2 * KEYS.len() as u64, "{case}");
    let events = all_events(engine, parent).await;
    ends_once(&events);
    assert_eq!(count(&events, "child.started"), KEYS.len(), "{case}");
    assert_eq!(count(&events, "child.finished"), KEYS.len(), "{case}");
    let mut logs = Vec::new();
    for key in KEYS {
        let run = tree_child(parent.as_str(), key);
        let events = all_events(engine, &run).await;
        assert_eq!(count(&events, "run.started"), 1, "{case}: {run}");
        assert_eq!(ends_once(&events), "run.completed", "{case}: {run}");
        logs.push(events);
    }
    let mut runs: Vec<String> = harness
        .store
        .runs()
        .await
        .unwrap()
        .iter()
        .filter(|run| run.as_str().starts_with(parent.as_str()))
        .map(|run| run.as_str().to_owned())
        .collect();
    runs.sort();
    let mut expected: Vec<String> = KEYS
        .iter()
        .map(|key| tree_child(parent.as_str(), key).as_str().to_owned())
        .collect();
    expected.insert(0, parent.as_str().to_owned());
    assert_eq!(runs, expected, "{case}: no child created twice, none lost");
    harness.check.assert_clean();
    logs
}

/// One engine starts a parent while another recovers what it can over and over, as runtimes
/// over one store do: the children are driven by whichever engine activates them first, never
/// by both, and the tree's result is that of one engine alone. The first engine's supervisor
/// drives one child at a time (`children.engine_active`), so the other always drives some. Then
/// the engine that drives the parent dies while it waits for its children to join: another one
/// resumes the parent alone, and its supervisor takes over the children the dead engine was
/// driving once their leases expire and admits the ones that still wait.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_engines_share_a_parent_and_its_children() {
    let baseline = {
        let harness = Harness::new();
        let work = Work::default();
        let engine = tree_engine(&harness, &work, 64);
        let parent = start_tree(&engine, "tree").await;
        let result = ended(&engine, &parent).await;
        assert_eq!(result.status, RunStatus::Completed, "{result:?}");
        result.output.unwrap()
    };
    assert_eq!(baseline.as_array().unwrap().len(), KEYS.len());

    for round in 0..10 {
        let case = format!("round {round}");
        let harness = Harness::new();
        // The two engines count their calls apart.
        let (work_a, work_b) = (Work::default(), Work::default());
        let (a, b) = (
            tree_engine(&harness, &work_a, 1),
            tree_engine(&harness, &work_b, 64),
        );
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let recovering = {
            let (b, stop) = (b.clone(), stop.clone());
            tokio::spawn(async move {
                while !stop.load(Ordering::SeqCst) {
                    // Runs leased by the other engine are refused; that is the point.
                    let _ = b.recover_all().await;
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
        };
        // The one child the first engine drives is held until the other engine drives one too:
        // how soon that is depends on the machine's timers.
        work_a.held.store(true, Ordering::SeqCst);
        let parent = start_tree(&a, "tree").await;
        for _ in 0..5000 {
            if !work_b.executions().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        work_a.held.store(false, Ordering::SeqCst);
        check_tree(&harness, &a, &parent, &baseline, &case).await;
        stop.store(true, Ordering::SeqCst);
        recovering.await.unwrap();
        let (by_a, by_b) = (work_a.executions(), work_b.executions());
        for key in KEYS {
            assert_eq!(
                by_a.get(key).unwrap_or(&0) + by_b.get(key).unwrap_or(&0),
                1,
                "{case}: {key}'s call ran once, in one engine: {by_a:?} {by_b:?}"
            );
        }
        assert!(!by_b.is_empty(), "{case}: the other engine drove a child");
    }

    // The engine that drives the parent dies while the parent waits in its join.
    let harness = Harness::new();
    let work = Work::default();
    work.held.store(true, Ordering::SeqCst);
    let a = tree_engine(&harness, &work, 64);
    let parent = start_tree(&a, "joining").await;
    for _ in 0..2000 {
        if work.executions().len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    assert_eq!(work.executions().len(), 2, "two children run, two wait");
    let joining = wait_for_events(&a, &parent, |events| {
        events
            .iter()
            .any(|event| event["type"] == "step.decided" && event["action"]["type"] == "join")
    })
    .await;
    assert_eq!(count(&joining, "child.finished"), 0);
    drop(a);
    harness.clock.advance(AFTER_LEASE_MS);
    work.held.store(false, Ordering::SeqCst);

    let b = tree_engine(&harness, &work, 64);
    b.resume(&parent).await.unwrap();
    let logs = check_tree(&harness, &b, &parent, &baseline, "joining").await;
    let executions = work.executions();
    for (key, events) in KEYS.iter().zip(&logs) {
        // The two children the dead engine drove are resumed and call again; the two that
        // waited for a slot are started by the new engine as if nothing happened.
        let ran = usize::from(key == &"k0" || key == &"k1");
        assert_eq!(count(events, "run.resumed"), ran, "{key}");
        assert_eq!(executions[*key], 1 + ran, "{key}");
    }
    let parent_events = all_events(&b, &parent).await;
    assert_eq!(count(&parent_events, "run.resumed"), 1);
}
