//! Why a call stops, and how long a call is given (H4, R4 and G4 of step 8; specification
//! sections 6.1, 6.5, 7.8 and 10.7, revision 1.4).
//!
//! * Every call the engine makes (decide, policy query, model, tool) has a token of its own, a
//!   child of the run's. A deadline cancels it with `DeadlineExceeded` before the call is
//!   dropped; a cancelled run reaches it with `Cancelled`.
//! * A host policy is given the time the engine really waits, and a token.
//! * A decide request carries `deadline_ms`, the remaining wait, exactly when the run
//!   negotiated the capability `deadline`; a request sent again differs only in it.

mod support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use reins_core::call::{CancelToken, StopReason};
use reins_core::controller::{Controller, DecideCall, Decision};
use reins_core::policy::Policy;
use reins_core::tool::{FnTool, ToolOutput};
use reins_core::wire::{MessageKind, SchemaCheck, Tap};
use reins_protocol::adapter::{PolicyDecision, PolicyQuery};
use reins_protocol::capability::{Capability, CapabilitySet};
use reins_protocol::common::{PolicyDecisionKind, RunStatus};
use reins_protocol::controller::{Action, ControllerEvent};
use reins_protocol::schema::Definition;
use reins_protocol::ErrorObject;
use serde_json::{json, Map, Value};
use support::*;
use tokio::sync::Notify;

fn action(value: Value) -> Action {
    serde_json::from_value(value).unwrap()
}

/// What a call saw: the deadline it was given and the reason it was told to stop.
#[derive(Default)]
struct Seen {
    deadlines: Mutex<Vec<Option<u64>>>,
    reasons: Mutex<Vec<Option<StopReason>>>,
    entered: Notify,
}

impl Seen {
    fn deadlines(&self) -> Vec<Option<u64>> {
        self.deadlines.lock().unwrap().clone()
    }

    fn reasons(&self) -> Vec<Option<StopReason>> {
        self.reasons.lock().unwrap().clone()
    }

    /// Wait until the token is cancelled, then record why.
    async fn stop(&self, cancel: &CancelToken) {
        self.entered.notify_one();
        cancel.cancelled().await;
        self.reasons.lock().unwrap().push(cancel.reason());
    }

    async fn entered(&self) {
        tokio::time::timeout(Duration::from_secs(5), self.entered.notified())
            .await
            .expect("the call started");
    }

    async fn stopped(&self) -> Vec<Option<StopReason>> {
        for _ in 0..500 {
            let reasons = self.reasons();
            if !reasons.is_empty() {
                return reasons;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        panic!("the call was never told to stop");
    }
}

/// A controller that runs one tool, then finishes with what the tool returned (or the error's
/// code). With `hang` set, the decision of that revision waits for its token instead.
struct Recorder {
    seen: Arc<Seen>,
    hang: Option<u64>,
    capabilities: CapabilitySet,
}

#[async_trait]
impl Controller for Recorder {
    async fn decide(&self, _call: DecideCall) -> Result<Decision, ErrorObject> {
        unreachable!("the engine calls decide_within")
    }

    async fn decide_within(
        &self,
        call: DecideCall,
        deadline_ms: Option<u64>,
        cancel: CancelToken,
    ) -> Result<Decision, ErrorObject> {
        self.seen.deadlines.lock().unwrap().push(deadline_ms);
        if self.hang == Some(call.revision) {
            self.seen.stop(&cancel).await;
            return Err(ErrorObject::new(
                reins_protocol::ErrorCode::Cancelled,
                "stopped",
            ));
        }
        let next = match &call.event {
            ControllerEvent::Start => json!({"type": "tool", "name": "work", "args": {}}),
            ControllerEvent::Tool {
                result: Ok(output), ..
            } => json!({"type": "finish", "output": output.value}),
            ControllerEvent::Tool {
                result: Err(error), ..
            } => json!({"type": "finish", "output": {"code": error.code.as_str()}}),
            other => {
                json!({"type": "fail", "error": {"code": "internal", "message": format!("unexpected {}", other.event_type())}})
            }
        };
        Ok(Decision::new(Map::new(), action(next)))
    }

    fn capabilities(&self) -> CapabilitySet {
        self.capabilities
    }
}

/// The tool `work`: answers at once, or with `hang` waits for its token.
fn work(seen: Arc<Seen>, hang: bool) -> FnTool {
    let spec = spec(json!({
        "name": "work",
        "description": "Work for a while.",
        "input_schema": {"type": "object"},
        "effects": [],
        "idempotent": true
    }));
    FnTool::new(spec, move |_call, _progress, cancel| {
        let seen = seen.clone();
        async move {
            if hang {
                seen.stop(&cancel).await;
                return Err(ErrorObject::new(
                    reins_protocol::ErrorCode::Cancelled,
                    "stopped",
                ));
            }
            Ok(ToolOutput::new(json!({"worked": true})))
        }
    })
}

/// A host policy that records what it was given; with `hang` it waits for its token.
struct Gate {
    seen: Arc<Seen>,
    hang: bool,
}

#[async_trait]
impl Policy for Gate {
    async fn decide(&self, _query: PolicyQuery) -> PolicyDecision {
        unreachable!("the engine calls decide_within")
    }

    async fn decide_within(
        &self,
        _query: PolicyQuery,
        deadline_ms: u64,
        cancel: CancelToken,
    ) -> PolicyDecision {
        self.seen.deadlines.lock().unwrap().push(Some(deadline_ms));
        if self.hang {
            self.seen.stop(&cancel).await;
        }
        PolicyDecision {
            decision: PolicyDecisionKind::Allow,
            reason: None,
            deadline_ms: None,
        }
    }
}

fn run_config(extra: Value) -> reins_protocol::config::RunConfig {
    let mut value = json!({
        "version": 1,
        "controller": {"kind": "builtin", "name": "c"},
        "tools": ["work"],
        "policy": {"default": "allow"},
        "deadlines": {"decide_ms": 30_000, "tool_ms": 10_000}
    });
    for (key, member) in extra.as_object().unwrap() {
        value[key] = member.clone();
    }
    config(value)
}

/// Every decide request the engine writes, besides validating every message.
#[derive(Default)]
struct Requests {
    check: SchemaCheck,
    sent: Mutex<Vec<Value>>,
}

impl Tap for Requests {
    fn message(&self, kind: MessageKind, message: &Value) {
        self.check.message(kind, message);
        if kind == MessageKind::DecideRequest {
            self.sent.lock().unwrap().push(message.clone());
        }
    }
}

// ---------------------------------------------------------------------------------- H4

#[tokio::test]
async fn a_deadline_sets_the_reason_before_the_call_is_dropped() {
    // The tool, the controller and the host policy each wait for their token past the deadline.
    for kind in ["tool", "controller", "policy"] {
        let harness = Harness::new();
        let seen = Arc::new(Seen::default());
        let calls = Arc::new(Seen::default());
        let engine = harness
            .builder()
            .controller(
                "c",
                Arc::new(Recorder {
                    seen: calls.clone(),
                    hang: (kind == "controller").then_some(0),
                    capabilities: CapabilitySet::base(),
                }),
            )
            .tool(tool(work(seen.clone(), kind == "tool")))
            .policy(
                "p",
                Arc::new(Gate {
                    seen: seen.clone(),
                    hang: kind == "policy",
                }),
            )
            .build()
            .unwrap();
        let config = run_config(json!({"policy": {"kind": "host", "name": "p"}}));
        let run = engine
            .start(start_params(kind, json!({}), None, config))
            .await
            .unwrap()
            .run;
        let waiting = if kind == "controller" { &calls } else { &seen };
        waiting.entered().await;
        harness.clock.advance(30_000);
        assert_eq!(
            waiting.stopped().await,
            [Some(StopReason::DeadlineExceeded)],
            "{kind}: the call learns that its deadline passed, not that it was cancelled"
        );
        let result = ended(&engine, &run).await;
        assert!(result.status.is_final(), "{kind}: {result:?}");
        harness.check.assert_clean();
    }
}

#[tokio::test]
async fn a_run_cancel_reaches_every_call_with_reason_cancelled() {
    for kind in ["tool", "controller", "policy"] {
        let harness = Harness::new();
        let seen = Arc::new(Seen::default());
        let calls = Arc::new(Seen::default());
        let engine = harness
            .builder()
            .controller(
                "c",
                Arc::new(Recorder {
                    seen: calls.clone(),
                    hang: (kind == "controller").then_some(0),
                    capabilities: CapabilitySet::base(),
                }),
            )
            .tool(tool(work(seen.clone(), kind == "tool")))
            .policy(
                "p",
                Arc::new(Gate {
                    seen: seen.clone(),
                    hang: kind == "policy",
                }),
            )
            .build()
            .unwrap();
        let config = run_config(json!({"policy": {"kind": "host", "name": "p"}}));
        let run = engine
            .start(start_params(kind, json!({}), None, config))
            .await
            .unwrap()
            .run;
        let waiting = if kind == "controller" { &calls } else { &seen };
        waiting.entered().await;
        engine.cancel(&run, Some("enough".into())).await.unwrap();
        assert_eq!(
            waiting.stopped().await,
            [Some(StopReason::Cancelled)],
            "{kind}"
        );
        assert_eq!(
            engine.result(&run, None).await.unwrap().status,
            RunStatus::Cancelled
        );
        harness.check.assert_clean();
    }
}

// ---------------------------------------------------------------------------------- R4

#[tokio::test]
async fn a_policy_is_given_the_time_the_engine_waits() {
    let harness = Harness::new();
    let seen = Arc::new(Seen::default());
    let engine = harness
        .builder()
        .controller(
            "c",
            Arc::new(Recorder {
                seen: Arc::new(Seen::default()),
                hang: None,
                capabilities: CapabilitySet::base(),
            }),
        )
        .tool(tool(work(Arc::new(Seen::default()), false)))
        .policy(
            "p",
            Arc::new(Gate {
                seen: seen.clone(),
                hang: false,
            }),
        )
        .build()
        .unwrap();
    // `max_elapsed_ms` leaves 1 500 ms of the 30 000 ms `decide_ms`.
    let config = run_config(json!({
        "policy": {"kind": "host", "name": "p"},
        "budget": {"max_elapsed_ms": 1_500}
    }));
    let run = engine
        .start(start_params("policy-wait", json!({}), None, config))
        .await
        .unwrap()
        .run;
    let result = ended(&engine, &run).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(seen.deadlines(), [Some(1_500)]);

    // Without a budget the policy has the whole `decide_ms`.
    let run = engine
        .start(start_params(
            "policy-wait-all",
            json!({}),
            None,
            run_config(json!({"policy": {"kind": "host", "name": "p"}})),
        ))
        .await
        .unwrap()
        .run;
    ended(&engine, &run).await;
    assert_eq!(seen.deadlines(), [Some(1_500), Some(30_000)]);
    harness.check.assert_clean();
}

#[tokio::test]
async fn a_policy_query_is_cancelled_with_its_run() {
    let harness = Harness::new();
    let seen = Arc::new(Seen::default());
    let engine = harness
        .builder()
        .controller(
            "c",
            Arc::new(Recorder {
                seen: Arc::new(Seen::default()),
                hang: None,
                capabilities: CapabilitySet::base(),
            }),
        )
        .tool(tool(work(Arc::new(Seen::default()), false)))
        .policy(
            "p",
            Arc::new(Gate {
                seen: seen.clone(),
                hang: true,
            }),
        )
        .build()
        .unwrap();
    let run = engine
        .start(start_params(
            "policy-cancel",
            json!({}),
            None,
            run_config(json!({"policy": {"kind": "host", "name": "p"}})),
        ))
        .await
        .unwrap()
        .run;
    seen.entered().await;
    engine.cancel(&run, None).await.unwrap();
    assert_eq!(seen.stopped().await, [Some(StopReason::Cancelled)]);
    harness.check.assert_clean();
}

// ---------------------------------------------------------------------------------- G4

async fn deadline_run(
    capabilities: CapabilitySet,
    budget: Option<u64>,
) -> (Arc<Seen>, Arc<Requests>) {
    let harness = Harness::new();
    let seen = Arc::new(Seen::default());
    let requests = Arc::new(Requests::default());
    let engine = harness
        .builder()
        .tap(requests.clone())
        .controller(
            "c",
            Arc::new(Recorder {
                seen: seen.clone(),
                hang: None,
                capabilities,
            }),
        )
        .tool(tool(work(Arc::new(Seen::default()), false)))
        .build()
        .unwrap();
    let extra = match budget {
        Some(max) => json!({"budget": {"max_elapsed_ms": max}}),
        None => json!({}),
    };
    let run = engine
        .start(start_params("deadline", json!({}), None, run_config(extra)))
        .await
        .unwrap()
        .run;
    let result = ended(&engine, &run).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    requests.check.assert_clean();
    (seen, requests)
}

#[tokio::test]
async fn decide_requests_carry_the_remaining_deadline() {
    let with = CapabilitySet::base().with(Capability::Deadline);
    let (seen, requests) = deadline_run(with, Some(1_500)).await;
    assert_eq!(seen.deadlines(), [Some(1_500), Some(1_500)]);
    let sent = requests.sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 2);
    for request in &sent {
        assert_eq!(request["deadline_ms"], 1_500, "{request}");
        Definition::DECIDE_REQUEST.validate(request).unwrap();
    }

    // Without a budget, the configured `decide_ms`.
    let (seen, requests) = deadline_run(with, None).await;
    assert_eq!(seen.deadlines(), [Some(30_000), Some(30_000)]);
    assert!(requests
        .sent
        .lock()
        .unwrap()
        .iter()
        .all(|request| request["deadline_ms"] == 30_000));
}

#[tokio::test]
async fn without_the_capability_no_deadline_is_sent() {
    let (seen, requests) = deadline_run(CapabilitySet::base(), Some(1_500)).await;
    assert_eq!(seen.deadlines(), [None, None]);
    for request in requests.sent.lock().unwrap().iter() {
        assert!(request.get("deadline_ms").is_none(), "{request}");
        Definition::DECIDE_REQUEST_BASE
            .validate(request)
            .unwrap_or_else(|issues| panic!("{request}: {issues:?}"));
    }
}

#[tokio::test]
async fn a_resent_request_differs_only_in_deadline_ms() {
    let harness = Harness::new();
    let requests = Arc::new(Requests::default());
    let build = |hang: Option<u64>| {
        harness
            .builder()
            .tap(requests.clone())
            .controller(
                "c",
                Arc::new(Recorder {
                    seen: Arc::new(Seen::default()),
                    hang,
                    capabilities: CapabilitySet::base().with(Capability::Deadline),
                }),
            )
            .tool(tool(work(Arc::new(Seen::default()), false)))
            .build()
            .unwrap()
    };
    // The first process sends the request of revision 1 and dies before the decision.
    let first = build(Some(1));
    let run = first
        .start(start_params(
            "resent",
            json!({}),
            None,
            run_config(json!({})),
        ))
        .await
        .unwrap()
        .run;
    for _ in 0..500 {
        if requests.sent.lock().unwrap().len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    drop(first);
    harness.clock.advance(61_000);

    let second = build(None);
    second.resume(&run).await.unwrap();
    let result = ended(&second, &run).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    let sent = requests.sent.lock().unwrap().clone();
    let resent: Vec<&Value> = sent.iter().filter(|r| r["id"] == "resent/1").collect();
    assert_eq!(resent.len(), 2, "{sent:#?}");
    let without = |request: &Value| {
        let mut request = request.clone();
        let deadline = request.as_object_mut().unwrap().remove("deadline_ms");
        assert!(
            deadline.as_ref().and_then(Value::as_u64).is_some(),
            "{request}"
        );
        request
    };
    assert_eq!(without(resent[0]), without(resent[1]));
    requests.check.assert_clean();
}
