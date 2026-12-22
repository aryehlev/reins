//! Failures around the extensions rather than in them (specification sections 8.3, 8.8, 8.13,
//! 10.3 and 10.7): a store that is unavailable for a moment or for a while, panics in a workspace,
//! an observer or a tap, a `cancel` accepted by another engine while a call is in flight, a
//! process that restarts with the default run IDs, a cancel that lands while a run is being
//! recovered, a host operation that keeps losing the compare-and-swap, and what waiting readers
//! cost the store.

mod support;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use reins_core::call::{CancelToken, ProgressSink};
use reins_core::controller::{DecideCall, Decision, FnController};
use reins_core::engine::Engine;
use reins_core::ids::SeqIds;
use reins_core::observer::FnObserver;
use reins_core::record::RunRecord;
use reins_core::reducer::{self, Input};
use reins_core::store::{
    ArtifactRecord, Commit, EffectRecord, LeaseChange, MemoryStore, RunHead, Store, StoreError,
    StoredRun,
};
use reins_core::tool::{FnTool, Reconciliation, ScriptedTool, Tool, ToolCall, ToolOutput};
use reins_core::wire::{MessageKind, Tap};
use reins_core::workspace::{Diff, MemoryWorkspaces, OpenWorkspace, Workspace, WorkspaceProvider};
use reins_protocol::capability::{Capability, CapabilitySet};
use reins_protocol::common::{BaseHashes, EffectClasses, RunStatus, ToolSpec, WorkspaceKind};
use reins_protocol::controller::{Action, ControllerEvent};
use reins_protocol::host::{ApprovalResponse, PendingRequest, ResolveResponse, StartParams, Task};
use reins_protocol::ident::{Digest, EffectId, RevisionId, RunId, WorkspaceId};
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::{json, Map, Value};
use support::*;
use tokio::sync::Notify;

fn action(value: Value) -> Action {
    serde_json::from_value(value).unwrap()
}

// ---------------------------------------------------------------------------------------------
// A store with switches

/// How a commit breaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// Refused before it takes effect.
    Before,
    /// Takes effect, but the caller gets the error.
    After,
}

#[derive(Default)]
struct Switches {
    commits: AtomicUsize,
    /// Commits (counted from 1) that fail once with `Unavailable`.
    blips: Mutex<BTreeMap<usize, Mode>>,
    /// The commit at which the store goes down (and stays down until `down` is cleared).
    down_at: Mutex<Option<(usize, Mode)>>,
    down: AtomicBool,
    /// Every commit loses the compare-and-swap.
    conflicting: AtomicBool,
    /// The next `acquire` is preceded by a cancel of the stored run by "another process".
    cancel_on_acquire: AtomicBool,
    /// The next commit that gives the lease up says so, and waits until it is let go.
    held: Mutex<Option<Arc<Held>>>,
    /// The next run is created, and the answer waits until it is let go.
    created: Mutex<Option<Arc<Held>>>,
    loads: AtomicUsize,
    heads: AtomicUsize,
}

#[derive(Default)]
struct Held {
    reached: Notify,
    go: Notify,
}

struct Switched {
    inner: MemoryStore,
    switches: Arc<Switches>,
}

impl Switched {
    fn new(inner: MemoryStore) -> (Arc<Self>, Arc<Switches>) {
        let switches = Arc::new(Switches::default());
        (
            Arc::new(Self {
                inner,
                switches: switches.clone(),
            }),
            switches,
        )
    }

    fn up(&self) -> Result<(), StoreError> {
        if self.switches.down.load(Ordering::SeqCst) {
            Err(StoreError::Unavailable(
                "the database cannot be reached".into(),
            ))
        } else {
            Ok(())
        }
    }
}

#[async_trait]
impl Store for Switched {
    async fn create(&self, commit: Commit) -> Result<u64, StoreError> {
        self.up()?;
        let created = self.inner.create(commit).await;
        let held = self.switches.created.lock().unwrap().take();
        if let Some(held) = held {
            held.reached.notify_one();
            held.go.notified().await;
        }
        created
    }

    async fn load(&self, run: &RunId) -> Result<Option<StoredRun>, StoreError> {
        self.up()?;
        self.switches.loads.fetch_add(1, Ordering::SeqCst);
        self.inner.load(run).await
    }

    async fn head(&self, run: &RunId) -> Result<Option<RunHead>, StoreError> {
        self.up()?;
        self.switches.heads.fetch_add(1, Ordering::SeqCst);
        self.inner.head(run).await
    }

    async fn commit(&self, commit: Commit) -> Result<u64, StoreError> {
        self.up()?;
        if self.switches.conflicting.load(Ordering::SeqCst) {
            return Err(StoreError::VersionMismatch {
                expected: commit.expected_version,
                actual: commit.expected_version + 1,
            });
        }
        if commit.lease == LeaseChange::Release {
            let held = self.switches.held.lock().unwrap().take();
            if let Some(held) = held {
                held.reached.notify_one();
                held.go.notified().await;
            }
        }
        let n = self.switches.commits.fetch_add(1, Ordering::SeqCst) + 1;
        let blip = self.switches.blips.lock().unwrap().remove(&n);
        let down = self
            .switches
            .down_at
            .lock()
            .unwrap()
            .filter(|(at, _)| *at == n)
            .map(|(_, mode)| mode);
        if down.is_some() {
            self.switches.down.store(true, Ordering::SeqCst);
        }
        match blip.or(down) {
            Some(Mode::Before) => Err(StoreError::Unavailable(format!(
                "injected failure of commit {n}"
            ))),
            Some(Mode::After) => {
                self.inner.commit(commit).await?;
                Err(StoreError::Unavailable(format!(
                    "injected failure after commit {n}"
                )))
            }
            None => self.inner.commit(commit).await,
        }
    }

    async fn events(
        &self,
        run: &RunId,
        after: u64,
        limit: usize,
    ) -> Result<Vec<Value>, StoreError> {
        self.up()?;
        self.inner.events(run, after, limit).await
    }

    async fn effect(
        &self,
        run: &RunId,
        effect: &EffectId,
    ) -> Result<Option<EffectRecord>, StoreError> {
        self.up()?;
        self.inner.effect(run, effect).await
    }

    async fn artifact(
        &self,
        run: &RunId,
        reference: &str,
    ) -> Result<Option<ArtifactRecord>, StoreError> {
        self.up()?;
        self.inner.artifact(run, reference).await
    }

    async fn put_artifact(&self, run: &RunId, artifact: ArtifactRecord) -> Result<(), StoreError> {
        self.up()?;
        self.inner.put_artifact(run, artifact).await
    }

    async fn acquire(
        &self,
        run: &RunId,
        owner: &str,
        now_ms: u64,
        until_ms: u64,
    ) -> Result<u64, StoreError> {
        self.up()?;
        if self
            .switches
            .cancel_on_acquire
            .swap(false, Ordering::SeqCst)
        {
            // Another process cancels the stored run, as `Engine::cancel` does for a run it does
            // not execute, just before this engine takes the lease.
            let stored = self.inner.load(run).await?.unwrap();
            let record: RunRecord = serde_json::from_value(stored.record).unwrap();
            let reduced = reducer::reduce(
                &record,
                Input::Cancel {
                    reason: Some("elsewhere".into()),
                    facts: Default::default(),
                },
                now_ms,
            )
            .unwrap();
            self.inner
                .commit(Commit {
                    run: run.clone(),
                    owner: "another-process".into(),
                    expected_version: stored.version,
                    now_ms,
                    record: serde_json::to_value(&reduced.record).unwrap(),
                    events: reduced.events,
                    effects: reduced.effects,
                    artifacts: reduced.artifacts,
                    lease: LeaseChange::Keep,
                    force: true,
                })
                .await?;
        }
        self.inner.acquire(run, owner, now_ms, until_ms).await
    }

    async fn release(&self, run: &RunId, owner: &str) -> Result<(), StoreError> {
        self.up()?;
        self.inner.release(run, owner).await
    }

    async fn runs(&self) -> Result<Vec<RunId>, StoreError> {
        self.up()?;
        self.inner.runs().await
    }
}

// ---------------------------------------------------------------------------------------------
// A small pipeline: model → apply_patch (not idempotent, reconcilable) → check → finish

const PATCHED: &str =
    "def shout(text):\n    if not text:\n        return \"\"\n    return text.upper() + \"!\"\n";

fn pipeline(call: DecideCall) -> Result<Decision, ErrorObject> {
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
        } if name.as_str() == "apply_patch" => json!({"type": "tool", "name": "check", "args": {}}),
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
    Ok(Decision::new(call.state, action(next)))
}

/// The support patch tool with a reconciliation that looks at the file.
struct Patch {
    inner: FnTool,
    executions: Arc<AtomicUsize>,
}

#[async_trait]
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
        match workspace
            .read("shout.py")
            .await
            .ok()
            .flatten()
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .as_deref()
        {
            Some(PATCHED) => Reconciliation::Applied(ToolOutput::new(
                json!({"revision": workspace.revision().await.unwrap()}),
            )),
            Some(SHOUT) => Reconciliation::NotApplied,
            _ => Reconciliation::Unknown,
        }
    }
}

fn pipeline_engine(
    harness: &Harness,
    store: Arc<dyn Store>,
    executions: Arc<AtomicUsize>,
) -> Engine {
    let check = ScriptedTool::new(
        "check",
        vec![reins_protocol::common::EffectClass::FsRead],
        true,
    )
    .then(ToolOutput::new(json!({"passed": true})).with_evidence(
        "tests".parse().unwrap(),
        true,
        None,
    ));
    harness
        .builder()
        .store(store)
        .controller("pipeline", controller(FnController::new(pipeline)))
        .model_provider(
            "scripted",
            provider(&[("coder", json!({"patch": SECOND_PATCH}))]),
        )
        .tool(tool(Patch {
            inner: apply_patch_tool(),
            executions,
        }))
        .tool(tool(check))
        .build()
        .unwrap()
}

fn pipeline_params(run: &str) -> StartParams {
    let config = config(json!({
        "version": 1,
        "controller": {"kind": "builtin", "name": "pipeline"},
        "models": {"coder": {"provider": "scripted"}},
        "tools": ["apply_patch", "check"],
        "policy": {"default": "allow"},
        "verify": {"require": ["tests"]},
        "grants": ["fs.read", "fs.write", "exec"]
    }));
    start_params(
        run,
        json!({"task": TASK}),
        Some(shout_workspace(&all_grants())),
        config,
    )
}

fn contiguous_and_ended_once(events: &[Value], case: &str) {
    for (index, event) in events.iter().enumerate() {
        assert_eq!(
            event["seq"],
            json!(index as u64 + 1),
            "{case}: {:?}",
            types(events)
        );
    }
    let finals = events
        .iter()
        .filter(|event| {
            matches!(
                event["type"].as_str(),
                Some("run.completed" | "run.failed" | "run.cancelled")
            )
        })
        .count();
    assert_eq!(finals, 1, "{case}: {:?}", types(events));
    assert_eq!(
        events.last().unwrap()["type"],
        "run.completed",
        "{case}: {:?}",
        types(events)
    );
}

async fn pipeline_commits() -> usize {
    let harness = Harness::new();
    let (store, switches) = Switched::new(harness.store.clone());
    let engine = pipeline_engine(&harness, store, Arc::default());
    let run = engine.start(pipeline_params("baseline")).await.unwrap().run;
    assert_eq!(ended(&engine, &run).await.status, RunStatus::Completed);
    switches.commits.load(Ordering::SeqCst)
}

/// One commit fails with `Unavailable`, before or after it took effect, and the store answers
/// again at once: the engine finds out whether the commit took effect and goes on, without giving
/// the run up (no `run.resumed`) and without doing anything twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_store_that_is_unavailable_for_one_commit_does_not_stall_the_run() {
    let commits = pipeline_commits().await;
    assert!(commits >= 8, "{commits}");
    let mut cases = tokio::task::JoinSet::new();
    for n in 1..=commits {
        for mode in [Mode::Before, Mode::After] {
            cases.spawn(async move {
                let case = format!("{mode:?} commit {n} of {commits}");
                let harness = Harness::new();
                let (store, switches) = Switched::new(harness.store.clone());
                switches.blips.lock().unwrap().insert(n, mode);
                let executions = Arc::new(AtomicUsize::new(0));
                let engine = pipeline_engine(&harness, store, executions.clone());
                let run = engine.start(pipeline_params("blip")).await.unwrap().run;
                let result = ended(&engine, &run).await;
                assert_eq!(result.status, RunStatus::Completed, "{case}: {result:?}");
                assert_eq!(
                    executions.load(Ordering::SeqCst),
                    1,
                    "{case}: the patch ran once"
                );
                let events = all_events(&engine, &run).await;
                contiguous_and_ended_once(&events, &case);
                assert_eq!(count(&events, "run.resumed"), 0, "{case}: handled in place");
                assert_eq!(count(&events, "model.completed"), 1, "{case}");
                assert_eq!(count(&events, "tool.completed"), 2, "{case}");
                assert_eq!(
                    file(&harness, &run, "shout.py").await.as_deref(),
                    Some(PATCHED),
                    "{case}"
                );
                harness.check.assert_clean();
            });
        }
    }
    while let Some(case) = cases.join_next().await {
        case.unwrap();
    }
}

/// The store goes down at one commit and stays down for a while. The engine gives the run up
/// (nothing executes while the outcome of the commit is unknown), keeps its lease, and recovers
/// the run by itself once the store answers again: one `run.resumed`, the interrupted patch
/// reconciled rather than applied twice, and the same result.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_store_that_stays_unavailable_is_recovered_in_the_background() {
    let commits = pipeline_commits().await;
    let mut cases = tokio::task::JoinSet::new();
    for n in 1..=commits {
        for mode in [Mode::Before, Mode::After] {
            cases.spawn(async move {
                let case = format!("down at {mode:?} commit {n} of {commits}");
                let harness = Harness::new();
                let (store, switches) = Switched::new(harness.store.clone());
                *switches.down_at.lock().unwrap() = Some((n, mode));
                let executions = Arc::new(AtomicUsize::new(0));
                let engine = pipeline_engine(&harness, store, executions.clone());
                let run = engine.start(pipeline_params("outage")).await.unwrap().run;
                for _ in 0..400 {
                    if switches.down.load(Ordering::SeqCst) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                assert!(
                    switches.down.load(Ordering::SeqCst),
                    "{case}: the store went down"
                );
                // Longer than the retries in place: the engine gave the run up.
                tokio::time::sleep(Duration::from_millis(120)).await;
                let before = harness.store.load(&run).await.unwrap().unwrap();
                tokio::time::sleep(Duration::from_millis(50)).await;
                assert_eq!(
                    harness.store.load(&run).await.unwrap().unwrap().version,
                    before.version,
                    "{case}: nothing is recorded while down"
                );
                switches.down.store(false, Ordering::SeqCst);

                let result = ended(&engine, &run).await;
                assert_eq!(result.status, RunStatus::Completed, "{case}: {result:?}");
                assert_eq!(
                    file(&harness, &run, "shout.py").await.as_deref(),
                    Some(PATCHED),
                    "{case}"
                );
                assert_eq!(
                    executions.load(Ordering::SeqCst),
                    1,
                    "{case}: the patch ran once"
                );
                let events = all_events(&engine, &run).await;
                contiguous_and_ended_once(&events, &case);
                let resumed = count(&events, "run.resumed");
                let last_commit = n == commits;
                assert_eq!(
                    resumed,
                    usize::from(!(last_commit && mode == Mode::After)),
                    "{case}: {:?}",
                    types(&events)
                );
                harness.check.assert_clean();
            });
        }
    }
    while let Some(case) = cases.join_next().await {
        case.unwrap();
    }
}

// ---------------------------------------------------------------------------------------------
// Panics outside the extensions

/// A memory workspace whose `diff` panics.
struct DiffPanics(Arc<dyn Workspace>);

#[async_trait]
impl Workspace for DiffPanics {
    fn id(&self) -> &WorkspaceId {
        self.0.id()
    }
    fn kind(&self) -> WorkspaceKind {
        self.0.kind()
    }
    fn grants(&self) -> EffectClasses {
        self.0.grants()
    }
    fn base_revision(&self) -> RevisionId {
        self.0.base_revision()
    }
    async fn revision(&self) -> Result<RevisionId, ErrorObject> {
        self.0.revision().await
    }
    async fn read(&self, path: &str) -> Result<Option<Vec<u8>>, ErrorObject> {
        self.0.read(path).await
    }
    async fn list(&self) -> Result<Vec<String>, ErrorObject> {
        self.0.list().await
    }
    async fn hash(&self, path: &str) -> Result<Option<Digest>, ErrorObject> {
        self.0.hash(path).await
    }
    async fn write(&self, path: &str, content: Option<Vec<u8>>) -> Result<RevisionId, ErrorObject> {
        self.0.write(path, content).await
    }
    async fn apply_diff(
        &self,
        diff: &str,
        expected: &BaseHashes,
    ) -> Result<RevisionId, ErrorObject> {
        self.0.apply_diff(diff, expected).await
    }
    async fn revert(&self, diff: &str, expected: &BaseHashes) -> Result<RevisionId, ErrorObject> {
        self.0.revert(diff, expected).await
    }
    async fn diff(&self, _from: &RevisionId) -> Result<Diff, ErrorObject> {
        panic!("the workspace has a bug")
    }
    async fn fork(&self, id: WorkspaceId) -> Result<Arc<dyn Workspace>, ErrorObject> {
        self.0.fork(id).await
    }
}

struct DiffPanicsProvider(Arc<reins_core::workspace::MemoryWorkspaces>);

#[async_trait]
impl WorkspaceProvider for DiffPanicsProvider {
    async fn open(&self, request: OpenWorkspace) -> Result<Arc<dyn Workspace>, ErrorObject> {
        Ok(Arc::new(DiffPanics(self.0.open(request).await?)))
    }
}

fn writer() -> FnTool {
    let declaration = spec(
        json!({"name": "write", "description": "Writes a.txt.", "input_schema": {"type": "object"}, "effects": ["fs.write"], "idempotent": true}),
    );
    FnTool::new(declaration, |call, _progress, _cancel| async move {
        let workspace = call.workspace.unwrap();
        let revision = workspace
            .write("a.txt", Some(b"changed\n".to_vec()))
            .await?;
        Ok(ToolOutput::new(json!({"revision": revision})))
    })
}

fn write_then_finish(call: DecideCall) -> Result<Decision, ErrorObject> {
    let next = match &call.event {
        ControllerEvent::Start => json!({"type": "tool", "name": "write", "args": {}}),
        _ => json!({"type": "finish", "output": "done"}),
    };
    Ok(Decision::new(Map::new(), action(next)))
}

fn write_config() -> reins_protocol::config::RunConfig {
    config(
        json!({"version": 1, "controller": {"kind": "builtin", "name": "c"}, "tools": ["write"], "policy": {"default": "allow"}, "grants": ["fs.read", "fs.write"]}),
    )
}

/// The workspace panics while the engine computes the diff of a `finish` (in the driver, not in
/// an extension's task): the run fails with `internal` instead of staying `running` with its
/// lease renewed forever, and its lease is released.
#[tokio::test]
async fn a_workspace_that_panics_fails_the_run_instead_of_leaving_it_running() {
    let harness = Harness::new();
    let engine = harness
        .builder()
        .workspaces(Arc::new(DiffPanicsProvider(harness.workspaces.clone())))
        .controller("c", controller(FnController::new(write_then_finish)))
        .tool(tool(writer()))
        .build()
        .unwrap();
    let workspace =
        reins_core::workspace::MemoryWorkspaces::spec(&[("a.txt", "a\n")], all_grants());
    let run = engine
        .start(start_params(
            "panicking-workspace",
            json!({}),
            Some(workspace),
            write_config(),
        ))
        .await
        .unwrap()
        .run;
    let result = ended(&engine, &run).await;
    assert_eq!(result.status, RunStatus::Failed, "{result:?}");
    let error = result.error.unwrap();
    assert_eq!(error.code, ErrorCode::Internal);
    assert!(
        error.message.contains("the workspace has a bug"),
        "{}",
        error.message
    );
    let stored = harness.store.load(&run).await.unwrap().unwrap();
    assert!(
        stored.lease.is_none(),
        "the lease is released: {:?}",
        stored.lease
    );
    let events = all_events(&engine, &run).await;
    assert_eq!(
        events.last().unwrap()["type"],
        "run.failed",
        "{:?}",
        types(&events)
    );
    assert_eq!(count(&events, "run.failed"), 1);
    harness.check.assert_clean();
}

struct PanickingTap;

impl Tap for PanickingTap {
    fn message(&self, _kind: MessageKind, _message: &Value) {
        panic!("the tap has a bug");
    }
}

/// Observers and taps only watch: one that panics on every event changes nothing about the run.
#[tokio::test]
async fn observers_and_taps_that_panic_change_nothing() {
    let harness = Harness::new();
    let seen = Arc::new(AtomicUsize::new(0));
    let counted = seen.clone();
    let engine = harness
        .builder()
        .tap(Arc::new(PanickingTap))
        .observer(Arc::new(FnObserver(
            move |_event: &reins_protocol::events::Event| {
                counted.fetch_add(1, Ordering::SeqCst);
                panic!("the observer has a bug");
            },
        )))
        .controller("c", controller(FnController::new(write_then_finish)))
        .tool(tool(writer()))
        .build()
        .unwrap();
    let workspace =
        reins_core::workspace::MemoryWorkspaces::spec(&[("a.txt", "a\n")], all_grants());
    let run = engine
        .start(start_params(
            "panicking-observer",
            json!({}),
            Some(workspace),
            write_config(),
        ))
        .await
        .unwrap()
        .run;
    let result = ended(&engine, &run).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    let events = all_events(&engine, &run).await;
    assert_eq!(
        seen.load(Ordering::SeqCst),
        events.len(),
        "every event reached the observer"
    );
}

// ---------------------------------------------------------------------------------------------
// Cancel accepted by another engine

/// Engine B accepts a `cancel` for a run engine A executes, while A's call of a tool that is not
/// idempotent is in flight. A notices within its watch interval of real time (the clock is never
/// advanced, so no lease renewal is involved) and tells the call to stop: the effect does not
/// happen after the cancel.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancel_accepted_by_another_engine_stops_the_call_in_flight_promptly() {
    let harness = Harness::new();
    let saw_cancel = Arc::new(AtomicBool::new(false));
    let applied = Arc::new(AtomicBool::new(false));
    let (saw, done) = (saw_cancel.clone(), applied.clone());
    let declaration = spec(
        json!({"name": "slow", "description": "Takes long.", "input_schema": {"type": "object"}, "effects": ["net"], "idempotent": false}),
    );
    let slow = FnTool::new(declaration, move |_call, _progress, cancel| {
        let (saw, done) = (saw.clone(), done.clone());
        async move {
            tokio::select! {
                _ = cancel.cancelled() => saw.store(true, Ordering::SeqCst),
                _ = tokio::time::sleep(Duration::from_secs(10)) => done.store(true, Ordering::SeqCst),
            }
            Ok(ToolOutput::new(json!(1)))
        }
    });
    let decide = |call: DecideCall| -> Result<Decision, ErrorObject> {
        let next = match &call.event {
            ControllerEvent::Start => json!({"type": "tool", "name": "slow", "args": {}}),
            _ => json!({"type": "finish", "output": "done"}),
        };
        Ok(Decision::new(Map::new(), action(next)))
    };
    let a = harness
        .builder()
        .controller("c", controller(FnController::new(decide)))
        .tool(tool(slow))
        .build()
        .unwrap();
    let config = config(
        json!({"version": 1, "controller": {"kind": "builtin", "name": "c"}, "tools": ["slow"], "policy": {"default": "allow"}, "grants": ["net"]}),
    );
    let run = a
        .start(start_params("cancel-elsewhere", json!({}), None, config))
        .await
        .unwrap()
        .run;
    wait_for_events(&a, &run, |events| count(events, "tool.started") == 1).await;

    let b = harness
        .builder()
        .controller("c", controller(FnController::new(decide)))
        .build()
        .unwrap();
    let cancelled = b.cancel(&run, Some("stop".into())).await.unwrap();
    assert_eq!(cancelled.status, RunStatus::Cancelled);
    let began = std::time::Instant::now();
    while !saw_cancel.load(Ordering::SeqCst) && began.elapsed() < Duration::from_secs(5) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        saw_cancel.load(Ordering::SeqCst),
        "the call in flight was told to stop"
    );
    assert!(
        began.elapsed() < Duration::from_secs(3),
        "within the watch interval: {:?}",
        began.elapsed()
    );
    assert!(!applied.load(Ordering::SeqCst));
    assert_eq!(
        a.result(&run, None).await.unwrap().status,
        RunStatus::Cancelled
    );
    let events = all_events(&b, &run).await;
    assert_eq!(
        events.last().unwrap()["type"],
        "run.cancelled",
        "{:?}",
        types(&events)
    );
    assert_eq!(
        count(&events, "tool.completed") + count(&events, "tool.failed"),
        0,
        "{:?}",
        types(&events)
    );
    harness.check.assert_clean();
}

// ---------------------------------------------------------------------------------------------
// Run IDs

fn finish_at_once(_call: DecideCall) -> Result<Decision, ErrorObject> {
    Ok(Decision::new(
        Map::new(),
        action(json!({"type": "finish", "output": 1})),
    ))
}

fn minimal() -> reins_protocol::config::RunConfig {
    config(json!({"version": 1, "controller": {"kind": "builtin", "name": "c"}}))
}

/// A process that restarts over the same store with the default ID source starts new runs; an ID
/// the runtime drew that exists is drawn again rather than reported as `run_exists`, which is
/// for IDs the host chose (section 8.3).
#[tokio::test]
async fn a_process_that_restarts_starts_new_runs_without_a_conflict() {
    let harness = Harness::new();
    let first = harness
        .builder()
        .controller("c", controller(FnController::new(finish_at_once)))
        .build()
        .unwrap();
    let one = first
        .start(StartParams {
            task: Task::new(json!({})),
            config: minimal(),
            run: None,
        })
        .await
        .unwrap()
        .run;
    ended(&first, &one).await;
    drop(first);
    let second = harness
        .builder()
        .controller("c", controller(FnController::new(finish_at_once)))
        .build()
        .unwrap();
    let two = second
        .start(StartParams {
            task: Task::new(json!({})),
            config: minimal(),
            run: None,
        })
        .await
        .unwrap()
        .run;
    assert_ne!(one, two);
    assert!(
        one.as_str().starts_with("run_") && one.as_str().len() == "run_".len() + 16,
        "{one}"
    );

    // Even two sequential sources over one store do not collide: the second draws again.
    let seq = |name: &str| {
        harness
            .builder()
            .ids(Arc::new(SeqIds::new()))
            .controller(name, controller(FnController::new(finish_at_once)))
            .build()
            .unwrap()
    };
    let (a, b) = (seq("c"), seq("c"));
    let from_a = a
        .start(StartParams {
            task: Task::new(json!({})),
            config: minimal(),
            run: None,
        })
        .await
        .unwrap()
        .run;
    let from_b = b
        .start(StartParams {
            task: Task::new(json!({})),
            config: minimal(),
            run: None,
        })
        .await
        .unwrap()
        .run;
    assert_eq!((from_a.as_str(), from_b.as_str()), ("run_1", "run_2"));
    // A host that names an existing run still gets the conflict.
    let taken = b
        .start(StartParams {
            task: Task::new(json!({})),
            config: minimal(),
            run: Some(from_a.clone()),
        })
        .await
        .unwrap_err();
    assert_eq!(code(&taken), "conflict");
    assert_eq!(taken.data_member("reason"), Some(&json!("run_exists")));
}

/// Workspaces whose opens wait until the test lets each go, some of which then fail.
#[derive(Default)]
struct GatedOpens {
    inner: MemoryWorkspaces,
    entered: AtomicUsize,
    failing: AtomicUsize,
    release: Notify,
}

#[async_trait]
impl WorkspaceProvider for GatedOpens {
    async fn open(&self, request: OpenWorkspace) -> Result<Arc<dyn Workspace>, ErrorObject> {
        self.entered.fetch_add(1, Ordering::SeqCst);
        self.release.notified().await;
        let failing = |left: usize| left.checked_sub(1);
        if self
            .failing
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, failing)
            .is_ok()
        {
            return Err(ErrorObject::new(ErrorCode::Internal, "the disk is full"));
        }
        self.inner.open(request).await
    }
}

/// A host sends `start` again with the same run ID while the first is still at work (its answer
/// was slow). The second does not touch what the first is opening: it waits, and is told
/// `run_exists`; when the first fails, it starts the run. Other runs are not held up.
#[tokio::test]
async fn a_start_repeated_while_the_first_is_at_work_waits_for_its_outcome() {
    for first_fails in [false, true] {
        let harness = Harness::new();
        let gated = Arc::new(GatedOpens {
            failing: AtomicUsize::new(usize::from(first_fails)),
            ..GatedOpens::default()
        });
        let engine = Arc::new(
            harness
                .builder()
                .workspaces(gated.clone() as Arc<dyn WorkspaceProvider>)
                .controller("c", controller(FnController::new(finish_at_once)))
                .build()
                .unwrap(),
        );
        let start = |run: &str, workspace| {
            let params = start_params(run, json!({}), workspace, minimal());
            let engine = engine.clone();
            tokio::spawn(async move { engine.start(params).await })
        };
        let seen = |count: usize| {
            let gated = gated.clone();
            async move {
                while gated.entered.load(Ordering::SeqCst) < count {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            }
        };
        let files = || Some(shout_workspace(&all_grants()));
        let first = start("twice", files());
        seen(1).await;
        let second = start("twice", files());
        // Whoever asks for the run meanwhile waits as well, rather than recovering it.
        let resumed = tokio::spawn({
            let engine = engine.clone();
            async move { engine.resume(&run_id("twice")).await }
        });
        start("another", None).await.unwrap().unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(gated.entered.load(Ordering::SeqCst), 1);
        assert!(!second.is_finished());

        gated.release.notify_one();
        let first = first.await.unwrap();
        if first_fails {
            assert!(first.unwrap_err().to_string().contains("the disk is full"));
            seen(2).await;
            gated.release.notify_one();
            assert_eq!(second.await.unwrap().unwrap().run, run_id("twice"));
            let _ = resumed.await.unwrap();
        } else {
            first.unwrap();
            let taken = second.await.unwrap().unwrap_err();
            assert_eq!(code(&taken), "conflict");
            assert_eq!(taken.data_member("reason"), Some(&json!("run_exists")));
            assert_eq!(gated.entered.load(Ordering::SeqCst), 1);
        }
        let result = ended(&engine, &run_id("twice")).await;
        assert_eq!(result.status, RunStatus::Completed, "{result:?}");
        harness.check.assert_clean();
    }
}

/// A run is in the store a moment before it is active in the engine that starts it. A host
/// operation or a recovery that comes in that moment waits for the start: the lease it would take
/// is this engine's own, so nothing else keeps it from making the run active a second time.
#[tokio::test]
async fn a_run_being_started_is_not_recovered_by_its_own_engine() {
    let harness = Harness::new();
    let (store, switches) = Switched::new(harness.store.clone());
    let engine = Arc::new(
        harness
            .builder()
            .store(store as Arc<dyn Store>)
            .controller("c", controller(FnController::new(finish_at_once)))
            .build()
            .unwrap(),
    );
    let held = Arc::new(Held::default());
    *switches.created.lock().unwrap() = Some(held.clone());
    let starting = tokio::spawn({
        let engine = engine.clone();
        async move {
            let params = start_params("early", json!({}), None, minimal());
            engine.start(params).await
        }
    });
    held.reached.notified().await;
    let run = run_id("early");
    let resuming = tokio::spawn({
        let (engine, run) = (engine.clone(), run.clone());
        async move { engine.resume(&run).await }
    });
    let recovering = tokio::spawn({
        let engine = engine.clone();
        async move { engine.recover_all().await }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(all_events(&engine, &run).await.len(), 1);
    held.go.notify_one();
    starting.await.unwrap().unwrap();
    resuming.await.unwrap().unwrap();
    recovering.await.unwrap().unwrap();
    assert_eq!(ended(&engine, &run).await.status, RunStatus::Completed);
    let log = types(&all_events(&engine, &run).await);
    assert!(!log.contains(&"run.resumed".to_owned()), "{log:?}");
    harness.check.assert_clean();
}

// ---------------------------------------------------------------------------------------------
// Recovery that races with a cancel

fn tool_then_finish(call: DecideCall) -> Result<Decision, ErrorObject> {
    let next = match &call.event {
        ControllerEvent::Start => json!({"type": "tool", "name": "t", "args": {"x": 1}}),
        _ => json!({"type": "finish", "output": "done"}),
    };
    Ok(Decision::new(Map::new(), action(next)))
}

/// Another process cancels a stored run between recovery's first read and its lease. The run is
/// not made active, and nothing follows `run.cancelled` (section 8.13); the reducer itself
/// refuses `run.resumed` for an ended run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancel_while_the_run_is_being_recovered_stays_the_last_event() {
    let harness = Harness::new();
    let t = || tool(ScriptedTool::new("t", vec![], true).then(ToolOutput::new(json!(1))));
    let a = harness
        .builder()
        .controller("c", controller(FnController::new(tool_then_finish)))
        .tool(t())
        .build()
        .unwrap();
    let config = config(
        json!({"version": 1, "controller": {"kind": "builtin", "name": "c"}, "tools": ["t"], "policy": {"default": "defer"}}),
    );
    let run = a
        .start(start_params("recover-cancelled", json!({}), None, config))
        .await
        .unwrap()
        .run;
    assert_eq!(settle(&a, &run).await.status, RunStatus::AwaitingApproval);
    a.shutdown().await;

    let (store, switches) = Switched::new(harness.store.clone());
    switches.cancel_on_acquire.store(true, Ordering::SeqCst);
    let b = harness
        .builder()
        .store(store)
        .controller("c", controller(FnController::new(tool_then_finish)))
        .tool(t())
        .build()
        .unwrap();
    let resumed = b.resume(&run).await.unwrap();
    assert_eq!(resumed.status, RunStatus::Cancelled);
    let events = all_events(&b, &run).await;
    assert_eq!(
        events.last().unwrap()["type"],
        "run.cancelled",
        "{:?}",
        types(&events)
    );
    assert_eq!(count(&events, "run.resumed"), 0);
    assert!(
        harness
            .store
            .load(&run)
            .await
            .unwrap()
            .unwrap()
            .lease
            .is_none(),
        "the lease taken for the recovery is released"
    );

    let stored = harness.store.load(&run).await.unwrap().unwrap();
    let record: RunRecord = serde_json::from_value(stored.record).unwrap();
    let refused = reducer::reduce(&record, Input::Resumed, 0).unwrap_err();
    assert_eq!(refused.code, ErrorCode::Internal);
}

// ---------------------------------------------------------------------------------------------
// Conflicts reported to hosts

/// A host operation that keeps losing the compare-and-swap against another process is reported
/// with a `conflict` reason the specification defines (`run_owned`), never another one.
#[tokio::test]
async fn a_host_operation_that_keeps_losing_the_race_reports_run_owned() {
    let harness = Harness::new();
    let (store, switches) = Switched::new(harness.store.clone());
    let signals = CapabilitySet::base().with(Capability::Signal);
    let make = || {
        harness
            .builder()
            .store(store.clone())
            .controller(
                "c",
                controller(FnController::new(tool_then_finish).with_capabilities(signals)),
            )
            .tool(tool(
                ScriptedTool::new("t", vec![], true).then(ToolOutput::new(json!(1))),
            ))
            .build()
            .unwrap()
    };
    let engine = make();
    let config = config(
        json!({"version": 1, "controller": {"kind": "builtin", "name": "c"}, "tools": ["t"], "policy": {"default": "defer"}}),
    );
    let run = engine
        .start(start_params("losing", json!({}), None, config))
        .await
        .unwrap()
        .run;
    assert_eq!(
        settle(&engine, &run).await.status,
        RunStatus::AwaitingApproval
    );
    let pending = engine.pending(&run).await.unwrap();
    let PendingRequest::Approval(approval) = &pending[0] else {
        panic!("an approval")
    };

    switches.conflicting.store(true, Ordering::SeqCst);
    let allowed = engine
        .resolve(
            &run,
            &approval.id,
            ResolveResponse::Approval(ApprovalResponse::allow()),
        )
        .await
        .unwrap_err();
    let signalled = make().signal(&run, json!("hello")).await.unwrap_err();
    let cancelled = make().cancel(&run, None).await.unwrap_err();
    for error in [allowed, signalled, cancelled] {
        assert_eq!(code(&error), "conflict", "{error}");
        assert_eq!(
            error.data_member("reason"),
            Some(&json!("run_owned")),
            "{error}"
        );
    }
    switches.conflicting.store(false, Ordering::SeqCst);
    let later = make();
    later
        .resolve(
            &run,
            &approval.id,
            ResolveResponse::Approval(ApprovalResponse::allow()),
        )
        .await
        .unwrap();
    assert_eq!(ended(&later, &run).await.status, RunStatus::Completed);
}

// ---------------------------------------------------------------------------------------------
// What waiting readers cost

/// A reader that waits on a run that waits for the host reads only the run's head (version and
/// status), never the whole record, and looks less often while nothing changes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn waiting_readers_read_only_the_head_and_back_off() {
    let harness = Harness::new();
    let (store, switches) = Switched::new(harness.store.clone());
    let engine = harness
        .builder()
        .store(store)
        .controller("c", controller(FnController::new(tool_then_finish)))
        .tool(tool(
            ScriptedTool::new("t", vec![], true).then(ToolOutput::new(json!(1))),
        ))
        .build()
        .unwrap();
    let config = config(
        json!({"version": 1, "controller": {"kind": "builtin", "name": "c"}, "tools": ["t"], "policy": {"default": "defer"}}),
    );
    let run = engine
        .start(start_params("waiting", json!({}), None, config))
        .await
        .unwrap()
        .run;
    let waiting = settle(&engine, &run).await;
    assert_eq!(waiting.status, RunStatus::AwaitingApproval);
    let last = all_events(&engine, &run).await.len() as u64;

    let (loads, heads) = (
        switches.loads.load(Ordering::SeqCst),
        switches.heads.load(Ordering::SeqCst),
    );
    let page = engine.events(&run, last, None, Some(1_000)).await.unwrap();
    assert!(page.events.is_empty());
    let loads = switches.loads.load(Ordering::SeqCst) - loads;
    let heads = switches.heads.load(Ordering::SeqCst) - heads;
    assert_eq!(loads, 0, "no record was read while waiting");
    // Every 20 ms for a second would be about 50 looks; backing off to 250 ms makes it about 10.
    assert!(heads <= 20, "{heads} looks at the head in one second");
}

/// A read of a run in a final state is answered at once, whatever its `wait_ms`: no event can
/// follow the last one (section 8.4).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reads_of_a_final_run_do_not_wait() {
    let harness = Harness::new();
    let engine = harness
        .builder()
        .controller("c", controller(FnController::new(tool_then_finish)))
        .tool(tool(
            ScriptedTool::new("t", vec![], true).then(ToolOutput::new(json!(1))),
        ))
        .build()
        .unwrap();
    let config = config(
        json!({"version": 1, "controller": {"kind": "builtin", "name": "c"}, "tools": ["t"], "policy": {"default": "allow"}}),
    );
    let run = engine
        .start(start_params("final-read", json!({}), None, config))
        .await
        .unwrap()
        .run;
    let finished = settle(&engine, &run).await;
    assert_eq!(finished.status, RunStatus::Completed);
    let last = all_events(&engine, &run).await.len() as u64;

    let started = std::time::Instant::now();
    let page = engine.events(&run, last, None, Some(30_000)).await.unwrap();
    assert!(page.events.is_empty() && page.done && page.next == last);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the read waited {:?}",
        started.elapsed()
    );
}

/// A renewal that waits for the run's lock while a commit ends the run, or makes it wait for the
/// host, does not take the lease that commit gave up: a final run would keep a lease for ever,
/// and no other engine could resume a waiting run until it expired. Found on Windows, where the
/// two met by chance. Revert check: without the look at the run's status under the lock, both
/// runs hold a lease.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_renewal_does_not_take_back_a_lease_that_was_given_up() {
    for (name, next, status) in [
        (
            "finishes",
            json!({"type": "finish", "output": 1}),
            RunStatus::Completed,
        ),
        (
            "asks",
            json!({"type": "input", "prompt": "?"}),
            RunStatus::AwaitingInput,
        ),
    ] {
        let harness = Harness::new();
        let (store, switches) = Switched::new(harness.store.clone());
        let held = Arc::new(Held::default());
        *switches.held.lock().unwrap() = Some(held.clone());
        let engine = harness
            .builder()
            .store(store)
            .lease_ms(3_000)
            .controller(
                "c",
                controller(
                    FnController::new(move |_call: DecideCall| {
                        Ok(Decision::new(Map::new(), action(next.clone())))
                    })
                    .with_capabilities(CapabilitySet::base().with(Capability::Input)),
                ),
            )
            .build()
            .unwrap();
        let config = config(json!({"version": 1, "controller": {"kind": "builtin", "name": "c"}}));
        let run = engine
            .start(start_params(name, json!({}), None, config))
            .await
            .unwrap()
            .run;
        // The commit holds the run's lock. A third of the lease passes: the timer wakes, decides
        // to renew and waits for the lock.
        held.reached.notified().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        harness.clock.advance(1_000);
        tokio::time::sleep(Duration::from_millis(50)).await;
        held.go.notify_one();
        assert_eq!(settle(&engine, &run).await.status, status, "{name}");
        tokio::time::sleep(Duration::from_millis(50)).await;
        let head = harness.store.head(&run).await.unwrap().unwrap();
        assert_eq!(head.lease, None, "{name}");
        engine.shutdown().await;
        harness.check.assert_clean();
    }
}
