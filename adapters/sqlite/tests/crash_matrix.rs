//! The crash matrix of `reins-core` (`core/tests/crash_matrix.rs`) on an SQLite file.
//!
//! One run exercises every kind of step the engine persists: a model call, a tool that is not
//! idempotent and that policy defers to the host (a patch), an idempotent check that returns
//! evidence, a second non-idempotent tool the engine can reconcile (a changelog entry, which
//! changes the revision the evidence was bound to), a `finish` the verification gate rejects, a
//! second check and the accepted `finish`. The store then fails, and separately "crashes" (the
//! write reaches the file but the engine never learns so), at every single write of the run in
//! turn. After each fault the process "dies": the next engine opens the file again, with new
//! connections, as a new process would, and carries on as a host would, allowing every approval.
//!
//! In every case the result equals the result of the same run on `MemoryStore` without any fault
//! (except call IDs, sequence numbers and time), the patch and the changelog entry happen exactly
//! once, the log is contiguous, and every message validates.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use reins_core::call::{CancelToken, ProgressSink};
use reins_core::controller::{DecideCall, Decision, FnController};
use reins_core::engine::Engine;
use reins_core::error::Error;
use reins_core::model::ScriptedProvider;
use reins_core::store::{MemoryStore, Store};
use reins_core::testing::{Fault, FaultyStore};
use reins_core::time::{Clock, ManualClock};
use reins_core::tool::{FnTool, Reconciliation, ScriptedTool, Tool, ToolCall, ToolOutput};
use reins_core::wire::SchemaCheck;
use reins_core::workspace::{MemoryWorkspaces, WorkspaceProvider};
use reins_protocol::capability::{Capability, CapabilitySet};
use reins_protocol::common::{EffectClass, IsolationLevel, RunStatus, ToolSpec};
use reins_protocol::controller::{Action, ControllerEvent};
use reins_protocol::events::AnyEvent;
use reins_protocol::host::{ApprovalResponse, ResolveResponse, ResultResult, StartParams, Task};
use reins_protocol::ident::RunId;
use reins_protocol::ErrorObject;
use reins_sqlite::SqliteStore;
use serde_json::{json, Map, Value};
use tempfile::TempDir;

const TASK: &str = "Return an empty string if the input is empty.";
const SHOUT: &str = "def shout(text):\n    return text.upper() + \"!\"\n";
const PATCH: &str = "--- a/shout.py\n+++ b/shout.py\n@@ -1,2 +1,4 @@\n def shout(text):\n+    if not text:\n+        return \"\"\n     return text.upper() + \"!\"\n";
const PATCHED: &str =
    "def shout(text):\n    if not text:\n        return \"\"\n    return text.upper() + \"!\"\n";
const ENTRY: &str = "- shout() returns an empty string for empty input\n";
/// More than the engine's lease (60 s): the lease of a dead owner has expired.
const AFTER_LEASE_MS: u64 = 61_000;

fn spec(value: Value) -> ToolSpec {
    serde_json::from_value(value).unwrap()
}

fn code(error: &Error) -> String {
    error.code().as_str().to_owned()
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
    let action: Action = serde_json::from_value(next).unwrap();
    Ok(Decision::new(state, action))
}

/// Applies `args.patch` on the content the call was authorized against. Not idempotent; counts
/// its executions and reconciles from the file content.
struct Patch {
    executions: Arc<AtomicUsize>,
}

impl Patch {
    fn inner() -> FnTool {
        let spec = spec(json!({
            "name": "apply_patch",
            "description": "Apply a unified diff to the workspace.",
            "input_schema": {"type": "object", "properties": {"patch": {"type": "string"}}, "required": ["patch"], "additionalProperties": false},
            "output_schema": {"type": "object", "properties": {"revision": {"type": "string"}}, "required": ["revision"]},
            "effects": ["fs.write"],
            "idempotent": false
        }));
        FnTool::new(spec, |call, _progress, _cancel| async move {
            let workspace = call.workspace.clone().ok_or_else(|| {
                ErrorObject::new(reins_protocol::ErrorCode::ToolFailed, "no workspace")
            })?;
            let patch = call.args["patch"].as_str().unwrap_or_default().to_owned();
            let expected = match call.base_hashes.clone() {
                Some(bound) => bound,
                None => {
                    let mut current = std::collections::BTreeMap::new();
                    for path in reins_core::diff::paths(&patch).unwrap_or_default() {
                        current.insert(path.clone(), workspace.hash(&path).await?);
                    }
                    current
                }
            };
            let revision = workspace.apply_diff(&patch, &expected).await?;
            Ok(ToolOutput::new(json!({"revision": revision})))
        })
        .with_patch(|args| args.get("patch").and_then(Value::as_str).map(str::to_owned))
    }
}

#[async_trait::async_trait]
impl Tool for Patch {
    fn spec(&self) -> ToolSpec {
        Self::inner().spec()
    }

    fn patch(&self, args: &Map<String, Value>) -> Option<String> {
        Self::inner().patch(args)
    }

    async fn invoke(
        &self,
        call: ToolCall,
        progress: ProgressSink,
        cancel: CancelToken,
    ) -> Result<ToolOutput, ErrorObject> {
        self.executions.fetch_add(1, Ordering::SeqCst);
        Self::inner().invoke(call, progress, cancel).await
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

/// Appends an entry to CHANGELOG.md. Not idempotent; reconciles by looking for its entry.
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

/// The code of one deployment: every engine of a case uses the same instances, and the same
/// workspaces and clock (the file system and the time of the machine).
struct Deployment {
    provider: Arc<ScriptedProvider>,
    patch: Arc<AtomicUsize>,
    changelog: Arc<AtomicUsize>,
    check: Arc<ScriptedTool>,
    schema: Arc<SchemaCheck>,
    workspaces: Arc<MemoryWorkspaces>,
    clock: Arc<ManualClock>,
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
            provider: Arc::new(
                ScriptedProvider::new().respond_value("coder", json!({"patch": PATCH})),
            ),
            patch: Arc::default(),
            changelog: Arc::default(),
            check: Arc::new(check),
            schema: Arc::default(),
            workspaces: Arc::new(MemoryWorkspaces::new()),
            clock: Arc::new(ManualClock::at_example_time()),
        }
    }

    fn engine(&self, store: Arc<dyn Store>) -> Engine {
        let capabilities = CapabilitySet::base()
            .with(Capability::Verify)
            .with(Capability::Budget);
        Engine::builder()
            .store(store)
            .workspaces(self.workspaces.clone() as Arc<dyn WorkspaceProvider>)
            .clock(self.clock.clone())
            .tap(self.schema.clone())
            .isolation(&[IsolationLevel::None, IsolationLevel::Process])
            .controller(
                "pipeline",
                Arc::new(FnController::new(decide).with_capabilities(capabilities)),
            )
            .model_provider("scripted", self.provider.clone())
            .tool(Arc::new(Patch {
                executions: self.patch.clone(),
            }))
            .tool(Arc::new(Changelog {
                executions: self.changelog.clone(),
            }))
            .tool(self.check.clone())
            .build()
            .unwrap()
    }
}

fn run_id() -> RunId {
    RunId::new("matrix").unwrap()
}

fn params() -> StartParams {
    let config = serde_json::from_value(json!({
        "version": 1,
        "controller": {"kind": "builtin", "name": "pipeline"},
        "models": {"coder": {"provider": "scripted"}},
        "tools": ["apply_patch", "check", "changelog"],
        "policy": {"default": "allow", "rules": [{"tool": "apply_patch", "decision": "defer"}]},
        "verify": {"require": ["tests"]},
        "grants": ["fs.read", "fs.write", "exec"],
        "budget": {"max_steps": 50, "max_elapsed_ms": 3_600_000}
    }))
    .unwrap();
    let mut task = Task::new(json!({"task": TASK}));
    task.workspace = Some(MemoryWorkspaces::spec(
        &[("shout.py", SHOUT)],
        vec![EffectClass::FsRead, EffectClass::FsWrite, EffectClass::Exec],
    ));
    StartParams {
        task,
        config,
        run: Some(run_id()),
    }
}

fn allow() -> ResolveResponse {
    let mut response = ApprovalResponse::allow();
    response.identity = Some("reviewer".into());
    ResolveResponse::Approval(response)
}

/// Act as a host that allows every approval request until the run is in a final state. Returns
/// false when the store went away (the injected fault) first.
async fn host(engine: &Engine, run: &RunId, faulty: Option<&FaultyStore>) -> bool {
    let tripped = || faulty.is_some_and(FaultyStore::tripped);
    let mut after = 0;
    for _ in 0..4000 {
        if tripped() {
            return false;
        }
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

async fn all_events(engine: &Engine, run: &RunId) -> Vec<Value> {
    let mut events = Vec::new();
    let mut after = 0;
    loop {
        let page = engine.events(run, after, Some(1000), None).await.unwrap();
        if page.events.is_empty() {
            return events;
        }
        after = page.next;
        events.extend(
            page.events
                .iter()
                .map(|event: &AnyEvent| serde_json::to_value(event).unwrap()),
        );
    }
}

fn count(events: &[Value], kind: &str) -> usize {
    events.iter().filter(|event| event["type"] == kind).count()
}

/// What must not depend on interruptions or on the store.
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

struct Outcome {
    result: ResultResult,
    events: Vec<Value>,
    /// Writes of the first engine (for a run without faults: of the whole run).
    writes: usize,
    /// The file, when the run was on SQLite.
    file: Option<PathBuf>,
}

/// Where a case keeps its runs: one `MemoryStore` shared by the engines of the case, or one file
/// that every engine opens again.
enum Backing {
    Memory(MemoryStore),
    File(PathBuf),
}

impl Backing {
    /// What the next "process" sees.
    async fn open(&self) -> Arc<dyn Store> {
        match self {
            Backing::Memory(store) => Arc::new(store.clone()),
            Backing::File(path) => Arc::new(SqliteStore::open(path).await.unwrap()),
        }
    }
}

/// Run the case: one engine per entry of `faults` (each breaks at its write, counted from 1),
/// then a last engine without a fault that finishes the run. Each engine opens the store anew.
async fn run_case(
    faults: &[(usize, Fault)],
    deployment: &Deployment,
    backing: &Backing,
) -> Outcome {
    let run = run_id();
    let mut first_writes = None;
    let mut stages: Vec<Option<(usize, Fault)>> = faults.iter().copied().map(Some).collect();
    stages.push(None);
    for (stage, fault) in stages.iter().enumerate() {
        let store = backing.open().await;
        let faulty = Arc::new(match fault {
            Some((n, fault)) => FaultyStore::new(store.clone(), *n, *fault),
            None => FaultyStore::counting(store.clone()),
        });
        let engine = deployment.engine(faulty.clone());
        let case = format!("{faults:?}, engine {}", stage + 1);
        let alive = match store.load(&run).await.unwrap() {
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
                let now = deployment.clock.now_ms();
                let leased = stored
                    .lease
                    .as_ref()
                    .is_some_and(|lease| lease.expires_at_ms > now);
                if leased {
                    // The dead owner's lease is in the file: nobody may execute the run yet.
                    let owned = engine.resume(&run).await.unwrap_err();
                    assert_eq!(code(&owned), "conflict", "{case}");
                    deployment.clock.advance(AFTER_LEASE_MS);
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
            engine.shutdown().await;
            return Outcome {
                result,
                events,
                writes: first_writes.unwrap(),
                file: match backing {
                    Backing::File(path) => Some(path.clone()),
                    Backing::Memory(_) => None,
                },
            };
        }
        if !faulty.tripped() {
            assert!(finished, "{case}");
        }
        // The process dies.
        drop(engine);
    }
    unreachable!()
}

/// Everything that must hold after every case, whatever was interrupted.
async fn check_case(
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
    for (index, event) in events.iter().enumerate() {
        assert_eq!(event["seq"], json!(index as u64 + 1), "{case}: {events:#?}");
    }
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
        assert_ne!(
            event["outcome"], "unknown",
            "{case}: both tools can always tell"
        );
        let key = format!(
            "{} {}",
            event["tool"].as_str().unwrap(),
            event["outcome"].as_str().unwrap()
        );
        *tally.entry(key).or_default() += 1;
    }
    assert_eq!(events.last().unwrap()["type"], "run.completed", "{case}");
    deployment.schema.assert_clean();
    if let Some(file) = &outcome.file {
        file_agrees(case, file, events).await;
    }
}

/// A process that opens the file afterwards reads the same log, the run as ended and the patch
/// effect with exactly one result.
async fn file_agrees(case: &str, file: &Path, events: &[Value]) {
    let store = SqliteStore::open(file).await.unwrap();
    let run = run_id();
    assert_eq!(
        store.events(&run, 0, usize::MAX).await.unwrap(),
        events,
        "{case}: the log in the file"
    );
    let head = store.head(&run).await.unwrap().unwrap();
    assert_eq!(
        (head.status, head.seq, head.lease),
        (Some(RunStatus::Completed), events.len() as u64, None),
        "{case}: the head in the file"
    );
    assert!(store.active_runs().await.unwrap().is_empty(), "{case}");
    let effects = store.effects(&run).await.unwrap();
    let patches: Vec<_> = effects
        .iter()
        .filter(|effect| effect.name.as_deref() == Some("apply_patch"))
        .collect();
    assert_eq!(patches.len(), 1, "{case}: {effects:#?}");
    assert!(
        patches[0].result.as_ref().unwrap().get("value").is_some(),
        "{case}"
    );
    assert!(
        effects.iter().all(|effect| effect.result.is_some()),
        "{case}: every effect has its result: {effects:#?}"
    );
}

/// The run on `MemoryStore` without faults: the reference every SQLite case must reproduce.
async fn reference() -> ResultResult {
    let deployment = Deployment::new();
    let outcome = run_case(&[], &deployment, &Backing::Memory(MemoryStore::new())).await;
    assert_eq!(outcome.result.status, RunStatus::Completed);
    outcome.result
}

#[tokio::test]
async fn the_run_on_a_file_equals_the_run_in_memory() {
    let reference = reference().await;
    let directory = TempDir::new().unwrap();
    let deployment = Deployment::new();
    let backing = Backing::File(directory.path().join("runs.db"));
    let outcome = run_case(&[], &deployment, &backing).await;
    let mut tally = BTreeMap::new();
    check_case("no fault", &outcome, &reference, &deployment, &mut tally).await;
    assert_eq!(outcome.result.usage.steps, 7);
    assert!(
        outcome.writes >= 20,
        "one write per persistence boundary: {}",
        outcome.writes
    );
}

#[tokio::test]
async fn a_fault_at_every_single_write_then_a_reopened_file_changes_nothing_but_the_log() {
    let reference = reference().await;
    let directory = TempDir::new().unwrap();
    let boundaries = {
        let deployment = Deployment::new();
        let backing = Backing::File(directory.path().join("baseline.db"));
        run_case(&[], &deployment, &backing).await.writes
    };
    let mut tally = BTreeMap::new();
    for boundary in 1..=boundaries {
        for fault in [Fault::Fail, Fault::Crash] {
            let case = format!("{fault:?} at write {boundary} of {boundaries}");
            let deployment = Deployment::new();
            let backing = Backing::File(
                directory
                    .path()
                    .join(format!("{fault:?}_{boundary}.db").to_lowercase()),
            );
            let outcome = run_case(&[(boundary, fault)], &deployment, &backing).await;
            check_case(&case, &outcome, &reference, &deployment, &mut tally).await;
        }
    }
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
}

#[tokio::test]
async fn a_recovery_that_is_itself_interrupted_changes_nothing_either() {
    let reference = reference().await;
    let directory = TempDir::new().unwrap();
    let boundaries = {
        let deployment = Deployment::new();
        let backing = Backing::File(directory.path().join("baseline.db"));
        run_case(&[], &deployment, &backing).await.writes
    };
    let mut tally = BTreeMap::new();
    for boundary in 1..=boundaries {
        // The first process crashes at `boundary`; the one that recovers the run fails or crashes
        // at its first or second write; a third finishes.
        for second in [1, 2] {
            for fault in [Fault::Fail, Fault::Crash] {
                let case = format!(
                    "Crash at write {boundary}, then {fault:?} at write {second} of the recovery"
                );
                let deployment = Deployment::new();
                let backing = Backing::File(
                    directory
                        .path()
                        .join(format!("crash_{boundary}_{fault:?}_{second}.db").to_lowercase()),
                );
                let outcome = run_case(
                    &[(boundary, Fault::Crash), (second, fault)],
                    &deployment,
                    &backing,
                )
                .await;
                check_case(&case, &outcome, &reference, &deployment, &mut tally).await;
                assert_eq!(
                    count(&outcome.events, "run.resumed") >= 1,
                    boundary < boundaries,
                    "{case}"
                );
            }
        }
    }
}
