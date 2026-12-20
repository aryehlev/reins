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
//!
//! Two more cases run the same matrix: `unknown_in_call`, a tool that is not idempotent whose call
//! reports `unknown_outcome` and is reconciled during the call or in recovery (revision 1.4), and
//! `result_too_large`, a `finish` whose result would not fit in one message. The case `discard`
//! (revision 1.4) forks, writes in the fork, discards it and is refused on it afterwards; its run
//! is created with a mark, which must exist exactly when the run does, and a variant interrupts
//! the provider between the tombstone and the removal. For every case and fault, the effect
//! records in the store equal what the durable events show, and the events pass the audit rule of
//! section 10.3.

mod support;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use reins_core::call::{CancelToken, ProgressSink};
use reins_core::controller::{DecideCall, Decision, FnController};
use reins_core::engine::{Engine, ResultLimits};
use reins_core::model::ScriptedProvider;
use reins_core::store::{ArtifactRecord, EffectRecord, Store};
use reins_core::testing::{Fault, FaultyStore};
use reins_core::tool::{
    FnTool, Reconciliation, ScriptedOutcome, ScriptedTool, Tool, ToolCall, ToolOutput,
};
use reins_core::wire::{MessageKind, SchemaCheck, Tap};
use reins_core::workspace::MemoryWorkspaces;
use reins_protocol::capability::{Capability, CapabilitySet};
use reins_protocol::common::{EffectClass, RunStatus, ToolSpec};
use reins_protocol::controller::{Action, ControllerEvent};
use reins_protocol::host::{ApprovalResponse, ResolveResponse, ResultResult, StartParams};
use reins_protocol::ident::{RunId, WorkspaceId};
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
}

/// What the matrix runs: the engines of one deployment and the run they carry on.
trait Case {
    /// An engine of the deployment over `store`.
    fn engine(&self, harness: &Harness, store: Arc<dyn Store>) -> Engine;
    /// The `start` of the run.
    fn params(&self) -> StartParams;
    /// The marks the run is created with (`Engine::start_marked`, revision 1.4).
    fn marks(&self) -> Vec<ArtifactRecord> {
        Vec::new()
    }
}

impl Case for Deployment {
    fn params(&self) -> StartParams {
        params()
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
    /// The effect records in the store at the end.
    effects: Vec<EffectRecord>,
    /// Writes of the first engine (for the baseline: of the whole run).
    writes: usize,
    /// The workspaces of the run's deployment.
    workspaces: Arc<MemoryWorkspaces>,
    /// The run record in the store at the end.
    record: Value,
}

/// Run the case: one engine per entry of `faults` (each breaks at its write, counted from 1),
/// then a last engine without a fault that finishes the run.
async fn run_case(faults: &[(usize, Fault)], deployment: &dyn Case) -> Outcome {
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
                let started = engine
                    .start_marked(deployment.params(), deployment.marks())
                    .await;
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
        marked(&harness, &run, &deployment.marks(), &case).await;
        if fault.is_none() {
            assert!(finished, "{case}: the last engine finishes the run");
            let result = engine.result(&run, None).await.unwrap();
            let events = all_events(&engine, &run).await;
            return Outcome {
                result,
                events,
                effects: harness.store.effects(&run),
                writes: first_writes.unwrap(),
                workspaces: harness.workspaces.clone(),
                record: harness.store.load(&run).await.unwrap().unwrap().record,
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

/// The marks of a run are stored with its creation (revision 1.4): whenever the run exists, every
/// mark is there with its content, and while it does not, none is.
async fn marked(harness: &Harness, run: &RunId, marks: &[ArtifactRecord], case: &str) {
    let exists = harness.store.load(run).await.unwrap().is_some();
    for mark in marks {
        let reference = mark.descriptor.reference.as_str();
        match harness.store.artifact(run, reference).await {
            Ok(Some(found)) => {
                assert!(
                    exists,
                    "{case}: the mark {reference} of a run that does not exist"
                );
                assert_eq!(found.content, mark.content, "{case}: {reference}");
            }
            Ok(None) => panic!("{case}: the run exists without its mark {reference}"),
            Err(_) => assert!(!exists, "{case}: {reference} cannot be read"),
        }
    }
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
    let candidate =
        reins_core::testing::revision_of_files(&[("CHANGELOG.md", ENTRY), ("shout.py", PATCHED)]);
    assert_eq!(
        (&result.diffs[0].base_revision, &result.diffs[0].revision),
        (&shout_revision(SHOUT), &candidate)
    );
    assert_eq!(
        result.evidence.len(),
        1,
        "only the evidence of the candidate revision"
    );
    assert_eq!(result.evidence[0].revision.as_ref().unwrap(), &candidate);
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

// ---------------------------------------------------------------------------------------------
// The case `unknown_in_call` (section 10.3, revision 1.4): a tool that is not idempotent loses the
// process serving its call, which reports `unknown_outcome`, and cannot tell what happened when
// it is reconciled. Whether the engine reconciles during the call or, after a fault, in recovery,
// the controller learns `unknown_outcome` once, and the tool never runs twice.

/// Deploy, then finish with the code of what came back.
fn deploy(call: DecideCall) -> Result<Decision, ErrorObject> {
    let next = match &call.event {
        ControllerEvent::Start => {
            json!({"type": "tool", "name": "deploy", "args": {"target": "staging"}})
        }
        ControllerEvent::Tool {
            result: Err(error), ..
        } => json!({"type": "finish", "output": {"deploy": error.code.as_str()}}),
        ControllerEvent::Tool { result: Ok(_), .. } => {
            json!({"type": "finish", "output": {"deploy": "done"}})
        }
        other => {
            json!({"type": "fail", "error": {"code": "internal", "message": format!("unexpected {}", other.event_type())}})
        }
    };
    Ok(Decision::new(Map::new(), action(next)))
}

struct UnknownInCall {
    deploy: Arc<ScriptedTool>,
    requests: Arc<Requests>,
}

impl UnknownInCall {
    fn new() -> Self {
        let lost = ErrorObject::new(
            reins_protocol::ErrorCode::UnknownOutcome,
            "the worker serving the call exited",
        );
        let deploy = ScriptedTool::new("deploy", vec![EffectClass::Net], false)
            .then(ScriptedOutcome::Error(lost))
            .reconcile_unknown();
        Self {
            deploy: Arc::new(deploy),
            requests: Arc::default(),
        }
    }
}

impl Case for UnknownInCall {
    fn engine(&self, harness: &Harness, store: Arc<dyn Store>) -> Engine {
        harness
            .builder()
            .store(store)
            .tap(self.requests.clone())
            .controller("deployer", controller(FnController::new(deploy)))
            .tool(self.deploy.clone())
            .build()
            .unwrap()
    }

    fn params(&self) -> StartParams {
        let config = config(json!({
            "version": 1,
            "controller": {"kind": "builtin", "name": "deployer"},
            "tools": ["deploy"],
            "policy": {"default": "allow"},
            "grants": ["net"]
        }));
        start_params("matrix", json!({"task": TASK}), None, config)
    }
}

/// Everything that must hold after every fault of `unknown_in_call`.
fn check_unknown_case(
    case: &str,
    outcome: &Outcome,
    baseline: &ResultResult,
    deployment: &UnknownInCall,
) -> bool {
    assert_eq!(essence(&outcome.result), essence(baseline), "{case}");
    assert!(
        deployment.deploy.total_executions() <= 1,
        "{case}: the deployment ran twice"
    );
    let events = &outcome.events;
    contiguous(events, case);
    for (kind, expected) in [
        ("run.started", 1),
        ("tool.started", 1),
        ("effect.reconciled", 1),
        ("tool.failed", 1),
        ("tool.completed", 0),
        ("run.completed", 1),
    ] {
        assert_eq!(
            count(events, kind),
            expected,
            "{case}: {kind}: {:?}",
            types(events)
        );
    }
    let reconciled = events
        .iter()
        .find(|event| event["type"] == "effect.reconciled")
        .unwrap();
    assert_eq!(reconciled["outcome"], "unknown", "{case}");
    let failed = events
        .iter()
        .find(|event| event["type"] == "tool.failed")
        .unwrap();
    assert_eq!(failed["error"]["code"], "unknown_outcome", "{case}");
    assert_eq!(
        failed["error"]["data"]["effect"], failed["effect"],
        "{case}"
    );
    assert_eq!(events.last().unwrap()["type"], "run.completed", "{case}");
    deployment.requests.resent_unchanged(case);
    deployment.requests.check.assert_clean();
    // Reconciled during the call: the tool's error is the cause; in recovery there is none.
    failed["error"]["data"]["cause"].is_object()
}

#[tokio::test]
async fn the_case_unknown_in_call_survives_a_fault_at_every_write_and_in_recovery() {
    let deployment = UnknownInCall::new();
    let base = run_case(&[], &deployment).await;
    assert_eq!(
        base.result.status,
        RunStatus::Completed,
        "{:?}",
        base.result
    );
    assert_eq!(
        base.result.output,
        Some(json!({"deploy": "unknown_outcome"}))
    );
    check_unknown_case("baseline", &base, &base.result, &deployment);
    assert_eq!(deployment.deploy.total_executions(), 1);
    assert_eq!(
        deployment.deploy.reconciled().len(),
        1,
        "reconciled during the call"
    );
    // During the call, the tool's own message and error are kept.
    let failed = base
        .events
        .iter()
        .find(|event| event["type"] == "tool.failed")
        .unwrap();
    assert_eq!(
        failed["error"]["message"],
        "the worker serving the call exited"
    );
    assert_eq!(failed["error"]["data"]["cause"]["code"], "unknown_outcome");

    let boundaries = base.writes;
    let mut paths = BTreeMap::new();
    for boundary in 1..=boundaries {
        for fault in [Fault::Fail, Fault::Crash] {
            let case = format!("unknown_in_call: {fault:?} at write {boundary} of {boundaries}");
            let deployment = UnknownInCall::new();
            let outcome = run_case(&[(boundary, fault)], &deployment).await;
            let in_call = check_unknown_case(&case, &outcome, &base.result, &deployment);
            *paths.entry(in_call).or_insert(0) += 1;
            for second in [1, 2] {
                let case = format!(
                    "unknown_in_call: Crash at write {boundary}, then {fault:?} at write {second} of the recovery"
                );
                let deployment = UnknownInCall::new();
                let outcome =
                    run_case(&[(boundary, Fault::Crash), (second, fault)], &deployment).await;
                *paths
                    .entry(check_unknown_case(
                        &case,
                        &outcome,
                        &base.result,
                        &deployment,
                    ))
                    .or_insert(0) += 1;
            }
        }
    }
    // Both paths were taken: reconciled during the call, and in recovery after a fault between
    // the started mark and the reconciliation.
    assert!(
        paths.contains_key(&true) && paths.contains_key(&false),
        "{paths:?}"
    );
}

// ---------------------------------------------------------------------------------------------
// The case `result_too_large` (section 8.10, revision 1.4): a `finish` whose result would not fit
// in one message fails the run, decided from the record and the facts alone, so a recovery
// reaches the same failure.

fn oversized(call: DecideCall) -> Result<Decision, ErrorObject> {
    let next = match &call.event {
        ControllerEvent::Start => json!({"type": "tool", "name": "probe", "args": {}}),
        ControllerEvent::Tool { result: Ok(_), .. } => {
            json!({"type": "finish", "output": "z".repeat(1_100_000)})
        }
        other => {
            json!({"type": "fail", "error": {"code": "internal", "message": format!("unexpected {}", other.event_type())}})
        }
    };
    Ok(Decision::new(Map::new(), action(next)))
}

struct ResultTooLarge {
    probe: Arc<ScriptedTool>,
    requests: Arc<Requests>,
}

impl ResultTooLarge {
    fn new() -> Self {
        let probe = ScriptedTool::new("probe", vec![EffectClass::Net], true)
            .then(ToolOutput::new(json!({"up": true})));
        Self {
            probe: Arc::new(probe),
            requests: Arc::default(),
        }
    }
}

impl Case for ResultTooLarge {
    fn engine(&self, harness: &Harness, store: Arc<dyn Store>) -> Engine {
        harness
            .builder()
            .store(store)
            .tap(self.requests.clone())
            .result_limits(ResultLimits::default().with_result_bytes(1_048_576))
            .controller("oversized", controller(FnController::new(oversized)))
            .tool(self.probe.clone())
            .build()
            .unwrap()
    }

    fn params(&self) -> StartParams {
        let config = config(json!({
            "version": 1,
            "controller": {"kind": "builtin", "name": "oversized"},
            "tools": ["probe"],
            "policy": {"default": "allow"},
            "grants": ["net"]
        }));
        start_params("matrix", json!({"task": TASK}), None, config)
    }
}

#[tokio::test]
async fn the_case_result_too_large_fails_the_same_way_at_every_fault() {
    let base = run_case(&[], &ResultTooLarge::new()).await;
    let error = base.result.error.clone().expect("the run failed");
    assert_eq!(base.result.status, RunStatus::Failed);
    assert_eq!(error.data.as_ref().unwrap()["reason"], "result_too_large");
    for boundary in 1..=base.writes {
        for fault in [Fault::Fail, Fault::Crash] {
            let case = format!("result_too_large: {fault:?} at write {boundary}");
            let deployment = ResultTooLarge::new();
            let outcome = run_case(&[(boundary, fault)], &deployment).await;
            assert_eq!(essence(&outcome.result), essence(&base.result), "{case}");
            contiguous(&outcome.events, &case);
            assert_eq!(count(&outcome.events, "run.failed"), 1, "{case}");
            assert_eq!(count(&outcome.events, "run.completed"), 0, "{case}");
            deployment.requests.resent_unchanged(&case);
            deployment.requests.check.assert_clean();
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The case `discard` (section 10.10, revision 1.4): a trial forks the default workspace, writes
// in the fork and discards it; an action that names the fork afterwards is refused; the run
// finishes in the default workspace. The run is created with a mark (revision 1.4), which exists
// exactly when the run does. In every case the record marks the fork, the provider removed it,
// and the refusal comes before any policy decision.

const NOTE: &str = "tried\n";

fn fork() -> WorkspaceId {
    "ws_2".parse().unwrap()
}

/// trial → note in the fork → discard the fork → read the fork (refused) → finish.
fn discarding(call: DecideCall) -> Result<Decision, ErrorObject> {
    let tool = |event: &ControllerEvent| event.name().map(|name| name.as_str().to_owned());
    let next = match (&call.event, tool(&call.event).as_deref()) {
        (ControllerEvent::Start, _) => json!({"type": "tool", "name": "trial", "args": {}}),
        (ControllerEvent::Tool { result: Ok(_), .. }, Some("trial")) => {
            json!({"type": "tool", "name": "note", "args": {}, "workspace": "ws_2"})
        }
        (ControllerEvent::Tool { result: Ok(_), .. }, Some("note")) => {
            json!({"type": "tool", "name": "discard", "args": {}, "workspace": "ws_2"})
        }
        (ControllerEvent::Tool { result: Ok(_), .. }, Some("discard")) => {
            json!({"type": "tool", "name": "read", "args": {}, "workspace": "ws_2"})
        }
        (
            ControllerEvent::Tool {
                result: Err(error), ..
            },
            Some("read"),
        ) => {
            json!({"type": "finish", "output": {"refused": error.code.as_str(), "workspace": error.data.as_ref().map(|data| data["workspace"].clone())}})
        }
        (other, _) => {
            json!({"type": "fail", "error": {"code": "internal", "message": format!("unexpected {}: {:?}", other.event_type(), other.error())}})
        }
    };
    Ok(Decision::new(Map::new(), action(next)))
}

fn discard_spec(name: &str, effect: &str) -> ToolSpec {
    spec(
        json!({"name": name, "description": "A step of a trial.", "input_schema": {"type": "object"}, "effects": [effect], "idempotent": true}),
    )
}

struct Discard {
    requests: Arc<Requests>,
    /// Arm `MemoryWorkspaces::interrupt_next_discard` for the first engine.
    interrupt: std::sync::atomic::AtomicBool,
    /// The writes of the current engine.
    counted: Arc<Mutex<Option<Arc<FaultyStore>>>>,
    /// The writes of its engine before the first execution of `discard`.
    discard_at: Arc<Mutex<Option<usize>>>,
    /// Executions of `discard`.
    discards: Arc<AtomicUsize>,
}

impl Discard {
    fn new() -> Self {
        Self {
            requests: Arc::default(),
            interrupt: std::sync::atomic::AtomicBool::new(false),
            counted: Arc::default(),
            discard_at: Arc::default(),
            discards: Arc::default(),
        }
    }

    /// The first discard writes its tombstone and stops before it removes the content.
    fn interrupted() -> Self {
        let case = Self::new();
        case.interrupt.store(true, Ordering::SeqCst);
        case
    }

    fn mark() -> ArtifactRecord {
        let mut mark = ArtifactRecord::json(&json!({"origin": "matrix"}));
        mark.descriptor.reference = "x-origin".parse().unwrap();
        mark
    }
}

impl Case for Discard {
    fn engine(&self, harness: &Harness, store: Arc<dyn Store>) -> Engine {
        let counted = Arc::new(FaultyStore::counting(store));
        *self.counted.lock().unwrap() = Some(counted.clone());
        if self.interrupt.swap(false, Ordering::SeqCst) {
            harness.workspaces.interrupt_next_discard();
        }
        let trial = FnTool::new(
            discard_spec("trial", "fs.read"),
            |call, _progress, _cancel| async move {
                let parent = call.workspace.as_ref().unwrap().id().clone();
                let forked = call.forks.unwrap().fork(&parent).await?;
                Ok(ToolOutput::new(json!({"workspace": forked.id()})))
            },
        );
        let note = FnTool::new(
            discard_spec("note", "fs.write"),
            |call, _progress, _cancel| async move {
                let revision = call
                    .workspace
                    .unwrap()
                    .write("trial.txt", Some(NOTE.as_bytes().to_vec()))
                    .await?;
                Ok(ToolOutput::new(json!({"revision": revision})))
            },
        );
        let discard = {
            let (counted, discard_at, discards) = (
                self.counted.clone(),
                self.discard_at.clone(),
                self.discards.clone(),
            );
            FnTool::new(
                discard_spec("discard", "fs.write"),
                move |call, _progress, _cancel| {
                    discards.fetch_add(1, Ordering::SeqCst);
                    let writes = counted.lock().unwrap().as_ref().map(|store| store.writes());
                    discard_at.lock().unwrap().get_or_insert(writes.unwrap());
                    async move {
                        let id = call.workspace.as_ref().unwrap().id().clone();
                        call.discards.unwrap().discard(&id).await?;
                        Ok(ToolOutput::new(json!({"discarded": id})))
                    }
                },
            )
        };
        let read = FnTool::new(
            discard_spec("read", "fs.read"),
            |call, _progress, _cancel| async move {
                let content = call.workspace.unwrap().read("trial.txt").await?;
                Ok(ToolOutput::new(json!(content.is_some())))
            },
        );
        harness
            .builder()
            .store(counted as Arc<dyn Store>)
            .tap(self.requests.clone())
            .controller(
                "discarding",
                controller(
                    FnController::new(discarding)
                        .with_capabilities(CapabilitySet::base().with(Capability::Workspaces)),
                ),
            )
            .tool(tool(trial))
            .tool(tool(note))
            .tool(tool(discard))
            .tool(tool(read))
            .build()
            .unwrap()
    }

    fn params(&self) -> StartParams {
        let config = config(json!({
            "version": 1,
            "controller": {"kind": "builtin", "name": "discarding"},
            "tools": ["trial", "note", "discard", "read"],
            "policy": {"default": "allow"},
            "grants": ["fs.read", "fs.write"]
        }));
        start_params(
            "matrix",
            json!({"task": TASK}),
            Some(shout_workspace(&all_grants())),
            config,
        )
    }

    fn marks(&self) -> Vec<ArtifactRecord> {
        vec![Self::mark()]
    }
}

/// Everything that must hold after every fault of `discard`.
async fn check_discard_case(
    case: &str,
    outcome: &Outcome,
    baseline: &ResultResult,
    deployment: &Discard,
) {
    assert_eq!(essence(&outcome.result), essence(baseline), "{case}");
    let events = &outcome.events;
    contiguous(events, case);
    for (kind, expected) in [("run.started", 1), ("run.completed", 1), ("tool.failed", 1)] {
        assert_eq!(
            count(events, kind),
            expected,
            "{case}: {kind}: {:?}",
            types(events)
        );
    }
    // The refusal follows the decision (and a recovery, if any): no policy is asked.
    let failed = events
        .iter()
        .position(|event| event["type"] == "tool.failed")
        .unwrap();
    let decided = events[..failed]
        .iter()
        .rposition(|event| event["type"] == "step.decided")
        .unwrap();
    assert_eq!(events[decided]["action"]["name"], "read", "{case}");
    assert!(
        events[decided + 1..failed]
            .iter()
            .all(|event| event["type"] == "run.resumed"),
        "{case}: {:?}",
        types(&events[decided..=failed])
    );
    assert_eq!(events[failed]["error"]["code"], "not_found", "{case}");
    assert_eq!(
        events[failed]["error"]["data"]["workspace"], "ws_2",
        "{case}"
    );
    // The record marks the fork; the provider removed it and keeps its tombstone.
    let run = run_id("matrix");
    assert!(outcome.workspaces.discarded(&run, &fork()), "{case}");
    assert!(outcome.workspaces.get(&run, &fork()).is_none(), "{case}");
    assert!(
        outcome
            .workspaces
            .get(&run, &"ws_1".parse().unwrap())
            .is_some(),
        "{case}"
    );
    deployment.requests.resent_unchanged(case);
    deployment.requests.check.assert_clean();
    effects_match(case, outcome, &[]);
}

/// The workspaces of the run's record at the end of a case, with whether each is discarded.
fn discarded_in_record(outcome: &Outcome) -> Vec<(String, bool)> {
    outcome.record["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .map(|workspace| {
            (
                workspace["id"].as_str().unwrap().to_owned(),
                workspace["discarded"].as_bool().unwrap_or(false),
            )
        })
        .collect()
}

#[tokio::test]
async fn the_case_discard_survives_a_fault_at_every_write_and_in_recovery() {
    let deployment = Discard::new();
    let base = run_case(&[], &deployment).await;
    assert_eq!(
        base.result.status,
        RunStatus::Completed,
        "{:?}",
        base.result
    );
    assert_eq!(
        base.result.output,
        Some(json!({"refused": "not_found", "workspace": "ws_2"}))
    );
    check_discard_case("baseline", &base, &base.result, &deployment).await;
    assert_eq!(deployment.discards.load(Ordering::SeqCst), 1);
    assert_eq!(
        discarded_in_record(&base),
        [("ws_1".to_owned(), false), ("ws_2".to_owned(), true)]
    );

    let boundaries = base.writes;
    for boundary in 1..=boundaries {
        for fault in [Fault::Fail, Fault::Crash] {
            let case = format!("discard: {fault:?} at write {boundary} of {boundaries}");
            let deployment = Discard::new();
            let outcome = run_case(&[(boundary, fault)], &deployment).await;
            check_discard_case(&case, &outcome, &base.result, &deployment).await;
            assert_eq!(
                discarded_in_record(&outcome),
                [("ws_1".to_owned(), false), ("ws_2".to_owned(), true)],
                "{case}"
            );
            for second in [1, 2] {
                let case = format!(
                    "discard: Crash at write {boundary}, then {fault:?} at write {second} of the recovery"
                );
                let deployment = Discard::new();
                let outcome =
                    run_case(&[(boundary, Fault::Crash), (second, fault)], &deployment).await;
                check_discard_case(&case, &outcome, &base.result, &deployment).await;
            }
        }
    }
}

/// A process that dies between the tombstone and the removal of the content: the provider's
/// discard is interrupted after the tombstone, and the completion of the call is never stored.
/// The recovery opens what is left of the fork, executes the idempotent discard again, which
/// finishes the removal, and the run ends as without the interruption.
#[tokio::test]
async fn an_interrupted_discard_is_finished_by_the_recovery() {
    let base_case = Discard::new();
    let base = run_case(&[], &base_case).await;
    // The write after the discard's execution stores its outcome.
    let completion = base_case.discard_at.lock().unwrap().unwrap() + 1;

    // Without the fault, the interrupted discard fails the call (the hook works).
    let unhandled = Discard::interrupted();
    let outcome = run_case(&[], &unhandled).await;
    assert_eq!(
        outcome.result.status,
        RunStatus::Failed,
        "{:?}",
        outcome.result
    );
    assert!(outcome.workspaces.discarded(&run_id("matrix"), &fork()));
    assert!(
        outcome.workspaces.get(&run_id("matrix"), &fork()).is_some(),
        "the interruption kept the content"
    );

    let deployment = Discard::interrupted();
    let outcome = run_case(&[(completion, Fault::Fail)], &deployment).await;
    let case = format!("discard interrupted, Fail at write {completion}");
    check_discard_case(&case, &outcome, &base.result, &deployment).await;
    assert_eq!(
        deployment.discards.load(Ordering::SeqCst),
        2,
        "the interrupted discard and the recovery's"
    );
    assert_eq!(
        *deployment.discard_at.lock().unwrap(),
        Some(completion - 1),
        "{case}: the same boundary as the baseline"
    );
}

// ---------------------------------------------------------------------------------------------
// Auditing exactly-once execution from the event log (section 10.3, revision 1.4)

/// One effect record as a host can rebuild it from events: action, name, started call, result.
type Rebuilt = (String, Option<String>, Option<String>, Option<Value>);

/// The effect records rebuilt from the durable events alone, as the reducer writes them: a
/// decision for a model or a tool creates the record; `*.started` sets the started call (the
/// attempt in progress); `*.completed` and `*.failed` set the result and keep the started call of
/// the attempt (`model.failed` with a `fallback` only ends the attempt); an `effect.reconciled`
/// `not_applied` after a restart only ends the attempt, so the next `tool.started` replaces the
/// call. A started mark the store holds without its `*.started` event makes the records differ.
fn rebuild(events: &[Value]) -> BTreeMap<String, Rebuilt> {
    let mut records: BTreeMap<String, Rebuilt> = BTreeMap::new();
    let mut attempt: BTreeMap<String, Option<String>> = BTreeMap::new();
    let text = |value: &Value| value.as_str().map(str::to_owned);
    let result = |event: &Value| match event.get("value_ref") {
        Some(reference) => json!({"value_ref": reference}),
        None => json!({"value": event["value"]}),
    };
    for event in events {
        let effect = event["effect"].as_str().unwrap_or_default().to_owned();
        match event["type"].as_str().unwrap() {
            "step.decided"
                if matches!(event["action"]["type"].as_str(), Some("model" | "tool")) =>
            {
                records.insert(
                    effect.clone(),
                    (
                        event["action"]["type"].as_str().unwrap().to_owned(),
                        text(&event["action"]["name"]),
                        None,
                        None,
                    ),
                );
                attempt.insert(effect, None);
            }
            "model.started" | "tool.started" => {
                let record = records
                    .get_mut(&effect)
                    .expect("started without a decision");
                record.2 = text(&event["call"]);
                attempt.insert(effect, text(&event["call"]));
            }
            // The started call is the one the last `*.started` event showed: a host learns
            // the started mark from that event, not from the result.
            "model.completed" | "tool.completed" => {
                let started = attempt.get(&effect).cloned().flatten();
                let record = records
                    .get_mut(&effect)
                    .expect("completed without a decision");
                record.2 = started;
                record.3 = Some(result(event));
            }
            "model.failed" if event.get("fallback").is_some() => {
                attempt.insert(effect, None);
            }
            "model.failed" => {
                let started = attempt.get(&effect).cloned().flatten();
                let record = records.get_mut(&effect).expect("failed without a decision");
                record.2 = started;
                record.3 = Some(json!({"error": event["error"]}));
            }
            // A call that was refused before it started has no call.
            "tool.failed" => {
                let started = match event.get("call") {
                    Some(_) => attempt.get(&effect).cloned().flatten(),
                    None => None,
                };
                let record = records.get_mut(&effect).expect("failed without a decision");
                record.2 = started;
                record.3 = Some(json!({"error": event["error"]}));
            }
            "effect.reconciled" if event["outcome"] == "not_applied" => {
                attempt.insert(effect, None);
            }
            _ => {}
        }
    }
    records
}

/// The audit rule of section 10.3 on the event log: at most one result and at most one
/// `effect.reconciled` `applied` or `unknown` per effect, and every further `tool.started` of a
/// tool that is not idempotent preceded by `effect.reconciled` `not_applied`.
fn audit(case: &str, events: &[Value], not_idempotent: &[&str]) {
    let mut results: BTreeMap<String, usize> = BTreeMap::new();
    let mut settled: BTreeMap<String, usize> = BTreeMap::new();
    // Per effect of a tool that is not idempotent: started, and cleared for a new start.
    let mut open: BTreeMap<String, bool> = BTreeMap::new();
    for event in events {
        let effect = event["effect"].as_str().unwrap_or_default().to_owned();
        match event["type"].as_str().unwrap() {
            "model.completed" | "tool.completed" | "tool.failed" => {
                *results.entry(effect).or_default() += 1;
            }
            "model.failed" if event.get("fallback").is_none() => {
                *results.entry(effect).or_default() += 1;
            }
            "effect.reconciled" if event["outcome"] == "not_applied" => {
                open.insert(effect, false);
            }
            "effect.reconciled" => *settled.entry(effect).or_default() += 1,
            "tool.started" if not_idempotent.contains(&event["tool"].as_str().unwrap()) => {
                let again = open.insert(effect.clone(), true).unwrap_or(false);
                assert!(
                    !again,
                    "{case}: {effect} started again without effect.reconciled not_applied"
                );
            }
            _ => {}
        }
    }
    for (effect, times) in results.iter().chain(settled.iter()) {
        assert!(*times <= 1, "{case}: {effect} has {times} results");
    }
}

fn stored(effects: &[EffectRecord]) -> BTreeMap<String, Rebuilt> {
    effects
        .iter()
        .filter(|record| record.action != "input")
        .map(|record| {
            (
                record.effect.to_string(),
                (
                    record.action.clone(),
                    record.name.clone(),
                    record.started.as_ref().map(ToString::to_string),
                    record.result.clone(),
                ),
            )
        })
        .collect()
}

fn effects_match(case: &str, outcome: &Outcome, not_idempotent: &[&str]) {
    assert_eq!(
        rebuild(&outcome.events),
        stored(&outcome.effects),
        "{case}: the effect records differ from what the events show"
    );
    assert!(!outcome.effects.is_empty(), "{case}");
    audit(case, &outcome.events, not_idempotent);
}

#[tokio::test]
async fn effect_records_can_be_rebuilt_from_events() {
    let pipeline = ["apply_patch", "changelog"];
    let (base, _) = baseline().await;
    effects_match("baseline", &base, &pipeline);
    for boundary in 1..=base.writes {
        for fault in [Fault::Fail, Fault::Crash] {
            let case = format!("{fault:?} at write {boundary}");
            let outcome = run_case(&[(boundary, fault)], &Deployment::new()).await;
            effects_match(&case, &outcome, &pipeline);
        }
    }

    let unknown = run_case(&[], &UnknownInCall::new()).await;
    effects_match("unknown_in_call", &unknown, &["deploy"]);
    for boundary in 1..=unknown.writes {
        for fault in [Fault::Fail, Fault::Crash] {
            let case = format!("unknown_in_call: {fault:?} at write {boundary}");
            let outcome = run_case(&[(boundary, fault)], &UnknownInCall::new()).await;
            effects_match(&case, &outcome, &["deploy"]);
        }
    }

    let oversized = run_case(&[], &ResultTooLarge::new()).await;
    effects_match("result_too_large", &oversized, &[]);
    for boundary in 1..=oversized.writes {
        for fault in [Fault::Fail, Fault::Crash] {
            let case = format!("result_too_large: {fault:?} at write {boundary}");
            let outcome = run_case(&[(boundary, fault)], &ResultTooLarge::new()).await;
            effects_match(&case, &outcome, &[]);
        }
    }
}
