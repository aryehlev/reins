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
//!
//! Revision 1.4 adds three things. The run is started with a mark (`Engine::start_marked`), which
//! the create commit stores: whenever the run exists in the file its mark is there, and while it
//! does not, the mark is not either. The lease of a dead process is taken over at once, without
//! waiting for it to expire: the process's owner lock is free (`tests/owners.rs`). And the
//! retention writes, `delete_run` and `reclaim`, fail and crash at their one write: a failed one
//! changes nothing, a crashed one changes everything it would have, and the next one succeeds.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use reins_core::call::{CancelToken, ProgressSink};
use reins_core::controller::{DecideCall, Decision, FnController};
use reins_core::engine::Engine;
use reins_core::error::Error;
use reins_core::model::ScriptedProvider;
use reins_core::store::{
    ArtifactRecord, Commit, EffectRecord, LeaseChange, MemoryStore, Store, StoreError,
};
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
use reins_protocol::ident::{EffectId, RunId};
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
/// More than the engine's lease (60 s): the lease of a dead owner has expired. Only
/// `MemoryStore`, which has no owner locks, needs to wait for it.
const AFTER_LEASE_MS: u64 = 61_000;
/// How long a dead engine's aborted tasks may take to let go of its store, in rounds of
/// [`PAUSE`] (real time; normally none is needed).
const ROUNDS: usize = 5_000;
const PAUSE: Duration = Duration::from_millis(1);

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

/// The mark the run is started with.
fn mark() -> ArtifactRecord {
    let mut mark = ArtifactRecord::json(&json!({"origin": "matrix"}));
    mark.descriptor.reference = "x-origin".parse().unwrap();
    mark
}

/// The marks of a run are stored with its creation (revision 1.4): whenever the run exists, its
/// mark is there with its content, and while it does not, it is not.
async fn marked(store: &dyn Store, run: &RunId, case: &str) {
    let exists = store.load(run).await.unwrap().is_some();
    let mark = mark();
    let reference = mark.descriptor.reference.as_str();
    match store.artifact(run, reference).await {
        Ok(Some(found)) => {
            assert!(exists, "{case}: the mark of a run that does not exist");
            assert_eq!(found.content, mark.content, "{case}");
        }
        Ok(None) => panic!("{case}: the run exists without its mark"),
        Err(StoreError::NotFound(_)) => assert!(!exists, "{case}: the mark cannot be read"),
        Err(error) => panic!("{case}: {error:?}"),
    }
}

/// Wait until every handle of a dead engine's store is gone, as when its process has exited: its
/// tasks were aborted when it was dropped, and an aborted task lets go when the runtime next
/// reaches it. Then its owner lock is free.
async fn gone(store: Weak<dyn Store>, case: &str) {
    for _ in 0..ROUNDS {
        if store.strong_count() == 0 {
            return;
        }
        tokio::time::sleep(PAUSE).await;
    }
    panic!("{case}: the dead engine still holds its store");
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
    /// How often an engine took the run over from a dead one whose lease had not expired.
    takeovers: usize,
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
    let mut takeovers = 0;
    let mut stages: Vec<Option<(usize, Fault)>> = faults.iter().copied().map(Some).collect();
    stages.push(None);
    for (stage, fault) in stages.iter().enumerate() {
        let case = format!("{faults:?}, engine {}", stage + 1);
        let store = backing.open().await;
        let handle = Arc::downgrade(&store);
        marked(store.as_ref(), &run, &case).await;
        let faulty = Arc::new(match fault {
            Some((n, fault)) => FaultyStore::new(store.clone(), *n, *fault),
            None => FaultyStore::counting(store.clone()),
        });
        let engine = deployment.engine(faulty.clone());
        let alive = match store.load(&run).await.unwrap() {
            None => {
                let started = engine.start_marked(params(), vec![mark()]).await;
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
                match backing {
                    // The dead owner's lease is in the file, unexpired, but its owner lock is
                    // free (revision 1.4, section 10.3): the run is taken over at once.
                    Backing::File(_) => takeovers += usize::from(leased),
                    // Without owner locks nobody may execute the run before the lease expires.
                    Backing::Memory(_) if leased => {
                        let owned = engine.resume(&run).await.unwrap_err();
                        assert_eq!(code(&owned), "conflict", "{case}");
                        deployment.clock.advance(AFTER_LEASE_MS);
                    }
                    Backing::Memory(_) => {}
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
            drop((engine, faulty, store));
            gone(handle, &case).await;
            return Outcome {
                result,
                events,
                writes: first_writes.unwrap(),
                file: match backing {
                    Backing::File(path) => Some(path.clone()),
                    Backing::Memory(_) => None,
                },
                takeovers,
            };
        }
        if !faulty.tripped() {
            assert!(finished, "{case}");
        }
        // The process dies.
        drop((engine, faulty, store));
        gone(handle, &case).await;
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
    marked(&store, &run, case).await;
    assert!(
        store.artifact(&run, "x-origin").await.unwrap().is_some(),
        "{case}: the mark"
    );
    // Every engine is gone and no lease is left: opening the file swept every owner lock.
    let locks: Vec<_> = store
        .owners_directory()
        .and_then(|dir| std::fs::read_dir(dir).ok())
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.file_name())
                .collect()
        })
        .unwrap_or_default();
    assert!(locks.is_empty(), "{case}: {locks:?}");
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
    let mut takeovers = 0;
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
            takeovers += outcome.takeovers;
        }
    }
    assert!(
        takeovers >= boundaries,
        "most dead engines held an unexpired lease, taken over at once: {takeovers}"
    );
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

// ------------------------------------------------------------------------------------ retention

/// A final run with one large artifact, as the retention tests of `tests/store.rs` write it.
async fn final_run(store: &SqliteStore, name: &str, size: usize) -> RunId {
    let run = RunId::new(name).unwrap();
    let commit = |expected, record: Value| Commit {
        run: run.clone(),
        owner: "engine_filler".into(),
        expected_version: expected,
        now_ms: 0,
        record,
        events: Vec::new(),
        effects: Vec::new(),
        artifacts: Vec::new(),
        lease: LeaseChange::Keep,
        force: false,
    };
    let mut first = commit(0, json!({"status": "running"}));
    first.events = (1..=3)
        .map(|seq| json!({"type": "custom", "run": name, "seq": seq, "name": "x"}))
        .collect();
    first.effects = vec![EffectRecord {
        effect: EffectId::new(format!("{name}/0")).unwrap(),
        revision: 0,
        action: "tool".into(),
        name: Some("t".into()),
        started: None,
        result: Some(json!({"value": 1})),
    }];
    first.artifacts = vec![ArtifactRecord::new(
        reins_protocol::common::ArtifactKind::Log,
        None,
        (0..size)
            .map(|index| (index * 7 + name.len()) as u8)
            .collect(),
    )];
    store.create(first).await.unwrap();
    store
        .commit(commit(1, json!({"status": "completed", "ended_ms": 10})))
        .await
        .unwrap();
    run
}

/// Everything stored of a run, or `null` when nothing is.
async fn everything(store: &SqliteStore, run: &RunId) -> Value {
    let Some(stored) = store.load(run).await.unwrap() else {
        // Not a row of it is left in any table.
        let file = rusqlite::Connection::open(store.path()).unwrap();
        for table in ["runs", "events", "effects", "artifacts"] {
            let rows: i64 = file
                .query_row(
                    &format!("SELECT count(*) FROM {table} WHERE run = ?1"),
                    [run.as_str()],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(rows, 0, "{table}");
        }
        assert!(matches!(
            store.artifact(run, "x-origin").await,
            Err(StoreError::NotFound(_))
        ));
        return Value::Null;
    };
    let artifacts: Vec<String> = rusqlite::Connection::open(store.path())
        .unwrap()
        .prepare("SELECT ref FROM artifacts WHERE run = ?1 ORDER BY ref")
        .unwrap()
        .query_map([run.as_str()], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let mut contents = Vec::new();
    for reference in artifacts {
        let artifact = store.artifact(run, &reference).await.unwrap().unwrap();
        contents.push(json!([reference, artifact.content]));
    }
    json!({
        "version": stored.version,
        "record": stored.record,
        "events": store.events(run, 0, usize::MAX).await.unwrap(),
        "effects": serde_json::to_value(store.effects(run).await.unwrap()).unwrap(),
        "artifacts": contents,
    })
}

/// `delete_run` and `reclaim` are each one store write in one SQLite transaction (CW 7.4, BP 8.6).
/// Failed at that write, nothing changes; crashed (the write reached the file, the caller heard
/// an error), all of it happened; either way the next call, in a new process, succeeds, and no
/// other run changes.
#[tokio::test]
async fn delete_run_and_reclaim_are_whole_or_absent_at_a_fault() {
    let directory = TempDir::new().unwrap();
    for fault in [Fault::Fail, Fault::Crash] {
        let case = format!("{fault:?}");
        let path = directory
            .path()
            .join(format!("retention_{fault:?}.db").to_lowercase());
        // The matrix run, completed (with its mark), a run with 2 MiB to free, and one that stays.
        let deployment = Deployment::new();
        let outcome = run_case(&[], &deployment, &Backing::File(path.clone())).await;
        assert_eq!(outcome.result.status, RunStatus::Completed);
        let run = run_id();
        let store = SqliteStore::open(&path).await.unwrap();
        let filler = final_run(&store, "filler", 2 << 20).await;
        let kept = final_run(&store, "kept", 4096).await;
        let before = everything(&store, &run).await;
        let kept_before = everything(&store, &kept).await;
        assert_ne!(before, Value::Null);
        drop(store);

        // delete_run, interrupted at its write.
        let faulty = FaultyStore::new(Arc::new(SqliteStore::open(&path).await.unwrap()), 1, fault);
        assert!(matches!(
            faulty.delete_run(&run).await,
            Err(StoreError::Unavailable(_))
        ));
        assert_eq!(faulty.writes(), 1);
        drop(faulty);
        let store = SqliteStore::open(&path).await.unwrap();
        let after = everything(&store, &run).await;
        match fault {
            Fault::Fail => assert_eq!(after, before, "{case}: a failed delete changes nothing"),
            Fault::Crash => assert_eq!(after, Value::Null, "{case}: a crashed delete is whole"),
        }
        assert_eq!(everything(&store, &kept).await, kept_before, "{case}");
        // The next sweep deletes it (again).
        store.delete_run(&run).await.unwrap();
        store.delete_run(&filler).await.unwrap();
        assert_eq!(everything(&store, &run).await, Value::Null, "{case}");
        assert_eq!(
            store.runs().await.unwrap(),
            std::slice::from_ref(&kept),
            "{case}"
        );
        let (mode, free) = store.vacuum_state().await.unwrap();
        assert_eq!(mode, 2, "{case}: a new file reclaims incrementally");
        assert!(free >= 500, "{case}: 2 MiB of free pages: {free}");
        drop(store);

        // reclaim, interrupted at its write.
        let faulty = FaultyStore::new(Arc::new(SqliteStore::open(&path).await.unwrap()), 1, fault);
        assert!(matches!(
            faulty.reclaim(1_000_000).await,
            Err(StoreError::Unavailable(_))
        ));
        assert_eq!(faulty.writes(), 1);
        drop(faulty);
        let store = SqliteStore::open(&path).await.unwrap();
        let left = store.vacuum_state().await.unwrap().1;
        match fault {
            Fault::Fail => assert_eq!(left, free, "{case}: a failed reclaim frees nothing"),
            Fault::Crash => assert_eq!(left, 0, "{case}: a crashed reclaim is whole"),
        }
        assert_eq!(everything(&store, &kept).await, kept_before, "{case}");
        // The next reclaim succeeds and frees what is left.
        let reclaimed = store.reclaim(1_000_000).await.unwrap();
        assert_eq!(reclaimed.pages, u64::try_from(left).unwrap(), "{case}");
        assert_eq!(store.vacuum_state().await.unwrap().1, 0, "{case}");
        assert_eq!(everything(&store, &kept).await, kept_before, "{case}");
        assert_eq!(
            store.runs().await.unwrap(),
            std::slice::from_ref(&kept),
            "{case}"
        );
    }
}
