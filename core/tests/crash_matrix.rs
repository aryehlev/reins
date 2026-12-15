//! Interrupt at each persistence boundary (plan, release tests; specification section 10.3).
//!
//! One run exercises every kind of step the engine persists: a model call, a tool that is not
//! idempotent and that policy defers to the host (a patch, bound to the file it changes), an
//! idempotent check that returns evidence, a second non-idempotent tool that the engine can
//! reconcile (a changelog entry, which changes the revision the evidence was bound to), a
//! `finish` that the verification gate rejects (capability `verify`), a second check, and the
//! accepted `finish`. The store then fails, and separately "crashes" (the write takes effect but
//! the engine never learns so), at every single write of that run in turn; fresh engines over the
//! same store and file system carry on as a host would, allowing every approval request.
//!
//! In every case: the final result is identical (except call IDs, sequence numbers and time), the
//! patch and the changelog entry happen exactly once, the log is contiguous, every decide request
//! sent again after a recovery has the same content, and every message validates.

mod support;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use reins_core::call::{CancelToken, ProgressSink};
use reins_core::controller::{DecideCall, Decision, FnController};
use reins_core::engine::Engine;
use reins_core::model::ScriptedProvider;
use reins_core::store::Store;
use reins_core::testing::{Fault, FaultyStore};
use reins_core::tool::{FnTool, Reconciliation, ScriptedTool, Tool, ToolCall, ToolOutput};
use reins_core::wire::{MessageKind, SchemaCheck, Tap};
use reins_protocol::capability::{Capability, CapabilitySet};
use reins_protocol::common::{EffectClass, RunStatus, ToolSpec};
use reins_protocol::controller::{Action, ControllerEvent};
use reins_protocol::host::{ApprovalResponse, ResolveResponse, ResultResult, StartParams};
use reins_protocol::ident::RunId;
use reins_protocol::ErrorObject;
use serde_json::{json, Map, Value};
use support::*;

const PATCHED: &str =
    "def shout(text):\n    if not text:\n        return \"\"\n    return text.upper() + \"!\"\n";
const ENTRY: &str = "- shout() returns an empty string for empty input\n";
/// More than the engine's lease (60 s): the lease of a dead owner has expired.
const AFTER_LEASE_MS: u64 = 61_000;

fn action(value: Value) -> Action {
    serde_json::from_value(value).unwrap()
}

/// model → apply_patch (deferred) → check → changelog → finish (rejected: the evidence is for the
/// revision before the changelog) → check → finish.
fn decide(call: DecideCall) -> Result<Decision, ErrorObject> {
    let mut state = call.state.clone();
    let checks = state.get("checks").and_then(Value::as_u64).unwrap_or(0);
    let next = match &call.event {
        ControllerEvent::Start => {
            json!({"type": "model", "name": "coder", "args": {"task": call.input["task"]}})
        }
        ControllerEvent::Model {
            result: Ok(value), ..
        } => json!({"type": "tool", "name": "apply_patch", "args": {"patch": value["patch"]}}),
        ControllerEvent::Tool {
            name,
            result: Ok(_),
        } if name.as_str() == "apply_patch" => {
            state.insert("checks".into(), json!(1));
            json!({"type": "tool", "name": "check", "args": {}})
        }
        ControllerEvent::Tool {
            name,
            result: Ok(_),
        } if name.as_str() == "check" && checks == 1 => {
            json!({"type": "tool", "name": "changelog", "args": {"entry": ENTRY}})
        }
        ControllerEvent::Tool {
            name,
            result: Ok(_),
        } if name.as_str() == "changelog" => json!({"type": "finish", "output": {"patched": true}}),
        ControllerEvent::Finish { error } => {
            state.insert("checks".into(), json!(2));
            state.insert(
                "missing".into(),
                error
                    .data
                    .as_ref()
                    .map(|data| data["missing"].clone())
                    .unwrap_or_default(),
            );
            json!({"type": "tool", "name": "check", "args": {}})
        }
        ControllerEvent::Tool {
            name,
            result: Ok(_),
        } if name.as_str() == "check" => json!({"type": "finish", "output": {"patched": true}}),
        ControllerEvent::Tool {
            result: Err(error), ..
        }
        | ControllerEvent::Model {
            result: Err(error), ..
        } => {
            json!({"type": "fail", "error": {"code": "blocked", "message": "an action failed", "data": {"cause": error.to_value()}}})
        }
        other => {
            json!({"type": "fail", "error": {"code": "internal", "message": format!("unexpected {}", other.event_type())}})
        }
    };
    Ok(Decision::new(state, action(next)))
}

/// The patch tool, counting its executions, with reconciliation from the file content.
struct Patch {
    inner: FnTool,
    executions: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl Tool for Patch {
    fn spec(&self) -> ToolSpec {
        self.inner.spec()
    }

    fn patch(&self, args: &Map<String, Value>) -> Option<String> {
        self.inner.patch(args)
    }

    async fn invoke(
        &self,
        call: ToolCall,
        progress: ProgressSink,
        cancel: CancelToken,
    ) -> Result<ToolOutput, ErrorObject> {
        self.executions.fetch_add(1, Ordering::SeqCst);
        self.inner.invoke(call, progress, cancel).await
    }

    async fn reconcile(&self, call: ToolCall) -> Reconciliation {
        let Some(workspace) = call.workspace else {
            return Reconciliation::Unknown;
        };
        let content = workspace
            .read("shout.py")
            .await
            .ok()
            .flatten()
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
        match content.as_deref() {
            Some(PATCHED) => match workspace.revision().await {
                Ok(revision) => {
                    Reconciliation::Applied(ToolOutput::new(json!({"revision": revision})))
                }
                Err(_) => Reconciliation::Unknown,
            },
            Some(SHOUT) => Reconciliation::NotApplied,
            _ => Reconciliation::Unknown,
        }
    }
}

/// Appends an entry to CHANGELOG.md. Not idempotent (twice means two entries); it reconciles by
/// looking for its entry.
struct Changelog {
    executions: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl Tool for Changelog {
    fn spec(&self) -> ToolSpec {
        spec(json!({
            "name": "changelog",
            "description": "Append an entry to CHANGELOG.md.",
            "input_schema": {"type": "object", "properties": {"entry": {"type": "string"}}, "required": ["entry"], "additionalProperties": false},
            "output_schema": {"type": "object", "properties": {"revision": {"type": "string"}}, "required": ["revision"], "additionalProperties": false},
            "effects": ["fs.read", "fs.write"],
            "idempotent": false
        }))
    }

    fn paths(&self, _args: &Map<String, Value>) -> Option<Vec<String>> {
        Some(vec!["CHANGELOG.md".into()])
    }

    async fn invoke(
        &self,
        call: ToolCall,
        _progress: ProgressSink,
        _cancel: CancelToken,
    ) -> Result<ToolOutput, ErrorObject> {
        self.executions.fetch_add(1, Ordering::SeqCst);
        let workspace = call.workspace.ok_or_else(|| {
            ErrorObject::new(reins_protocol::ErrorCode::ToolFailed, "no workspace")
        })?;
        let mut content = workspace.read("CHANGELOG.md").await?.unwrap_or_default();
        content.extend_from_slice(call.args["entry"].as_str().unwrap_or_default().as_bytes());
        let revision = workspace.write("CHANGELOG.md", Some(content)).await?;
        Ok(ToolOutput::new(json!({"revision": revision})))
    }

    async fn reconcile(&self, call: ToolCall) -> Reconciliation {
        let Some(workspace) = call.workspace else {
            return Reconciliation::Unknown;
        };
        let entry = call.args["entry"].as_str().unwrap_or_default().to_owned();
        let Ok(content) = workspace.read("CHANGELOG.md").await else {
            return Reconciliation::Unknown;
        };
        let text = content
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default();
        if text.contains(&entry) {
            match workspace.revision().await {
                Ok(revision) => {
                    Reconciliation::Applied(ToolOutput::new(json!({"revision": revision})))
                }
                Err(_) => Reconciliation::Unknown,
            }
        } else {
            Reconciliation::NotApplied
        }
    }
}

/// Every decide request by ID, besides validating every message.
#[derive(Default)]
struct Requests {
    check: SchemaCheck,
    sent: Mutex<BTreeMap<String, Vec<Value>>>,
}

impl Tap for Requests {
    fn message(&self, kind: MessageKind, message: &Value) {
        self.check.message(kind, message);
        if kind == MessageKind::DecideRequest {
            self.sent
                .lock()
                .unwrap()
                .entry(message["id"].as_str().unwrap().to_owned())
                .or_default()
                .push(message.clone());
        }
    }
}

impl Requests {
    /// Asserts that a request sent again has the same content; returns how many were resent.
    fn resent_unchanged(&self, case: &str) -> usize {
        let mut resent = 0;
        for (id, sent) in self.sent.lock().unwrap().iter() {
            resent += sent.len() - 1;
            assert!(
                sent.iter().all(|request| request == &sent[0]),
                "{case}: request {id} changed when sent again: {sent:#?}"
            );
        }
        resent
    }
}

/// The code of one deployment: every engine of a case uses the same instances.
struct Deployment {
    provider: Arc<ScriptedProvider>,
    patch: Arc<AtomicUsize>,
    changelog: Arc<AtomicUsize>,
    check: Arc<ScriptedTool>,
    requests: Arc<Requests>,
}

impl Deployment {
    fn new() -> Self {
        let check = ScriptedTool::new("check", vec![EffectClass::FsRead, EffectClass::Exec], true)
            .then(ToolOutput::new(json!({"passed": true})).with_evidence(
                "tests".parse().unwrap(),
                true,
                Some("first check"),
            ))
            .then(ToolOutput::new(json!({"passed": true})).with_evidence(
                "tests".parse().unwrap(),
                true,
                Some("second check"),
            ));
        Self {
            provider: provider(&[("coder", json!({"patch": SECOND_PATCH}))]),
            patch: Arc::default(),
            changelog: Arc::default(),
            check: Arc::new(check),
            requests: Arc::default(),
        }
    }

    fn engine(&self, harness: &Harness, store: Arc<dyn Store>) -> Engine {
        let capabilities = CapabilitySet::base()
            .with(Capability::Verify)
            .with(Capability::Budget);
        harness
            .builder()
            .store(store)
            .tap(self.requests.clone())
            .controller(
                "pipeline",
                controller(FnController::new(decide).with_capabilities(capabilities)),
            )
            .model_provider("scripted", self.provider.clone())
            .tool(tool(Patch {
                inner: apply_patch_tool(),
                executions: self.patch.clone(),
            }))
            .tool(tool(Changelog {
                executions: self.changelog.clone(),
            }))
            .tool(self.check.clone())
            .build()
            .unwrap()
    }
}

fn params() -> StartParams {
    let config = config(json!({
        "version": 1,
        "controller": {"kind": "builtin", "name": "pipeline"},
        "models": {"coder": {"provider": "scripted"}},
        "tools": ["apply_patch", "check", "changelog"],
        "policy": {"default": "allow", "rules": [{"tool": "apply_patch", "decision": "defer"}]},
        "verify": {"require": ["tests"]},
        "grants": ["fs.read", "fs.write", "exec"],
        "budget": {"max_steps": 50, "max_elapsed_ms": 3_600_000}
    }));
    start_params(
        "matrix",
        json!({"task": TASK}),
        Some(shout_workspace(&all_grants())),
        config,
    )
}

fn allow() -> ResolveResponse {
    let mut response = ApprovalResponse::allow();
    response.identity = Some("reviewer".into());
    ResolveResponse::Approval(response)
}

/// Act as a host that allows every approval request, until the run is in a final state. Returns
/// false when the store went away (the injected fault) first.
async fn host(engine: &Engine, run: &RunId, faulty: Option<&FaultyStore>) -> bool {
    let tripped = || faulty.is_some_and(FaultyStore::tripped);
    let mut after = 0;
    for _ in 0..4000 {
        if tripped() {
            return false;
        }
        // Reads only: `result` of a run that has not ended stores the partial diff, which would
        // be a write and make the boundaries depend on how often the host polls.
        let page = match engine.events(run, after, Some(1000), Some(10)).await {
            Ok(page) => page,
            Err(error) => {
                assert!(tripped(), "events failed without a fault: {error}");
                return false;
            }
        };
        after = page.next;
        if page.status.is_final() {
            return true;
        }
        if page.status != RunStatus::AwaitingApproval {
            continue;
        }
        let pending = match engine.pending(run).await {
            Ok(pending) => pending,
            Err(error) => {
                assert!(tripped(), "pending failed without a fault: {error}");
                return false;
            }
        };
        for request in pending {
            match engine.resolve(run, request.id(), allow()).await {
                Ok(_) => {}
                Err(error) if code(&error) == "already_resolved" => {}
                Err(error) => {
                    assert!(tripped(), "resolve failed without a fault: {error}");
                    return false;
                }
            }
        }
    }
    panic!("the host gave up waiting for {run}");
}

/// What must not depend on interruptions.
fn essence(result: &ResultResult) -> Value {
    let mut evidence = serde_json::to_value(&result.evidence).unwrap();
    for item in evidence.as_array_mut().unwrap() {
        item.as_object_mut().unwrap().remove("call");
    }
    json!({
        "status": result.status,
        "output": result.output,
        "diffs": result.diffs,
        "evidence": evidence,
        "error": result.error,
        "steps": result.usage.steps,
        "tokens": [result.usage.input_tokens, result.usage.output_tokens],
        "pending": result.pending.len(),
    })
}

/// The outcome of one case.
struct Outcome {
    result: ResultResult,
    events: Vec<Value>,
    /// Writes of the first engine (for the baseline: of the whole run).
    writes: usize,
}

/// Run the case: one engine per entry of `faults` (each breaks at its write, counted from 1),
/// then a last engine without a fault that finishes the run.
async fn run_case(faults: &[(usize, Fault)], deployment: &Deployment) -> Outcome {
    let harness = Harness::new();
    let run = run_id("matrix");
    let mut first_writes = None;
    let mut stages: Vec<Option<(usize, Fault)>> = faults.iter().copied().map(Some).collect();
    stages.push(None);
    for (stage, fault) in stages.iter().enumerate() {
        let faulty = Arc::new(match fault {
            Some((n, fault)) => FaultyStore::new(Arc::new(harness.store.clone()), *n, *fault),
            None => FaultyStore::counting(Arc::new(harness.store.clone())),
        });
        let engine = deployment.engine(&harness, faulty.clone());
        let case = format!("{faults:?}, engine {}", stage + 1);
        let alive = match harness.store.load(&run).await.unwrap() {
            None => {
                let started = engine.start(params()).await;
                assert_eq!(
                    started.is_err(),
                    matches!(fault, Some((1, _))),
                    "{case}: start fails exactly when its own write does"
                );
                started.is_ok()
            }
            Some(stored) => {
                let now = harness.clock.now();
                let leased = stored
                    .lease
                    .as_ref()
                    .is_some_and(|lease| lease.expires_at_ms > now);
                if leased {
                    // The dead owner's lease still holds: nobody may execute the run.
                    let owned = engine.resume(&run).await.unwrap_err();
                    assert_eq!(code(&owned), "conflict", "{case}");
                    harness.clock.advance(AFTER_LEASE_MS);
                }
                let resumed = engine.resume(&run).await;
                assert!(resumed.is_ok() || faulty.tripped(), "{case}: {resumed:?}");
                resumed.is_ok()
            }
        };
        let finished = alive && host(&engine, &run, fault.map(|_| faulty.as_ref())).await;
        first_writes.get_or_insert(faulty.writes());
        if fault.is_none() {
            assert!(finished, "{case}: the last engine finishes the run");
            let result = engine.result(&run, None).await.unwrap();
            let events = all_events(&engine, &run).await;
            return Outcome {
                result,
                events,
                writes: first_writes.unwrap(),
            };
        }
        if !faulty.tripped() {
            // The run ended before this engine's fault was due.
            assert!(finished, "{case}");
        }
        // The process dies.
        drop(engine);
    }
    unreachable!()
}

trait ClockNow {
    fn now(&self) -> u64;
}

impl ClockNow for reins_core::time::ManualClock {
    fn now(&self) -> u64 {
        reins_core::time::Clock::now_ms(self)
    }
}

fn contiguous(events: &[Value], case: &str) {
    for (index, event) in events.iter().enumerate() {
        assert_eq!(event["seq"], json!(index as u64 + 1), "{case}: {events:#?}");
    }
}

/// Everything that must hold after every case, whatever was interrupted.
fn check_case(
    case: &str,
    outcome: &Outcome,
    baseline: &ResultResult,
    deployment: &Deployment,
    tally: &mut BTreeMap<String, usize>,
) {
    assert_eq!(
        outcome.result.status,
        RunStatus::Completed,
        "{case}: {:?}",
        outcome.result
    );
    assert_eq!(essence(&outcome.result), essence(baseline), "{case}");
    assert_eq!(
        deployment.patch.load(Ordering::SeqCst),
        1,
        "{case}: the approved patch took effect exactly once"
    );
    assert_eq!(
        deployment.changelog.load(Ordering::SeqCst),
        1,
        "{case}: the changelog entry was written exactly once"
    );
    let events = &outcome.events;
    contiguous(events, case);
    for (kind, expected) in [
        ("run.started", 1),
        ("run.completed", 1),
        ("approval.requested", 1),
        ("approval.resolved", 1),
        ("evidence.recorded", 2),
        ("model.completed", 1),
    ] {
        assert_eq!(count(events, kind), expected, "{case}: {kind}");
    }
    assert_eq!(
        count(events, "tool.failed") + count(events, "model.failed") + count(events, "run.failed"),
        0,
        "{case}"
    );
    for event in events
        .iter()
        .filter(|event| event["type"] == "effect.reconciled")
    {
        let key = format!(
            "{} {}",
            event["tool"].as_str().unwrap(),
            event["outcome"].as_str().unwrap()
        );
        *tally.entry(key).or_default() += 1;
    }
    assert!(
        events
            .iter()
            .filter(|event| event["type"] == "effect.reconciled")
            .all(|event| event["outcome"] != "unknown"),
        "{case}: both tools can always tell"
    );
    // Nothing after the end.
    assert_eq!(events.last().unwrap()["type"], "run.completed", "{case}");
    deployment.requests.check.assert_clean();
}

async fn baseline() -> (Outcome, Deployment) {
    let deployment = Deployment::new();
    let outcome = run_case(&[], &deployment).await;
    (outcome, deployment)
}

#[tokio::test]
async fn the_run_without_faults() {
    let (outcome, deployment) = baseline().await;
    let result = &outcome.result;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(result.output, Some(json!({"patched": true})));
    assert_eq!(result.usage.steps, 7);
    assert_eq!(result.diffs.len(), 1);
    assert_eq!(
        (
            result.diffs[0].base_revision.as_str(),
            result.diffs[0].revision.as_str()
        ),
        ("rev_1", "rev_3")
    );
    assert_eq!(
        result.evidence.len(),
        1,
        "only the evidence of the candidate revision"
    );
    assert_eq!(
        result.evidence[0].revision.as_ref().unwrap().as_str(),
        "rev_3"
    );
    assert_eq!(result.evidence[0].summary.as_deref(), Some("second check"));
    let kinds = types(&outcome.events);
    let rejected = outcome
        .events
        .iter()
        .filter(|event| event["type"] == "step.decided" && event["action"]["type"] == "finish")
        .count();
    assert_eq!(
        rejected, 2,
        "the first finish was rejected by the gate, the second accepted: {kinds:?}"
    );
    assert_eq!(deployment.patch.load(Ordering::SeqCst), 1);
    assert_eq!(deployment.changelog.load(Ordering::SeqCst), 1);
    assert!(
        outcome.writes >= 20,
        "one write per persistence boundary: {}",
        outcome.writes
    );
    deployment.requests.check.assert_clean();
}

#[tokio::test]
async fn a_fault_at_every_single_write_changes_nothing_but_the_log() {
    let (base, _) = baseline().await;
    let boundaries = base.writes;
    let mut tally = BTreeMap::new();
    let mut resent = 0;
    for boundary in 1..=boundaries {
        for fault in [Fault::Fail, Fault::Crash] {
            let case = format!("{fault:?} at write {boundary} of {boundaries}");
            let deployment = Deployment::new();
            let outcome = run_case(&[(boundary, fault)], &deployment).await;
            check_case(&case, &outcome, &base.result, &deployment, &mut tally);
            resent += deployment.requests.resent_unchanged(&case);
        }
    }
    // Both tools were found applied (a fault between the effect and its result) and not applied
    // (a fault between the started mark and the effect).
    for key in [
        "apply_patch applied",
        "apply_patch not_applied",
        "changelog applied",
        "changelog not_applied",
    ] {
        assert!(
            tally.get(key).copied().unwrap_or(0) >= 1,
            "{key} never happened: {tally:?}"
        );
    }
    assert!(
        resent >= 1,
        "some faults fell between a decide request and its decision"
    );
    println!("{boundaries} writes, each failed and crashed; reconciliations {tally:?}; {resent} decide requests sent again unchanged");
}

#[tokio::test]
async fn a_recovery_that_is_itself_interrupted_changes_nothing_either() {
    let (base, _) = baseline().await;
    let boundaries = base.writes;
    let mut tally = BTreeMap::new();
    for boundary in 1..=boundaries {
        // The first engine crashes at `boundary`; the one that recovers the run crashes at its
        // first write (`run.resumed`, or `start` again) and at its second; a third finishes.
        for second in [1, 2] {
            for fault in [Fault::Fail, Fault::Crash] {
                let case = format!(
                    "Crash at write {boundary}, then {fault:?} at write {second} of the recovery"
                );
                let deployment = Deployment::new();
                let outcome =
                    run_case(&[(boundary, Fault::Crash), (second, fault)], &deployment).await;
                check_case(&case, &outcome, &base.result, &deployment, &mut tally);
                deployment.requests.resent_unchanged(&case);
                // Unless the crash came with the run's last write, somebody recovered the run.
                assert_eq!(
                    count(&outcome.events, "run.resumed") >= 1,
                    boundary < boundaries,
                    "{case}"
                );
            }
        }
    }
}
