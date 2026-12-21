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
use reins_core::diff::Files;
use reins_core::engine::{ChildSettings, Engine, ResultLimits};
use reins_core::model::ScriptedProvider;
use reins_core::store::{ArtifactRecord, EffectRecord, Store};
use reins_core::testing::{Fault, FaultyStore};
use reins_core::tool::{
    FnTool, PatchRef, Reconciliation, ScriptedOutcome, ScriptedTool, Tool, ToolCall, ToolOutput,
};
use reins_core::wire::{MessageKind, SchemaCheck, Tap};
use reins_core::workspace::MemoryWorkspaces;
use reins_protocol::capability::{Capability, CapabilitySet};
use reins_protocol::common::{ArtifactKind, EffectClass, RunStatus, ToolSpec};
use reins_protocol::controller::{Action, ControllerEvent};
use reins_protocol::host::{
    ApprovalResponse, PendingRequest, ResolveResponse, ResultResult, StartParams,
};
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
    /// The store.
    store: reins_core::store::MemoryStore,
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
                store: harness.store.clone(),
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

// ---------------------------------------------------------------------------------------------
// The deployments `children` and `children-cancel` (revision 1.4, sections 10.8 and 10.11). A
// parent's first spawn is refused (a key given twice), then it spawns `a`, `b` and `c` with two
// slots, so `c` waits for one. In `children` each child writes its file and checks it (`b`'s
// write is deferred to the host, which allows it); the parent's join of all three is refused
// (their results exceed `children.join_bytes`), so it joins `a` and `b`, then `c`, applies the
// diffs of `a` and `b` with `take` and `diff_ref` (not idempotent; it reconciles from the
// content), which the engine resolves before the policy; the policy defers the one that touches
// `a.txt` to the host, so its approval stores the diff as its `patch_ref` (T1), and finishes.
// The parent is created with a mark, `x-owner`, that every child inherits in its creation (W1).
// In `children-cancel` `a` blocks in its call, `b`
// waits for its approval and `c` for a slot when the host cancels the parent; every child is
// cancelled for it. The faults are counted over every write of the tree (the engines share the
// faulty store), so a row is a different write as the children interleave differently: what is
// checked holds for any interleaving. After a fault, a new engine is given only `resume` of the
// parent (and, for `children-cancel`, the startup `recover_all`), and its host answers the
// children's approvals by their run IDs, and the parent's once its `patch_ref` reads back.

const TREE: [&str; 3] = ["a", "b", "c"];
const LEFT: &str = "a, written by a child\n";
const MIDDLE: &str = "b, written by a child\n";
const RIGHT: &str = "c, written by a child\n";
/// The padding of each child's output: three results exceed `JOIN_BYTES`, two do not.
const PAD: usize = 25_000;
/// The join bound of the trees (the lowest `children.join_bytes`).
const JOIN_BYTES: u64 = 65_536;

fn tree_child(key: &str) -> RunId {
    run_id(&format!("matrix/1/{key}"))
}

/// spawn with a key given twice (refused) → spawn a, b, c → join all three (refused: their
/// results exceed `children.join_bytes`) → join a and b → join c → take a's diff → take b's
/// diff → finish with what was joined.
fn tree_parent(call: DecideCall) -> Result<Decision, ErrorObject> {
    let mut state = call.state.clone();
    let step = state.get("step").and_then(Value::as_u64).unwrap_or(0);
    state.insert("step".into(), json!(step + 1));
    let event = serde_json::to_value(&call.event).unwrap();
    let first = if call.input["cancel"] == true {
        "block"
    } else {
        "write"
    };
    let leaf = |key: &str, tool: &str, path: &str, content: &str| json!({"key": key, "controller": "leaf", "input": {"tool": tool, "path": path, "content": content}});
    let take = |joined: &Value| json!({"type": "tool", "name": "take", "args": {"diff_ref": {"run": joined["run"], "ref": joined["diffs"][0]["ref"]}}});
    let refused = |reason: &str| event["error"]["data"]["reason"] == reason;
    let join = |keys: &[&str]| json!({"type": "join", "runs": keys.iter().map(|key| tree_child(key).as_str().to_owned()).collect::<Vec<_>>()});
    let next = match (step, event.get("error")) {
        (0, _) => json!({"type": "spawn", "children": [
            leaf("a", first, "a.txt", LEFT),
            leaf("a", first, "a.txt", LEFT)
        ]}),
        (1, Some(_)) if refused("duplicate_key") => json!({"type": "spawn", "children": [
            leaf("a", first, "a.txt", LEFT),
            leaf("b", "ask", "b.txt", MIDDLE),
            leaf("c", "write", "c.txt", RIGHT)
        ]}),
        (2, None) => json!({"type": "join"}),
        (3, Some(_)) if refused("too_large") => join(&["a", "b"]),
        (4, None) => {
            state.insert("joined".into(), event["value"]["children"].clone());
            join(&["c"])
        }
        (5, None) => {
            let mut joined = state["joined"].as_array().unwrap().clone();
            joined.extend(
                event["value"]["children"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .cloned(),
            );
            state.insert("joined".into(), json!(joined));
            take(&joined[0])
        }
        (6, None) => take(&state["joined"][1]),
        (7, None) => {
            let joined: Vec<Value> = state["joined"]
                .as_array()
                .unwrap()
                .iter()
                .map(|child| json!({"key": child["key"], "status": child["status"], "path": child["output"]["path"], "revision": child["diffs"][0]["revision"]}))
                .collect();
            json!({"type": "finish", "output": {"children": joined, "revision": event["value"]["revision"]}})
        }
        _ => {
            json!({"type": "fail", "error": {"code": "internal", "message": format!("unexpected at step {step}: {event}")}})
        }
    };
    Ok(Decision::new(state, action(next)))
}

/// `input.tool` on `input.path` → check → finish.
fn leaf(call: DecideCall) -> Result<Decision, ErrorObject> {
    let input = &call.input;
    let next = match &call.event {
        ControllerEvent::Start => {
            json!({"type": "tool", "name": input["tool"], "args": {"path": input["path"], "content": input["content"]}})
        }
        ControllerEvent::Tool {
            name,
            result: Ok(_),
        } if name.as_str() != "check" => json!({"type": "tool", "name": "check", "args": {}}),
        ControllerEvent::Tool { result: Ok(_), .. } => {
            json!({"type": "finish", "output": {"path": input["path"], "pad": "x".repeat(PAD)}})
        }
        other => {
            json!({"type": "fail", "error": {"code": "internal", "message": format!("unexpected {}: {:?}", other.event_type(), other.error())}})
        }
    };
    Ok(Decision::new(Map::new(), action(next)))
}

/// `name` sets `args.path` to `args.content` (idempotent).
fn tree_write(name: &str) -> FnTool {
    let declaration = spec(json!({
        "name": name, "description": "Writes a file.", "input_schema": {"type": "object"},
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

fn tree_check() -> FnTool {
    let declaration = spec(json!({
        "name": "check", "description": "Runs the tests.", "input_schema": {"type": "object"},
        "effects": ["fs.read"], "idempotent": true
    }));
    FnTool::new(declaration, |_call, _progress, _cancel| async move {
        Ok(ToolOutput::new(json!({"passed": true})).with_evidence(
            "tests".parse().unwrap(),
            true,
            Some("all tests passed"),
        ))
    })
}

/// Returns only when its call is cancelled (idempotent: a recovery calls it again).
fn tree_block() -> FnTool {
    let declaration = spec(json!({
        "name": "block", "description": "Waits until it is cancelled.",
        "input_schema": {"type": "object"}, "effects": ["fs.read"], "idempotent": true
    }));
    FnTool::new(declaration, |_call, _progress, cancel| async move {
        cancel.cancelled().await;
        Err(ErrorObject::new(
            reins_protocol::ErrorCode::Cancelled,
            "the call was cancelled",
        ))
    })
}

/// Applies the diff of a joined child that `args.diff_ref` names, as `workspace.apply_patch` with
/// `diff_ref` does: the engine resolves it before the policy and gives the text in `call.patch`,
/// bound to the digests in `call.base_hashes`. Not idempotent; it reconciles from the content:
/// the base digests mean not applied, content that the diff turns back into the base and then
/// into itself means applied.
struct Take {
    executions: Arc<AtomicUsize>,
}

impl Take {
    /// The content of the files the diff `text` touches, as the workspace holds them.
    async fn current(
        workspace: &dyn reins_core::workspace::Workspace,
        text: &str,
    ) -> Option<Files> {
        let mut files = Files::new();
        for path in reins_core::diff::paths(text)? {
            if let Some(bytes) = workspace.read(&path).await.ok()? {
                files.insert(path, bytes);
            }
        }
        Some(files)
    }

    /// Whether `files` has exactly the digests of `hashes` (absent files as `None`).
    fn holds(files: &Files, hashes: &reins_protocol::common::BaseHashes) -> bool {
        hashes.iter().all(|(path, digest)| {
            files.get(path).map(|bytes| reins_core::hash::digest(bytes)) == *digest
        })
    }
}

#[async_trait::async_trait]
impl Tool for Take {
    fn spec(&self) -> ToolSpec {
        spec(json!({
            "name": "take", "description": "Applies a child's diff.",
            "input_schema": {"type": "object", "properties": {"diff_ref": {"type": "object"}}, "required": ["diff_ref"]},
            "effects": ["fs.read", "fs.write"], "idempotent": false
        }))
    }

    fn patch_ref(&self, args: &Map<String, Value>) -> Option<PatchRef> {
        let reference = args.get("diff_ref")?;
        Some(PatchRef::new(
            reference["run"].as_str()?.parse().ok()?,
            reference["ref"].as_str()?.parse().ok()?,
        ))
    }

    async fn invoke(
        &self,
        call: ToolCall,
        _progress: ProgressSink,
        _cancel: CancelToken,
    ) -> Result<ToolOutput, ErrorObject> {
        self.executions.fetch_add(1, Ordering::SeqCst);
        let workspace = call.workspace.unwrap();
        let text = call.patch.expect("the engine resolves the diff_ref");
        let expected = call.base_hashes.expect("the digests the call is bound to");
        let revision = workspace.apply_diff(&text, &expected).await?;
        Ok(ToolOutput::new(json!({"revision": revision})))
    }

    async fn reconcile(&self, call: ToolCall) -> Reconciliation {
        let (Some(workspace), Some(text), Some(base)) =
            (call.workspace, call.patch, call.base_hashes)
        else {
            return Reconciliation::Unknown;
        };
        let Some(current) = Self::current(workspace.as_ref(), &text).await else {
            return Reconciliation::Unknown;
        };
        if Self::holds(&current, &base) {
            return Reconciliation::NotApplied;
        }
        let undone = reins_core::diff::reverse(&text)
            .and_then(|reverse| reins_core::diff::apply(&current, &reverse));
        let redone = undone
            .as_ref()
            .ok()
            .filter(|before| Self::holds(before, &base))
            .and_then(|before| reins_core::diff::apply(before, &text).ok());
        if redone.as_ref() != Some(&current) {
            return Reconciliation::Unknown;
        }
        match workspace.revision().await {
            Ok(revision) => Reconciliation::Applied(ToolOutput::new(json!({"revision": revision}))),
            Err(_) => Reconciliation::Unknown,
        }
    }
}

/// The mark the parent of the trees is created with, and its children inherit (W1).
fn owner_mark() -> ArtifactRecord {
    let mut mark =
        ArtifactRecord::new(ArtifactKind::Text, None, b"the matrix's principal".to_vec());
    mark.descriptor.reference = "x-owner".parse().unwrap();
    mark
}

/// One of the two deployments; every engine of a case uses the same instances.
struct Tree {
    cancel: bool,
    requests: Arc<Requests>,
    takes: Arc<AtomicUsize>,
}

impl Tree {
    fn new(cancel: bool) -> Self {
        Self {
            cancel,
            requests: Arc::default(),
            takes: Arc::default(),
        }
    }

    fn name(&self) -> &'static str {
        if self.cancel {
            "children-cancel"
        } else {
            "children"
        }
    }
}

impl Case for Tree {
    fn engine(&self, harness: &Harness, store: Arc<dyn Store>) -> Engine {
        harness
            .builder()
            .store(store)
            .watch_ms(5)
            .children(ChildSettings::default().with_join_bytes(JOIN_BYTES))
            .inherited_marks(Arc::new(|_| vec!["x-owner".to_owned()]))
            .tap(self.requests.clone())
            .controller(
                "tree",
                controller(FnController::new(tree_parent).with_capabilities(CapabilitySet::all())),
            )
            .controller(
                "leaf",
                controller(FnController::new(leaf).with_capabilities(CapabilitySet::all())),
            )
            .tool(tool(tree_write("write")))
            .tool(tool(tree_write("ask")))
            .tool(tool(tree_check()))
            .tool(tool(tree_block()))
            .tool(tool(Take {
                executions: self.takes.clone(),
            }))
            .build()
            .unwrap()
    }

    fn params(&self) -> StartParams {
        let config = config(json!({
            "version": 1,
            "controller": {"kind": "builtin", "name": "tree"},
            "tools": ["write", "ask", "check", "block", "take"],
            "policy": {"default": "allow", "rules": [
                {"tool": "ask", "decision": "defer"},
                {"tool": "take", "paths": ["a.txt"], "decision": "defer"}
            ]},
            "grants": ["fs.read", "fs.write"],
            "budget": {"max_steps": 60, "max_concurrency": 2}
        }));
        let workspace = MemoryWorkspaces::spec(
            &[("a.txt", "a\n"), ("b.txt", "b\n"), ("c.txt", "c\n")],
            vec![EffectClass::FsRead, EffectClass::FsWrite],
        );
        start_params(
            "matrix",
            json!({"cancel": self.cancel}),
            Some(workspace),
            config,
        )
    }
}

/// Act as the host of the tree until the parent is final and every child too. In `children`
/// it allows every approval of a child; in `children-cancel` it cancels the parent once `a` has
/// started its call, `b` waits for its approval and `c` for a slot. Reads only, but for those
/// operations. False when the store went away (the injected fault) first.
async fn tree_host(engine: &Engine, tree: &Tree, faulty: Option<&FaultyStore>) -> bool {
    let tripped = || faulty.is_some_and(FaultyStore::tripped);
    let parent = run_id("matrix");
    for _ in 0..4000 {
        if tripped() {
            return false;
        }
        let status = match engine.events(&parent, 0, Some(1), None).await {
            Ok(page) => page.status,
            Err(error) => {
                assert!(tripped(), "events failed without a fault: {error}");
                return false;
            }
        };
        let mut pages = Vec::new();
        for key in TREE {
            match engine.events(&tree_child(key), 0, Some(1000), None).await {
                Ok(page) => pages.push(Some(page)),
                Err(error) if code(&error) == "not_found" => pages.push(None),
                Err(error) => {
                    assert!(tripped(), "events failed without a fault: {error}");
                    return false;
                }
            }
        }
        let ended = |page: &Option<reins_protocol::host::EventsResult>| {
            page.as_ref().is_some_and(|page| page.status.is_final())
        };
        if status.is_final() {
            if pages.iter().all(ended) {
                return true;
            }
        } else if tree.cancel {
            let ready = match &pages[..] {
                [Some(a), Some(b), Some(c)] => {
                    a.events
                        .iter()
                        .any(|event| event.event_type() == "tool.started")
                        && b.status == RunStatus::AwaitingApproval
                        && c.events.len() == 1
                }
                _ => false,
            };
            if ready {
                if let Err(error) = engine.cancel(&parent, Some("enough".into())).await {
                    assert!(tripped(), "cancel failed without a fault: {error}");
                    return false;
                }
            }
        } else {
            // The parent's approval of a diff of a child: its patch_ref reads back (T1).
            if status == RunStatus::AwaitingApproval {
                let pending = match engine.pending(&parent).await {
                    Ok(pending) => pending,
                    Err(error) => {
                        assert!(tripped(), "pending failed without a fault: {error}");
                        return false;
                    }
                };
                for request in pending {
                    let PendingRequest::Approval(approval) = &request else {
                        panic!("the parent asks only for approvals: {request:?}");
                    };
                    let patch = approval.patch_ref.as_ref().expect("a patch_ref");
                    match engine.artifact(&parent, patch, None, None).await {
                        Ok(artifact) => assert!(!artifact.content.is_empty()),
                        Err(error) => {
                            assert!(tripped(), "the patch_ref does not read back: {error}");
                            return false;
                        }
                    }
                    match engine.resolve(&parent, request.id(), allow()).await {
                        Ok(_) => {}
                        Err(error) if code(&error) == "already_resolved" => {}
                        Err(error) => {
                            assert!(tripped(), "resolve failed without a fault: {error}");
                            return false;
                        }
                    }
                }
            }
            for (key, page) in TREE.iter().zip(&pages) {
                if !page
                    .as_ref()
                    .is_some_and(|page| page.status == RunStatus::AwaitingApproval)
                {
                    continue;
                }
                let run = tree_child(key);
                let pending = match engine.pending(&run).await {
                    Ok(pending) => pending,
                    Err(error) => {
                        assert!(tripped(), "pending failed without a fault: {error}");
                        return false;
                    }
                };
                for request in pending {
                    match engine.resolve(&run, request.id(), allow()).await {
                        Ok(_) => {}
                        Err(error) if code(&error) == "already_resolved" => {}
                        Err(error) => {
                            assert!(tripped(), "resolve failed without a fault: {error}");
                            return false;
                        }
                    }
                }
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    panic!("the host gave up waiting for the tree");
}

/// The outcome of one case of a tree.
struct TreeOutcome {
    /// The results of the parent and of `a`, `b` and `c`.
    results: Vec<ResultResult>,
    /// Their logs.
    logs: Vec<Vec<Value>>,
    /// Their effect records in the store.
    effects: Vec<Vec<EffectRecord>>,
    /// Every run of the store.
    runs: Vec<RunId>,
    /// The parent's files.
    files: Vec<Option<String>>,
    /// Writes of the first engine (for the baseline: of the whole tree).
    writes: usize,
    /// The content of each `patch_ref` of the parent's approvals, as the store holds it.
    patches: Vec<Option<Vec<u8>>>,
    /// The content of the diff of `a`, as `a`'s result names it.
    diff_of_a: Option<Vec<u8>>,
}

fn tree_runs() -> Vec<RunId> {
    let mut runs = vec![run_id("matrix")];
    runs.extend(TREE.iter().map(|key| tree_child(key)));
    runs
}

/// Run a case of a tree: one engine per entry of `faults`, then one without a fault that
/// finishes the tree. After a dead engine, the leases it held have expired before the next
/// one starts.
async fn run_tree(faults: &[(usize, Fault)], tree: &Tree) -> TreeOutcome {
    let harness = Harness::new();
    let parent = run_id("matrix");
    let mut first_writes = None;
    let mut stages: Vec<Option<(usize, Fault)>> = faults.iter().copied().map(Some).collect();
    stages.push(None);
    for (stage, fault) in stages.iter().enumerate() {
        let faulty = Arc::new(match fault {
            Some((n, fault)) => FaultyStore::new(Arc::new(harness.store.clone()), *n, *fault),
            None => FaultyStore::counting(Arc::new(harness.store.clone())),
        });
        let engine = tree.engine(&harness, faulty.clone());
        let case = format!("{}: {faults:?}, engine {}", tree.name(), stage + 1);
        let alive = if harness.store.load(&parent).await.unwrap().is_none() {
            let started = engine.start_marked(tree.params(), vec![owner_mark()]).await;
            assert_eq!(
                started.is_err(),
                matches!(fault, Some((1, _))),
                "{case}: start fails exactly when its own write does"
            );
            started.is_ok()
        } else {
            let now = harness.clock.now();
            let mut leased = false;
            for run in harness.store.runs().await.unwrap() {
                let head = harness.store.head(&run).await.unwrap().unwrap();
                leased |= head.lease.is_some_and(|lease| lease.expires_at_ms > now);
            }
            if leased {
                harness.clock.advance(AFTER_LEASE_MS);
            }
            if tree.cancel {
                // As a runtime does when it starts; its errors are the fault's.
                let _ = engine.recover_all().await;
            }
            let resumed = engine.resume(&parent).await;
            assert!(resumed.is_ok() || faulty.tripped(), "{case}: {resumed:?}");
            resumed.is_ok()
        };
        let finished = alive && tree_host(&engine, tree, fault.map(|_| faulty.as_ref())).await;
        first_writes.get_or_insert(faulty.writes());
        // Whatever was interrupted, every run of the tree that exists has the parent's mark
        // (created with it, or inherited in the same write), and none that does not.
        for run in tree_runs() {
            marked(&harness, &run, &[owner_mark()], &case).await;
        }
        if fault.is_none() {
            assert!(finished, "{case}: the last engine finishes the tree");
            let mut outcome = TreeOutcome {
                results: Vec::new(),
                logs: Vec::new(),
                effects: Vec::new(),
                runs: harness.store.runs().await.unwrap(),
                files: Vec::new(),
                writes: first_writes.unwrap(),
                patches: Vec::new(),
                diff_of_a: None,
            };
            for run in tree_runs() {
                outcome
                    .results
                    .push(engine.result(&run, None).await.unwrap());
                outcome.logs.push(all_events(&engine, &run).await);
                outcome.effects.push(harness.store.effects(&run));
            }
            for path in ["a.txt", "b.txt", "c.txt"] {
                outcome.files.push(file(&harness, &parent, path).await);
            }
            for event in &outcome.logs[0] {
                if event["type"] == "approval.requested" {
                    let reference = event["patch_ref"].as_str().unwrap_or("none");
                    let stored = harness.store.artifact(&parent, reference).await.unwrap();
                    outcome
                        .patches
                        .push(stored.map(|artifact| artifact.content));
                }
            }
            if let Some(diff) = outcome.results[1].diffs.first() {
                let a = tree_child("a");
                let stored = harness.store.artifact(&a, diff.reference.as_str()).await;
                outcome.diff_of_a = stored.unwrap().map(|artifact| artifact.content);
            }
            outcome.runs.sort();
            return outcome;
        }
        if !faulty.tripped() {
            assert!(finished, "{case}");
        }
        // The process dies.
        drop(engine);
    }
    unreachable!()
}

/// What must not depend on interruptions, for every run of the tree: call IDs removed.
fn tree_essence(result: &ResultResult) -> Value {
    fn strip(value: &mut Value) {
        match value {
            Value::Object(members) => {
                members.remove("call");
                members.values_mut().for_each(strip);
            }
            Value::Array(items) => items.iter_mut().for_each(strip),
            _ => {}
        }
    }
    let mut essence = essence(result);
    strip(&mut essence);
    essence
}

/// Everything that must hold after every case of a tree, whatever was interrupted.
fn check_tree(case: &str, outcome: &TreeOutcome, baseline: &TreeOutcome, tree: &Tree) {
    let runs = tree_runs();
    // No child lost, none created twice, nothing else created.
    let mut expected = runs.clone();
    expected.sort();
    assert_eq!(outcome.runs, expected, "{case}");
    for (index, run) in runs.iter().enumerate() {
        let case = format!("{case}, {run}");
        assert_eq!(
            tree_essence(&outcome.results[index]),
            tree_essence(&baseline.results[index]),
            "{case}"
        );
        let events = &outcome.logs[index];
        contiguous(events, &case);
        assert_eq!(count(events, "run.started"), 1, "{case}");
        assert_eq!(
            count(events, "run.completed") + count(events, "run.cancelled"),
            1,
            "{case}"
        );
        assert!(
            matches!(
                events.last().unwrap()["type"].as_str(),
                Some("run.completed" | "run.cancelled")
            ),
            "{case}: nothing after the end"
        );
        assert_eq!(count(events, "run.failed"), 0, "{case}");
        // The calls the store records are those the events show, executed at most once.
        let calls: Vec<EffectRecord> = outcome.effects[index]
            .iter()
            .filter(|record| matches!(record.action.as_str(), "model" | "tool"))
            .cloned()
            .collect();
        assert_eq!(rebuild(events), stored(&calls), "{case}");
        audit(&case, events, &["take"]);
    }
    let parent = &outcome.logs[0];
    assert_eq!(count(parent, "child.started"), 3, "{case}");
    // The refused spawn and, in `children`, the refused join are each recorded once, as the
    // parent's effects, with the reason the controller was given.
    let refusal = |effect: &str| {
        let records: Vec<&EffectRecord> = outcome.effects[0]
            .iter()
            .filter(|record| record.effect.as_str() == effect)
            .collect();
        assert_eq!(records.len(), 1, "{case}: {effect}");
        records[0]
            .result
            .as_ref()
            .map(|result| result["error"]["data"]["reason"].clone())
    };
    assert_eq!(refusal("matrix/0"), Some(json!("duplicate_key")), "{case}");
    if !tree.cancel {
        assert_eq!(refusal("matrix/2"), Some(json!("too_large")), "{case}");
    }
    if tree.cancel {
        assert_eq!(count(parent, "child.finished"), 0, "{case}");
        assert_eq!(parent.last().unwrap()["reason"], "enough", "{case}");
        for events in &outcome.logs[1..] {
            assert_eq!(
                events.last().unwrap()["reason"],
                "the parent run matrix ended",
                "{case}"
            );
        }
        assert_eq!(
            types(&outcome.logs[3]),
            ["run.started", "run.cancelled"],
            "{case}: c waited for a slot until the end"
        );
        assert_eq!(count(&outcome.logs[2], "approval.requested"), 1, "{case}");
        assert_eq!(count(&outcome.logs[2], "approval.invalidated"), 1, "{case}");
        assert_eq!(tree.takes.load(Ordering::SeqCst), 0, "{case}");
        assert!(outcome.patches.is_empty(), "{case}");
    } else {
        assert_eq!(count(parent, "child.finished"), 3, "{case}");
        assert_eq!(count(&outcome.logs[2], "approval.requested"), 1, "{case}");
        assert_eq!(count(&outcome.logs[2], "approval.resolved"), 1, "{case}");
        assert_eq!(
            tree.takes.load(Ordering::SeqCst),
            2,
            "{case}: each diff was applied exactly once"
        );
        // The take of `a`'s diff (it touches a.txt) was deferred once; its approval's patch_ref
        // is `a`'s diff, stored in the parent and readable after any recovery (T1).
        assert_eq!(count(parent, "approval.requested"), 1, "{case}");
        assert!(outcome.diff_of_a.is_some(), "{case}");
        assert_eq!(
            outcome.patches,
            std::slice::from_ref(&outcome.diff_of_a),
            "{case}"
        );
    }
    assert_eq!(outcome.files, baseline.files, "{case}");
    tree.requests.check.assert_clean();
}

async fn tree_baseline(cancel: bool) -> TreeOutcome {
    let tree = Tree::new(cancel);
    let outcome = run_tree(&[], &tree).await;
    check_tree("baseline", &outcome, &outcome, &tree);
    outcome
}

#[tokio::test]
async fn the_trees_without_faults() {
    let base = tree_baseline(false).await;
    let parent = &base.results[0];
    assert_eq!(parent.status, RunStatus::Completed, "{parent:?}");
    let output = parent.output.as_ref().unwrap();
    for (joined, key) in output["children"].as_array().unwrap().iter().zip(TREE) {
        assert_eq!(joined["key"], key);
        assert_eq!(joined["status"], "completed");
    }
    // The parent's steps, and each child's three.
    assert_eq!(parent.usage.steps, 8 + 3 * 3);
    let applied = reins_core::testing::revision_of_files(&[
        ("a.txt", LEFT),
        ("b.txt", MIDDLE),
        ("c.txt", "c\n"),
    ]);
    assert_eq!(output["revision"], applied.as_str());
    assert_eq!(
        base.files,
        [
            Some(LEFT.to_owned()),
            Some(MIDDLE.to_owned()),
            Some("c\n".to_owned())
        ]
    );
    for result in &base.results[1..] {
        assert_eq!(result.status, RunStatus::Completed);
        assert_eq!(result.evidence.len(), 1);
    }
    assert!(base.writes >= 30, "{}", base.writes);

    let cancelled = tree_baseline(true).await;
    for result in &cancelled.results {
        assert_eq!(result.status, RunStatus::Cancelled, "{result:?}");
    }
    assert_eq!(
        cancelled.files,
        [
            Some("a\n".to_owned()),
            Some("b\n".to_owned()),
            Some("c\n".to_owned())
        ]
    );
}

#[tokio::test]
async fn the_trees_survive_a_fault_at_every_write() {
    for cancel in [false, true] {
        let base = tree_baseline(cancel).await;
        let boundaries = base.writes;
        for boundary in 1..=boundaries {
            for fault in [Fault::Fail, Fault::Crash] {
                let tree = Tree::new(cancel);
                let case = format!(
                    "{}: {fault:?} at write {boundary} of {boundaries}",
                    tree.name()
                );
                let outcome = run_tree(&[(boundary, fault)], &tree).await;
                check_tree(&case, &outcome, &base, &tree);
                tree.requests.resent_unchanged(&case);
            }
        }
    }
}

#[tokio::test]
async fn the_trees_survive_an_interrupted_recovery() {
    for cancel in [false, true] {
        let base = tree_baseline(cancel).await;
        let boundaries = base.writes;
        for boundary in 1..=boundaries {
            for second in [1, 2] {
                for fault in [Fault::Fail, Fault::Crash] {
                    let tree = Tree::new(cancel);
                    let case = format!(
                        "{}: Crash at write {boundary}, then {fault:?} at write {second} of the recovery",
                        tree.name()
                    );
                    let outcome =
                        run_tree(&[(boundary, Fault::Crash), (second, fault)], &tree).await;
                    check_tree(&case, &outcome, &base, &tree);
                    tree.requests.resent_unchanged(&case);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The case `artifacts` (revision 1.4, sections 7.5 and 7.10): an idempotent tool puts a PNG with
// its call's handle (`ToolCall::artifacts`), a model call names it as an image source, which the
// engine resolves before the provider sees the request, through a context builder that counts
// its calls; then a tool that is not idempotent puts a snapshot and reconciles by looking for it
// in the store. Every `put_artifact` is a write of the matrix. In every case the result is the
// baseline's, both artifacts are stored and every reference an event names resolves, each model
// call got the image's bytes, and each `model.started` has its one `context.assembled`.

mod artifacts_case {
    use super::*;

    use async_trait::async_trait;
    use reins_core::artifacts::decode_base64;
    use reins_core::context::{AssembledContext, ContextBuilder, ContextRequest};
    use reins_core::store::MemoryStore;
    use reins_protocol::common::{ChatFeature, PutKind};
    use reins_protocol::events::ContextItem;
    use reins_protocol::ident::Name;

    /// A one-pixel PNG.
    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGNgYGD4DwABBAEAwS2OUAAAAABJRU5ErkJggg==";
    const SNAPSHOT: &str = "the state after the answer\n";

    fn capturing(call: DecideCall) -> Result<Decision, ErrorObject> {
        let mut state = call.state.clone();
        let next = match &call.event {
            ControllerEvent::Start => json!({"type": "tool", "name": "capture", "args": {}}),
            ControllerEvent::Tool {
                name,
                result: Ok(output),
            } if name.as_str() == "capture" => {
                let image = output.value["ref"].clone();
                state.insert("image".into(), image.clone());
                json!({"type": "model", "name": "coder", "args": {"messages": [{"role": "user", "content": [
                    {"type": "text", "text": "What does it show?"},
                    {"type": "image", "source": {"type": "artifact", "ref": image}}
                ]}]}})
            }
            ControllerEvent::Model { result: Ok(_), .. } => {
                json!({"type": "tool", "name": "snapshot", "args": {}})
            }
            ControllerEvent::Tool {
                result: Ok(output), ..
            } => {
                json!({"type": "finish", "output": {"image": state["image"], "snapshot": output.value["ref"]}})
            }
            other => {
                json!({"type": "fail", "error": {"code": "internal", "message": format!("unexpected {other:?}")}})
            }
        };
        Ok(Decision::new(state, action(next)))
    }

    /// Puts the PNG with the call's handle. Idempotent: the reference is content-addressed.
    fn capture(executions: Arc<AtomicUsize>) -> FnTool {
        FnTool::new(
            spec(json!({
                "name": "capture",
                "description": "Takes a screenshot.",
                "input_schema": {"type": "object"},
                "effects": [],
                "idempotent": true
            })),
            move |call, _, _| {
                executions.fetch_add(1, Ordering::SeqCst);
                async move {
                    let artifacts = call.artifacts.expect("an engine gives the call a handle");
                    let put = artifacts
                        .put(
                            PutKind::Binary,
                            Some("image/png"),
                            decode_base64(PNG).unwrap(),
                        )
                        .await?;
                    Ok(ToolOutput::new(json!({"ref": put.reference})))
                }
            },
        )
    }

    fn snapshot_ref() -> String {
        ArtifactRecord::new(ArtifactKind::Text, Some("text/plain"), SNAPSHOT.into())
            .descriptor
            .reference
            .to_string()
    }

    /// Puts a snapshot. Not idempotent (as far as the engine knows); it reconciles by looking
    /// for its artifact in the store, which is all a recovery has: a reconciliation has no
    /// handle.
    struct Snapshot {
        executions: Arc<AtomicUsize>,
        store: MemoryStore,
    }

    #[async_trait]
    impl Tool for Snapshot {
        fn spec(&self) -> ToolSpec {
            spec(json!({
                "name": "snapshot",
                "description": "Keeps the state.",
                "input_schema": {"type": "object"},
                "effects": ["net"],
                "idempotent": false
            }))
        }

        async fn invoke(
            &self,
            call: ToolCall,
            _progress: ProgressSink,
            _cancel: CancelToken,
        ) -> Result<ToolOutput, ErrorObject> {
            self.executions.fetch_add(1, Ordering::SeqCst);
            let artifacts = call.artifacts.expect("an engine gives the call a handle");
            let put = artifacts
                .put(PutKind::Text, Some("text/plain"), SNAPSHOT.into())
                .await?;
            Ok(ToolOutput::new(json!({"ref": put.reference})))
        }

        async fn reconcile(&self, call: ToolCall) -> Reconciliation {
            assert!(call.artifacts.is_none(), "a reconciliation has no handle");
            match self.store.artifact(&call.run, &snapshot_ref()).await {
                Ok(Some(_)) => {
                    Reconciliation::Applied(ToolOutput::new(json!({"ref": snapshot_ref()})))
                }
                Ok(None) => Reconciliation::NotApplied,
                Err(_) => Reconciliation::Unknown,
            }
        }
    }

    /// Passes the arguments through with one item, counting its calls.
    struct Counting(Arc<AtomicUsize>);

    #[async_trait]
    impl ContextBuilder for Counting {
        async fn assemble(&self, request: ContextRequest) -> Result<AssembledContext, ErrorObject> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(AssembledContext {
                args: request.args,
                items: vec![ContextItem {
                    source: Name::new("task").unwrap(),
                    reference: None,
                    bytes: 18,
                    tokens: None,
                    selected: true,
                    reason: None,
                }],
                tokens: None,
            })
        }
    }

    pub(super) struct Artifacts {
        provider: Arc<ScriptedProvider>,
        capture: Arc<AtomicUsize>,
        snapshot: Arc<AtomicUsize>,
        builder: Arc<AtomicUsize>,
        requests: Arc<Requests>,
    }

    impl Artifacts {
        pub(super) fn new() -> Self {
            let answer = json!({"text": "One pixel.", "tool_calls": [], "stop": "end", "usage": {"input_tokens": 1, "output_tokens": 1}});
            Self {
                provider: Arc::new(
                    ScriptedProvider::new()
                        .with_features([ChatFeature::Image].into_iter().collect())
                        .respond_value("coder", answer),
                ),
                capture: Arc::default(),
                snapshot: Arc::default(),
                builder: Arc::default(),
                requests: Arc::default(),
            }
        }
    }

    impl Case for Artifacts {
        fn engine(&self, harness: &Harness, store: Arc<dyn Store>) -> Engine {
            harness
                .builder()
                .store(store)
                .tap(self.requests.clone())
                .controller("capturing", controller(FnController::new(capturing)))
                .model_provider("seeing", self.provider.clone())
                .context_builder("counting", Arc::new(Counting(self.builder.clone())))
                .tool(tool(capture(self.capture.clone())))
                .tool(tool(Snapshot {
                    executions: self.snapshot.clone(),
                    store: harness.store.clone(),
                }))
                .build()
                .unwrap()
        }

        fn params(&self) -> StartParams {
            let config = config(json!({
                "version": 1,
                "controller": {"kind": "builtin", "name": "capturing"},
                "models": {"coder": {"provider": "seeing"}},
                "context": {"builder": "counting"},
                "tools": ["capture", "snapshot"],
                "policy": {"default": "allow"},
                "grants": ["net"]
            }));
            start_params("matrix", json!({"task": TASK}), None, config)
        }
    }

    /// Every string of `value` that has the form of an artifact reference.
    fn references(value: &Value, found: &mut Vec<String>) {
        match value {
            Value::String(text) => {
                let looks = ["binary_", "text_", "json_", "log_", "diff_"]
                    .iter()
                    .any(|kind| {
                        text.strip_prefix(kind).is_some_and(|hex| {
                            hex.len() == 16 && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
                        })
                    });
                if looks {
                    found.push(text.clone());
                }
            }
            Value::Array(items) => items.iter().for_each(|item| references(item, found)),
            Value::Object(members) => members.values().for_each(|item| references(item, found)),
            _ => {}
        }
    }

    pub(super) async fn check(
        case: &str,
        outcome: &Outcome,
        base: &ResultResult,
        deployment: &Artifacts,
    ) {
        assert_eq!(
            outcome.result.status,
            RunStatus::Completed,
            "{case}: {:?}",
            outcome.result
        );
        assert_eq!(essence(&outcome.result), essence(base), "{case}");
        let output = outcome.result.output.as_ref().unwrap();
        assert_eq!(output["snapshot"], snapshot_ref(), "{case}");
        let events = &outcome.events;
        contiguous(events, case);
        assert_eq!(count(events, "tool.failed"), 0, "{case}");
        assert_eq!(count(events, "model.failed"), 0, "{case}");
        assert_eq!(count(events, "model.completed"), 1, "{case}");
        // One context per started model call, and a builder call for each of them at least
        // (an attempt interrupted before its started mark built one that no event shows).
        let started = count(events, "model.started");
        assert!(started >= 1, "{case}");
        assert_eq!(count(events, "context.assembled"), started, "{case}");
        assert!(
            deployment.builder.load(Ordering::SeqCst) >= started,
            "{case}"
        );
        // Every model call got the image's bytes, never the reference.
        let calls = deployment.provider.calls();
        assert!(!calls.is_empty(), "{case}");
        for call in &calls {
            let source = &call.args["messages"][0]["content"][1]["source"];
            assert_eq!(source["type"], "base64", "{case}");
            assert_eq!(source["data"], PNG, "{case}");
            assert_eq!(source["media_type"], "image/png", "{case}");
        }
        // The snapshot was taken at least once, and stored once whatever the reconciliation
        // found; the capture likewise.
        assert!(deployment.snapshot.load(Ordering::SeqCst) >= 1, "{case}");
        assert!(deployment.capture.load(Ordering::SeqCst) >= 1, "{case}");
        // Every reference an event or the record names is stored.
        let store = &outcome.store;
        let mut found = Vec::new();
        references(&Value::Array(events.clone()), &mut found);
        references(&outcome.record, &mut found);
        references(output, &mut found);
        assert!(found.len() >= 2, "{case}: {found:?}");
        for reference in found {
            assert!(
                store
                    .artifact(&run_id("matrix"), &reference)
                    .await
                    .unwrap()
                    .is_some(),
                "{case}: {reference} is named but not stored"
            );
        }
        deployment.requests.resent_unchanged(case);
        deployment.requests.check.assert_clean();
    }
}

#[tokio::test]
async fn the_case_artifacts_survives_a_fault_at_every_write_and_in_recovery() {
    use artifacts_case::Artifacts;
    let deployment = Artifacts::new();
    let base = run_case(&[], &deployment).await;
    artifacts_case::check("artifacts: baseline", &base, &base.result, &deployment).await;
    effects_match("artifacts: baseline", &base, &["snapshot"]);
    let mut tally: BTreeMap<String, usize> = BTreeMap::new();
    for boundary in 1..=base.writes {
        for fault in [Fault::Fail, Fault::Crash] {
            let case = format!("artifacts: {fault:?} at write {boundary}");
            let deployment = Artifacts::new();
            let outcome = run_case(&[(boundary, fault)], &deployment).await;
            artifacts_case::check(&case, &outcome, &base.result, &deployment).await;
            effects_match(&case, &outcome, &["snapshot"]);
            for event in outcome
                .events
                .iter()
                .filter(|event| event["type"] == "effect.reconciled")
            {
                *tally
                    .entry(format!("{} {}", event["tool"], event["outcome"]))
                    .or_default() += 1;
            }
            // A crash during the recovery as well.
            for second in [1, 2] {
                let case = format!("{case}, then {fault:?} at write {second} of the recovery");
                let deployment = Artifacts::new();
                let outcome =
                    run_case(&[(boundary, Fault::Crash), (second, fault)], &deployment).await;
                artifacts_case::check(&case, &outcome, &base.result, &deployment).await;
            }
        }
    }
    // The snapshot's put was found by a reconciliation (an orphan that became the result) and
    // missed by another (executed again).
    assert!(tally.contains_key("\"snapshot\" \"applied\""), "{tally:?}");
    assert!(
        tally.contains_key("\"snapshot\" \"not_applied\""),
        "{tally:?}"
    );
}
