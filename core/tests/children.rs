//! Child runs as the engine drives them (revision 1.4; specification sections 10.8 and 10.11):
//! admission under the parent's slots, the supervisor that activates admitted children and
//! records their ends, the children nobody drives, the cancellation cascade and its two
//! fallbacks (the parent watch and the recovery check), retention of a whole tree, stores that
//! misbehave, and the memory twin of the plan's exit test: two children produce checked
//! patches, and overlapping edits are resolved by the controller.

mod support;

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use reins_core::controller::{DecideCall, Decision, FnController};
use reins_core::diff::Files;
use reins_core::engine::{ChildSettings, Engine, EngineBuilder, ResultLimits};
use reins_core::store::{
    ArtifactRecord, Commit, EffectRecord, FinalRuns, MemoryStore, Reclaimed, RunHead, Store,
    StoreError, StoredRun,
};
use reins_core::testing::{revision_of_files, Fault, FaultyStore};
use reins_core::tool::{FnTool, PatchRef, ToolOutput};
use reins_core::workspace::{MemoryWorkspaces, OpenWorkspace, Workspace, WorkspaceProvider};
use reins_protocol::capability::CapabilitySet;
use reins_protocol::common::{DiffRef, EffectClass, RunStatus, WorkspaceSpec};
use reins_protocol::config::RunConfig;
use reins_protocol::controller::{Action, ControllerEvent};
use reins_protocol::host::{
    ApprovalResponse, InputResponse, PendingRequest, ResolveResponse, ResultResult,
};
use reins_protocol::ident::{EffectId, RunId};
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::{json, Map, Value};
use support::*;

/// Polls of 5 ms before a test gives up waiting.
const PATIENCE: usize = 4_000;

fn action(value: Value) -> Action {
    serde_json::from_value(value).unwrap()
}

fn spawn(children: Value) -> Value {
    json!({"type": "spawn", "children": children})
}

fn join() -> Value {
    json!({"type": "join"})
}

fn finish() -> Value {
    json!({"type": "finish"})
}

/// The ID of the child `key` its parent spawned at `revision`.
fn child(parent: &str, revision: u64, key: &str) -> RunId {
    run_id(&format!("{parent}/{revision}/{key}"))
}

/// The reason a child's cancel gives when its parent ended.
fn parent_ended(parent: &str) -> String {
    format!("the parent run {parent} ended")
}

// ---------------------------------------------------------------------------------------------
// Controllers

/// A controller that proposes `actions` in order and records every event after `start` in
/// `state.events`; a `finish` without output outputs them, and running out of actions fails.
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

/// One decision for each event: `decide(event)` gives the action.
fn reacting(decide: impl Fn(&DecideCall) -> Value + Send + Sync + 'static) -> FnController {
    FnController::new(move |call: DecideCall| -> Result<Decision, ErrorObject> {
        Ok(Decision::new(Map::new(), action(decide(&call))))
    })
    .with_capabilities(CapabilitySet::all())
}

fn unexpected(event: &ControllerEvent) -> Value {
    json!({"type": "fail", "error": {"code": "blocked", "message": format!("unexpected {}", serde_json::to_value(event).unwrap())}})
}

/// Asks the host for an input and finishes with the answer.
fn asker() -> FnController {
    reacting(|call| match &call.event {
        ControllerEvent::Start => json!({"type": "input", "prompt": "?"}),
        ControllerEvent::Input { result: Ok(value) } => json!({"type": "finish", "output": value}),
        other => unexpected(other),
    })
}

/// Finishes at once with `{"echo": input}`.
fn echo() -> FnController {
    reacting(|call| json!({"type": "finish", "output": {"echo": call.input}}))
}

/// Finishes at once with the inputs of the signals delivered with its first decision.
fn signals() -> FnController {
    reacting(|call| {
        let inputs: Vec<Value> = call
            .signals
            .iter()
            .flatten()
            .map(|signal| signal.input.clone())
            .collect();
        json!({"type": "finish", "output": inputs})
    })
}

/// Calls `block`, which returns only when the call is cancelled.
fn blocker() -> FnController {
    reacting(|call| match &call.event {
        ControllerEvent::Start => json!({"type": "tool", "name": "block", "args": {}}),
        other => unexpected(other),
    })
}

/// Calls `ask`, which the policy defers, to write `y.txt`; finishes when it ran.
fn approver() -> FnController {
    reacting(|call| match &call.event {
        ControllerEvent::Start => {
            json!({"type": "tool", "name": "ask", "args": {"path": "y.txt", "content": "y\n"}})
        }
        ControllerEvent::Tool { result: Ok(_), .. } => {
            json!({"type": "finish", "output": "written"})
        }
        other => unexpected(other),
    })
}

/// Writes `input.content` to `input.path`, runs `check` and finishes with what it wrote: a
/// child whose patch is checked (its finish passes the gate it inherits).
fn editor() -> FnController {
    reacting(|call| match &call.event {
        ControllerEvent::Start => json!({"type": "tool", "name": "write", "args": call.input}),
        ControllerEvent::Tool {
            name,
            result: Ok(_),
        } if name.as_str() == "write" => {
            json!({"type": "tool", "name": "check", "args": {}})
        }
        ControllerEvent::Tool {
            name,
            result: Ok(_),
        } if name.as_str() == "check" => {
            json!({"type": "finish", "output": call.input})
        }
        other => unexpected(other),
    })
}

// ---------------------------------------------------------------------------------------------
// Tools

/// What the `block` tool saw: calls started, and calls stopped by their cancellation.
#[derive(Default)]
struct Blocks {
    started: AtomicUsize,
    stopped: AtomicUsize,
}

impl Blocks {
    async fn wait_started(&self, calls: usize) {
        for _ in 0..PATIENCE {
            if self.started.load(Ordering::SeqCst) >= calls {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("block was not called {calls} times");
    }

    async fn wait_stopped(&self, calls: usize) {
        for _ in 0..PATIENCE {
            if self.stopped.load(Ordering::SeqCst) >= calls {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("block was not stopped {calls} times");
    }
}

/// A tool that returns only when its call is cancelled.
fn block_tool(blocks: Arc<Blocks>) -> FnTool {
    let declaration = spec(json!({
        "name": "block", "description": "Waits until it is cancelled.",
        "input_schema": {"type": "object"}, "effects": ["fs.read"], "idempotent": true
    }));
    FnTool::new(declaration, move |_call, _progress, cancel| {
        let blocks = blocks.clone();
        async move {
            blocks.started.fetch_add(1, Ordering::SeqCst);
            cancel.cancelled().await;
            blocks.stopped.fetch_add(1, Ordering::SeqCst);
            Err(ErrorObject::new(
                ErrorCode::Cancelled,
                "the call was cancelled",
            ))
        }
    })
}

/// `name` sets `args.path` to `args.content`.
fn write_tool(name: &str) -> FnTool {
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

/// `check` reports the evidence `tests`, passed, at the workspace's revision.
fn check_tool() -> FnTool {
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

/// `take` applies a child's diff to this run's workspace, given the `DiffRef` of its join
/// result in `args.diff`, as `workspace.apply_patch` with `diff_ref` does: the content of each
/// file it lists is read at its base revision and at its revision (memory revisions are shared
/// across runs), and the patch is applied only where this workspace still holds the base
/// content. Otherwise `stale_revision` names the files that changed.
fn take_tool() -> FnTool {
    let declaration = spec(json!({
        "name": "take", "description": "Applies a child's diff.",
        "input_schema": {"type": "object", "properties": {"diff": {"type": "object"}}, "required": ["diff"]},
        "effects": ["fs.read", "fs.write"], "idempotent": false
    }));
    FnTool::new(declaration, |call, _progress, _cancel| async move {
        let workspace = call.workspace.clone().unwrap();
        let diff: DiffRef = serde_json::from_value(call.args["diff"].clone())
            .map_err(|error| ErrorObject::new(ErrorCode::ValidationFailed, error.to_string()))?;
        let (mut before, mut after, mut expected) = (Files::new(), Files::new(), BTreeMap::new());
        for change in diff.files.iter().flatten() {
            let path = change.path.clone();
            let base = workspace
                .read_at(&diff.base_revision, &path, 1 << 20)
                .await?;
            let next = workspace.read_at(&diff.revision, &path, 1 << 20).await?;
            expected.insert(
                path.clone(),
                base.as_ref()
                    .map(|(bytes, _)| reins_core::hash::digest(bytes)),
            );
            if let Some((bytes, _)) = base {
                before.insert(path.clone(), bytes);
            }
            if let Some((bytes, _)) = next {
                after.insert(path, bytes);
            }
        }
        let (text, _) = reins_core::diff::diff_files(&before, &after)
            .map_err(|reason| ErrorObject::new(ErrorCode::ToolFailed, reason))?;
        let revision = workspace.apply_diff(&text, &expected).await?;
        Ok(ToolOutput::new(json!({"revision": revision})))
    })
}

/// The diff of a joined child that `args.diff_ref` names (`{"run", "ref"}`).
fn patch_ref_of(args: &Map<String, Value>) -> Option<PatchRef> {
    let reference = args.get("diff_ref")?;
    Some(PatchRef::new(
        reference["run"].as_str()?.parse().ok()?,
        reference["ref"].as_str()?.parse().ok()?,
    ))
}

/// `apply` applies the diff of a joined child that `args.diff_ref` names, as
/// `workspace.apply_patch` with `diff_ref` does (C11): the engine resolves the reference before
/// the policy is asked and gives the tool the diff in `call.patch`, bound to the digests in
/// `call.base_hashes`.
fn apply_tool() -> FnTool {
    let declaration = spec(json!({
        "name": "apply", "description": "Applies the diff of a joined child.",
        "input_schema": {"type": "object", "properties": {"diff_ref": {"type": "object"}}, "required": ["diff_ref"]},
        "effects": ["fs.read", "fs.write"], "idempotent": false
    }));
    FnTool::new(declaration, |call, _progress, _cancel| async move {
        let workspace = call.workspace.clone().unwrap();
        let (Some(text), Some(expected)) = (call.patch.clone(), call.base_hashes.clone()) else {
            return Err(ErrorObject::new(
                ErrorCode::ToolFailed,
                "the engine gave no diff, or no digests",
            ));
        };
        let revision = workspace.apply_diff(&text, &expected).await?;
        Ok(ToolOutput::new(json!({"revision": revision})))
    })
    .with_patch_ref(patch_ref_of)
}

/// `await_end` returns once its run's record shows its first child as ended: a tool that is
/// still running when the parent records the end of a child (W3).
fn await_end_tool(store: MemoryStore) -> FnTool {
    let declaration = spec(json!({
        "name": "await_end", "description": "Waits for the end of the first child.",
        "input_schema": {"type": "object"}, "effects": ["fs.read"], "idempotent": true
    }));
    FnTool::new(declaration, move |call, _progress, _cancel| {
        let store = store.clone();
        async move {
            for _ in 0..PATIENCE {
                let record = store.load(&call.run).await.unwrap().unwrap().record;
                if record["children"][0]["state"] == "ended" {
                    return Ok(ToolOutput::new(json!({"seen": true})));
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            Err(ErrorObject::new(
                ErrorCode::ToolFailed,
                "the end of the child was not recorded",
            ))
        }
    })
}

// ---------------------------------------------------------------------------------------------
// Engines and runs

fn builder(harness: &Harness, actions: Vec<Value>) -> EngineBuilder {
    blocking_builder(harness, actions, Arc::default())
}

fn blocking_builder(harness: &Harness, actions: Vec<Value>, blocks: Arc<Blocks>) -> EngineBuilder {
    let middle = sequence(vec![
        spawn(json!([{"key": "g", "controller": "asker", "input": 0}])),
        join(),
        finish(),
    ]);
    harness
        .builder()
        .watch_ms(5)
        .controller("planner", controller(sequence(actions)))
        .controller("middle", controller(middle))
        .controller("asker", controller(asker()))
        .controller("echo", controller(echo()))
        .controller("signals", controller(signals()))
        .controller("blocker", controller(blocker()))
        .controller("approver", controller(approver()))
        .controller("editor", controller(editor()))
        .controller("exit", controller(exit_parent()))
        .controller("applier", controller(applier()))
        .tool(tool(block_tool(blocks)))
        .tool(tool(write_tool("ask")))
        .tool(tool(write_tool("write")))
        .tool(tool(check_tool()))
        .tool(tool(take_tool()))
        .tool(tool(apply_tool()))
        .tool(tool(await_end_tool(harness.store.clone())))
}

/// An engine that only reads and changes stored runs, over `store`.
fn bare(harness: &Harness, store: Arc<dyn Store>) -> Engine {
    harness.builder().watch_ms(5).store(store).build().unwrap()
}

/// The configuration of a parent: the `planner` controller, every tool of the tests, `ask`
/// deferred to the host, `extra` merged in.
fn tree_config(extra: Value) -> RunConfig {
    let mut value = json!({
        "version": 1, "controller": {"kind": "builtin", "name": "planner"},
        "tools": ["block", "ask", "write", "check", "take", "apply", "await_end"],
        "policy": {"default": "allow", "rules": [{"tool": "ask", "decision": "defer"}]},
        "grants": ["fs.read", "fs.write"], "budget": {"max_steps": 100}
    });
    for (key, member) in extra.as_object().unwrap() {
        value[key] = member.clone();
    }
    config(value)
}

fn workspace(files: &[(&str, &str)]) -> WorkspaceSpec {
    MemoryWorkspaces::spec(files, vec![EffectClass::FsRead, EffectClass::FsWrite])
}

async fn start(engine: &Engine, run: &str, config: RunConfig) -> RunId {
    engine
        .start(start_params(
            run,
            json!({}),
            Some(workspace(&[("x.txt", "x\n")])),
            config,
        ))
        .await
        .unwrap()
        .run
}

/// Wait until `run` has `status`.
async fn wait_for_status(engine: &Engine, run: &RunId, status: RunStatus) -> ResultResult {
    for _ in 0..PATIENCE {
        if let Ok(result) = engine.result(run, None).await {
            if result.status == status {
                return result;
            }
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("{run} never reached {status:?}");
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

/// The types of a run's events.
async fn log(engine: &Engine, run: &RunId) -> Vec<String> {
    types(&all_events(engine, run).await)
}

/// Wait until the parent's log has `count` events of type `kind`.
async fn wait_for_count(engine: &Engine, run: &RunId, kind: &str, count: usize) -> Vec<Value> {
    for _ in 0..PATIENCE {
        let events = all_events(engine, run).await;
        if support::count(&events, kind) >= count {
            return events;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("{run} never had {count} {kind}");
}

async fn head(store: &dyn Store, run: &RunId) -> RunHead {
    store.head(run).await.unwrap().expect("the run exists")
}

async fn record(store: &dyn Store, run: &RunId) -> Value {
    store.load(run).await.unwrap().unwrap().record
}

/// The states of a parent's children, in spawn order.
async fn states(store: &dyn Store, parent: &RunId) -> Vec<String> {
    record(store, parent).await["children"]
        .as_array()
        .unwrap()
        .iter()
        .map(|child| child["state"].as_str().unwrap().to_owned())
        .collect()
}

/// The reason of a run's final `run.cancelled`.
async fn cancelled_because(engine: &Engine, run: &RunId) -> String {
    let result = ended(engine, run).await;
    assert_eq!(result.status, RunStatus::Cancelled, "{run}: {result:?}");
    let events = all_events(engine, run).await;
    let last = events.last().unwrap();
    assert_eq!(last["type"], "run.cancelled", "{run}");
    last["reason"].as_str().unwrap_or_default().to_owned()
}

/// The events the sequence controller received, from a run's output.
fn received(result: &ResultResult) -> Vec<Value> {
    result
        .output
        .as_ref()
        .and_then(Value::as_array)
        .cloned()
        .expect("the output lists the events")
}

/// An engine over a store that fails at its first write after writing it: a process that
/// stopped right after it committed, before anything that follows the commit.
fn crashing(harness: &Harness) -> Engine {
    let store = FaultyStore::new(Arc::new(harness.store.clone()), 1, Fault::Crash);
    bare(harness, Arc::new(store))
}

// ---------------------------------------------------------------------------------------------
// A store that misbehaves on purpose

/// A memory store that can hide runs (their head and record are not found), fail some head
/// reads of child runs with `Unavailable`, count the watched children that are driven (their
/// log has more than `run.started`) and not ended, after every write: the most at once, hold the
/// creation of one run at a gate, and list the runs it loaded.
struct Probe {
    inner: MemoryStore,
    hidden: Mutex<HashSet<RunId>>,
    flaky: AtomicUsize,
    watched: Mutex<Vec<RunId>>,
    most: AtomicUsize,
    writes: tokio::sync::Mutex<()>,
    gate: Mutex<Option<Gate>>,
    loaded: Mutex<Vec<RunId>>,
}

/// The creation of `run` waits at the gate: `reached` is notified when it arrives, and it goes
/// on once `open` has a permit.
#[derive(Clone)]
struct Gate {
    run: RunId,
    reached: Arc<tokio::sync::Notify>,
    open: Arc<tokio::sync::Semaphore>,
}

impl Probe {
    fn new(inner: MemoryStore) -> Arc<Self> {
        Arc::new(Self {
            inner,
            hidden: Mutex::default(),
            flaky: AtomicUsize::new(0),
            watched: Mutex::default(),
            most: AtomicUsize::new(0),
            writes: tokio::sync::Mutex::new(()),
            gate: Mutex::default(),
            loaded: Mutex::default(),
        })
    }

    /// Hold the creation of `run` at a gate.
    fn gate(&self, run: &RunId) -> Gate {
        let gate = Gate {
            run: run.clone(),
            reached: Arc::default(),
            open: Arc::new(tokio::sync::Semaphore::new(0)),
        };
        *self.gate.lock().unwrap() = Some(gate.clone());
        gate
    }

    /// Whether `run` was loaded.
    fn was_loaded(&self, run: &RunId) -> bool {
        self.loaded.lock().unwrap().contains(run)
    }

    fn hide(&self, run: &RunId) {
        self.hidden.lock().unwrap().insert(run.clone());
    }

    fn hidden(&self, run: &RunId) -> bool {
        self.hidden.lock().unwrap().contains(run)
    }

    fn watch(&self, runs: Vec<RunId>) {
        *self.watched.lock().unwrap() = runs;
    }

    /// Count after a write; writes are serialized, so the count sees one state of the store.
    async fn count(&self) {
        let watched = self.watched.lock().unwrap().clone();
        let mut driven = 0;
        for run in &watched {
            let events = self.inner.events(run, 0, 2).await.unwrap_or_default();
            let ended = self
                .inner
                .head(run)
                .await
                .ok()
                .flatten()
                .is_some_and(|head| head.status.is_some_and(RunStatus::is_final));
            if events.len() > 1 && !ended {
                driven += 1;
            }
        }
        self.most.fetch_max(driven, Ordering::SeqCst);
    }
}

#[async_trait]
impl Store for Probe {
    async fn create(&self, commit: Commit) -> Result<u64, StoreError> {
        let gate = self.gate.lock().unwrap().clone();
        if let Some(gate) = gate.filter(|gate| gate.run == commit.run) {
            gate.reached.notify_one();
            gate.open.acquire().await.unwrap().forget();
        }
        let _serial = self.writes.lock().await;
        let created = self.inner.create(commit).await;
        self.count().await;
        created
    }
    async fn load(&self, run: &RunId) -> Result<Option<StoredRun>, StoreError> {
        self.loaded.lock().unwrap().push(run.clone());
        if self.hidden(run) {
            return Ok(None);
        }
        self.inner.load(run).await
    }
    async fn head(&self, run: &RunId) -> Result<Option<RunHead>, StoreError> {
        if self.hidden(run) {
            return Ok(None);
        }
        let child = run.as_str().contains('/');
        // Newer toolchains call it `try_update`, which the minimum version does not have.
        #[allow(deprecated)]
        let flaky = child
            && self
                .flaky
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                    left.checked_sub(1)
                })
                .is_ok();
        if flaky {
            return Err(StoreError::Unavailable("the store did not answer".into()));
        }
        self.inner.head(run).await
    }
    async fn commit(&self, commit: Commit) -> Result<u64, StoreError> {
        let _serial = self.writes.lock().await;
        let committed = self.inner.commit(commit).await;
        self.count().await;
        committed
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
    async fn delete_run(&self, run: &RunId) -> Result<(), StoreError> {
        self.inner.delete_run(run).await
    }
    async fn reclaim(&self, pages: u32) -> Result<Reclaimed, StoreError> {
        self.inner.reclaim(pages).await
    }
}

// ---------------------------------------------------------------------------------------------
// Admission and the supervisor (C7)

#[tokio::test]
async fn more_children_than_slots() {
    let harness = Harness::new();
    let keys = ["k0", "k1", "k2", "k3", "k4", "k5"];
    let specs: Vec<Value> = keys
        .iter()
        .enumerate()
        .map(|(index, key)| json!({"key": key, "controller": "asker", "input": index}))
        .collect();
    let runs: Vec<RunId> = keys.iter().map(|key| child("wide", 0, key)).collect();
    let probe = Probe::new(harness.store.clone());
    probe.watch(runs.clone());
    let engine = builder(&harness, vec![spawn(json!(specs)), join(), finish()])
        .store(probe.clone() as Arc<dyn Store>)
        .build()
        .unwrap();
    let parent = start(
        &engine,
        "wide",
        tree_config(json!({"budget": {"max_steps": 100, "max_concurrency": 2}})),
    )
    .await;
    // The spawn announces all six children at once.
    let events = wait_for_count(&engine, &parent, "child.started", 6).await;
    assert_eq!(
        types(&events)[..8],
        [
            "run.started",
            "step.decided",
            "child.started",
            "child.started",
            "child.started",
            "child.started",
            "child.started",
            "child.started"
        ]
    );
    // Children are driven in spec order, two at a time: each answer admits exactly the next.
    for (index, run) in runs.iter().enumerate() {
        wait_for_status(&engine, run, RunStatus::AwaitingInput).await;
        for later in runs.iter().skip(index + 2) {
            assert_eq!(log(&engine, later).await, ["run.started"], "{later}");
            assert!(head(probe.as_ref(), later).await.lease.is_none(), "{later}");
        }
        answer(&engine, run, json!(index)).await;
    }
    let result = ended(&engine, &parent).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    let joined = &received(&result)[1]["value"]["children"];
    for (index, key) in keys.iter().enumerate() {
        assert_eq!(joined[index]["key"], *key);
        assert_eq!(joined[index]["status"], "completed");
        assert_eq!(joined[index]["output"], json!(index));
    }
    for run in &runs {
        // A first activation is not a recovery.
        assert_eq!(
            log(&engine, run).await,
            [
                "run.started",
                "step.decided",
                "input.requested",
                "run.status",
                "input.resolved",
                "run.status",
                "step.decided",
                "run.completed"
            ]
        );
    }
    assert_eq!(probe.most.load(Ordering::SeqCst), 2);
    assert_eq!(
        count(&all_events(&engine, &parent).await, "child.finished"),
        6
    );
    harness.check.assert_clean();
}

#[tokio::test]
async fn the_concurrency_setting_bounds_the_slots() {
    let harness = Harness::new();
    let engine = builder(
        &harness,
        vec![
            spawn(json!([
                {"key": "a", "controller": "asker", "input": 0},
                {"key": "b", "controller": "asker", "input": 1}
            ])),
            join(),
            finish(),
        ],
    )
    .children(ChildSettings::default().with_concurrency(1))
    .build()
    .unwrap();
    let parent = start(
        &engine,
        "narrow",
        tree_config(json!({"budget": {"max_steps": 100, "max_concurrency": 3}})),
    )
    .await;
    let (a, b) = (child("narrow", 0, "a"), child("narrow", 0, "b"));
    wait_for_status(&engine, &a, RunStatus::AwaitingInput).await;
    assert_eq!(log(&engine, &b).await, ["run.started"]);
    assert_eq!(
        states(&harness.store, &parent).await,
        ["admitted", "waiting"]
    );
    answer(&engine, &a, json!("first")).await;
    answer(&engine, &b, json!("second")).await;
    let result = ended(&engine, &parent).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    harness.check.assert_clean();
}

#[tokio::test]
async fn a_waiting_child_is_never_driven_by_another_engine() {
    let harness = Harness::new();
    let engine = builder(
        &harness,
        vec![
            spawn(json!([
                {"key": "a", "controller": "asker", "input": 0},
                {"key": "b", "controller": "asker", "input": 1}
            ])),
            join(),
            finish(),
        ],
    )
    .build()
    .unwrap();
    let parent = start(
        &engine,
        "solo",
        tree_config(json!({"budget": {"max_steps": 100, "max_concurrency": 1}})),
    )
    .await;
    let (a, b) = (child("solo", 0, "a"), child("solo", 0, "b"));
    wait_for_status(&engine, &a, RunStatus::AwaitingInput).await;
    // Another engine recovers what it can: never the child that waits for a slot.
    let other = builder(&harness, Vec::new()).build().unwrap();
    let recovered = other.recover_all().await.unwrap();
    assert!(!recovered.contains(&b), "{recovered:?}");
    assert!(!recovered.contains(&parent), "{recovered:?}");
    // `resume` of a waiting child changes nothing, in either engine.
    for host in [&engine, &other] {
        let snapshot = host.resume(&b).await.unwrap();
        assert_eq!(snapshot.status, RunStatus::Running);
        assert_eq!(snapshot.seq, 1);
    }
    // It never decided, so it has no request to resolve.
    let error = other
        .resolve(
            &b,
            &"req_1".parse().unwrap(),
            ResolveResponse::Input(InputResponse::new(json!(1))),
        )
        .await
        .unwrap_err();
    assert_eq!(code(&error), "not_found");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(log(&engine, &b).await, ["run.started"]);
    assert!(head(&harness.store, &b).await.lease.is_none());
    // The other engine answers `a` (it may have recovered it); `b` is admitted and driven then.
    answer(&other, &a, json!("first")).await;
    answer(&engine, &b, json!("second")).await;
    let result = ended(&engine, &parent).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert!(!log(&engine, &b).await.contains(&"run.resumed".to_owned()));
    harness.check.assert_clean();
}

/// Counts how often the workspace of each run is opened.
struct CountedOpens {
    inner: Arc<MemoryWorkspaces>,
    opens: Mutex<BTreeMap<String, usize>>,
}

#[async_trait]
impl WorkspaceProvider for CountedOpens {
    async fn open(&self, request: OpenWorkspace) -> Result<Arc<dyn Workspace>, ErrorObject> {
        *self
            .opens
            .lock()
            .unwrap()
            .entry(request.run.to_string())
            .or_default() += 1;
        self.inner.open(request).await
    }
}

/// Reading the result of a child that waits for a slot, or cancelling it, leaves its workspace
/// alone. The workspace does not exist yet: whoever activates the child makes it, and an opening
/// for a reader would be a second one at the same moment.
#[tokio::test]
async fn nobody_but_its_driver_opens_the_workspace_of_a_waiting_child() {
    let harness = Harness::new();
    let counted = Arc::new(CountedOpens {
        inner: harness.workspaces.clone(),
        opens: Mutex::default(),
    });
    let build = |actions: Vec<Value>| {
        builder(&harness, actions)
            .workspaces(counted.clone() as Arc<dyn WorkspaceProvider>)
            .build()
            .unwrap()
    };
    let children: Vec<Value> = ["a", "b", "c"]
        .iter()
        .map(|key| json!({"key": key, "controller": "asker", "input": 0}))
        .collect();
    let engine = build(vec![spawn(json!(children)), join(), finish()]);
    let parent = start(
        &engine,
        "solo",
        tree_config(json!({"budget": {"max_steps": 100, "max_concurrency": 1}})),
    )
    .await;
    let [a, b, c] = ["a", "b", "c"].map(|key| child("solo", 0, key));
    wait_for_status(&engine, &a, RunStatus::AwaitingInput).await;
    let opens = |run: &RunId| counted.opens.lock().unwrap().get(run.as_str()).copied();
    assert_eq!(opens(&a), Some(1));

    // In its own engine and in another one.
    let other = build(Vec::new());
    for host in [&engine, &other] {
        let waiting = host.result(&b, None).await.unwrap();
        assert_eq!(waiting.status, RunStatus::Running);
        assert_eq!((waiting.diffs, waiting.evidence), (vec![], vec![]));
    }
    other.cancel(&c, None).await.unwrap();
    wait_for_status(&engine, &c, RunStatus::Cancelled).await;
    assert_eq!((opens(&b), opens(&c)), (None, None));

    answer(&engine, &a, json!("first")).await;
    answer(&engine, &b, json!("second")).await;
    let result = ended(&engine, &parent).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!((opens(&a), opens(&b), opens(&c)), (Some(1), Some(1), None));
    harness.check.assert_clean();
}

#[tokio::test]
async fn signal_to_a_waiting_child_is_delivered_at_its_first_decide() {
    let harness = Harness::new();
    let engine = builder(
        &harness,
        vec![
            spawn(json!([
                {"key": "a", "controller": "asker", "input": 0},
                {"key": "b", "controller": "signals", "input": 1}
            ])),
            join(),
            finish(),
        ],
    )
    .build()
    .unwrap();
    let parent = start(
        &engine,
        "told",
        tree_config(json!({"budget": {"max_steps": 100, "max_concurrency": 1}})),
    )
    .await;
    let (a, b) = (child("told", 0, "a"), child("told", 0, "b"));
    wait_for_status(&engine, &a, RunStatus::AwaitingInput).await;
    // The signal is queued in the stored record of the child that waits; nothing drives it.
    let accepted = engine.signal(&b, json!("hello")).await.unwrap();
    assert_eq!(accepted.seq, 2);
    assert_eq!(log(&engine, &b).await, ["run.started", "signal.accepted"]);
    assert!(head(&harness.store, &b).await.lease.is_none());
    answer(&engine, &a, json!("first")).await;
    let result = ended(&engine, &b).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(result.output, Some(json!(["hello"])));
    assert_eq!(
        log(&engine, &b).await,
        [
            "run.started",
            "signal.accepted",
            "step.decided",
            "signal.delivered",
            "run.completed"
        ]
    );
    assert_eq!(ended(&engine, &parent).await.status, RunStatus::Completed);
    harness.check.assert_clean();
}

#[tokio::test]
async fn engine_active_bounds_activation() {
    let harness = Harness::new();
    let engine = builder(
        &harness,
        vec![
            spawn(json!([
                {"key": "a", "controller": "asker", "input": 0},
                {"key": "b", "controller": "asker", "input": 1},
                {"key": "c", "controller": "asker", "input": 2}
            ])),
            join(),
            finish(),
        ],
    )
    .children(ChildSettings::default().with_engine_active(1))
    .build()
    .unwrap();
    let parent = start(
        &engine,
        "few",
        tree_config(json!({"budget": {"max_steps": 100, "max_concurrency": 3}})),
    )
    .await;
    let runs: Vec<RunId> = ["a", "b", "c"]
        .iter()
        .map(|key| child("few", 0, key))
        .collect();
    wait_for_status(&engine, &runs[0], RunStatus::AwaitingInput).await;
    // All three hold a slot; this engine drives one child at a time.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        states(&harness.store, &parent).await,
        ["admitted", "admitted", "admitted"]
    );
    for later in &runs[1..] {
        assert_eq!(log(&engine, later).await, ["run.started"], "{later}");
    }
    answer(&engine, &runs[0], json!(0)).await;
    wait_for_status(&engine, &runs[1], RunStatus::AwaitingInput).await;
    assert_eq!(log(&engine, &runs[2]).await, ["run.started"]);
    answer(&engine, &runs[1], json!(1)).await;
    answer(&engine, &runs[2], json!(2)).await;
    let result = ended(&engine, &parent).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    harness.check.assert_clean();
}

#[tokio::test]
async fn a_child_ending_here_wakes_the_parent() {
    let harness = Harness::new();
    // The timer never ticks during the test: only the notifications move the parent.
    let engine = builder(
        &harness,
        vec![
            spawn(json!([{"key": "a", "controller": "echo", "input": 1}])),
            join(),
            finish(),
        ],
    )
    .watch_ms(600_000)
    .build()
    .unwrap();
    let parent = start(&engine, "awake", tree_config(json!({}))).await;
    let result = ended(&engine, &parent).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(
        received(&result)[1]["value"]["children"][0]["output"],
        json!({"echo": 1})
    );
    harness.check.assert_clean();
}

#[tokio::test]
async fn a_child_approval_is_resolved_while_the_parent_waits() {
    let harness = Harness::new();
    let engine = builder(
        &harness,
        vec![
            spawn(json!([{"key": "asks", "controller": "approver", "input": 0}])),
            join(),
            finish(),
        ],
    )
    .build()
    .unwrap();
    let parent = start(&engine, "careful", tree_config(json!({}))).await;
    let asks = child("careful", 0, "asks");
    let waiting = wait_for_status(&engine, &asks, RunStatus::AwaitingApproval).await;
    // The parent is running and has nothing pending: the request is the child's.
    let parent_now = engine.result(&parent, None).await.unwrap();
    assert_eq!(parent_now.status, RunStatus::Running);
    assert!(parent_now.pending.is_empty());
    engine
        .resolve(
            &asks,
            waiting.pending[0].id(),
            ResolveResponse::Approval(ApprovalResponse::allow()),
        )
        .await
        .unwrap();
    let result = ended(&engine, &parent).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    let joined = &received(&result)[1]["value"]["children"][0];
    assert_eq!(joined["status"], "completed");
    assert_eq!(joined["diffs"].as_array().unwrap().len(), 1);
    assert_eq!(joined["diffs"][0]["files"][0]["path"], "y.txt");
    assert!(!log(&engine, &asks)
        .await
        .contains(&"run.resumed".to_owned()));
    harness.check.assert_clean();
}

// ---------------------------------------------------------------------------------------------
// The cancellation cascade (C8)

#[tokio::test]
async fn cancelling_a_parent_cancels_every_child() {
    let harness = Harness::new();
    let blocks = Arc::new(Blocks::default());
    let engine = blocking_builder(
        &harness,
        vec![
            spawn(json!([
                {"key": "busy", "controller": "blocker", "input": 0},
                {"key": "asks", "controller": "approver", "input": 1},
                {"key": "waits", "controller": "asker", "input": 2}
            ])),
            join(),
            finish(),
        ],
        blocks.clone(),
    )
    .build()
    .unwrap();
    let parent = start(
        &engine,
        "tall",
        tree_config(json!({"budget": {"max_steps": 100, "max_concurrency": 2}})),
    )
    .await;
    let busy = child("tall", 0, "busy");
    let asks = child("tall", 0, "asks");
    let waits = child("tall", 0, "waits");
    blocks.wait_started(1).await;
    wait_for_status(&engine, &asks, RunStatus::AwaitingApproval).await;
    assert_eq!(log(&engine, &waits).await, ["run.started"]);

    let snapshot = engine.cancel(&parent, Some("enough".into())).await.unwrap();
    assert_eq!(snapshot.status, RunStatus::Cancelled);
    for run in [&busy, &asks, &waits] {
        assert_eq!(
            cancelled_because(&engine, run).await,
            parent_ended("tall"),
            "{run}"
        );
    }
    blocks.wait_stopped(1).await;
    assert!(log(&engine, &asks)
        .await
        .contains(&"approval.invalidated".to_owned()));
    assert_eq!(log(&engine, &waits).await, ["run.started", "run.cancelled"]);
    // The parent's log ended with its cancel: no child.finished follows it, nor precedes it.
    let events = all_events(&engine, &parent).await;
    assert_eq!(events.last().unwrap()["type"], "run.cancelled");
    assert_eq!(count(&events, "child.finished"), 0);
    harness.check.assert_clean();
}

#[tokio::test]
async fn finishing_with_unjoined_children_cancels_them() {
    let harness = Harness::new();
    let engine = builder(
        &harness,
        vec![
            spawn(json!([{"key": "a", "controller": "asker", "input": 0}])),
            json!({"type": "finish", "output": "done"}),
        ],
    )
    .build()
    .unwrap();
    let parent = start(&engine, "hasty", tree_config(json!({}))).await;
    let result = ended(&engine, &parent).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(
        cancelled_because(&engine, &child("hasty", 0, "a")).await,
        parent_ended("hasty")
    );
    harness.check.assert_clean();
}

#[tokio::test]
async fn a_child_cancels_itself_when_its_parent_ended() {
    let harness = Harness::new();
    let blocks = Arc::new(Blocks::default());
    let engine = blocking_builder(
        &harness,
        vec![
            spawn(json!([{"key": "busy", "controller": "blocker", "input": 0}])),
            join(),
            finish(),
        ],
        blocks.clone(),
    )
    .build()
    .unwrap();
    let parent = start(&engine, "gone", tree_config(json!({}))).await;
    let busy = child("gone", 0, "busy");
    blocks.wait_started(1).await;
    // Another engine cancels the stored parent and stops right after its commit (C0), before
    // it cancels any child (C1).
    let other = crashing(&harness);
    assert!(other
        .cancel(&parent, Some("elsewhere".into()))
        .await
        .is_err());
    assert_eq!(
        head(&harness.store, &parent).await.status,
        Some(RunStatus::Cancelled)
    );
    // The child's own timer sees its parent ended (C2).
    assert_eq!(
        cancelled_because(&engine, &busy).await,
        parent_ended("gone")
    );
    blocks.wait_stopped(1).await;
    assert_eq!(
        count(&all_events(&engine, &parent).await, "child.finished"),
        0
    );
    harness.check.assert_clean();
}

/// A run ended in the store by another engine keeps no lease: neither the parent its dead engine
/// held when another engine cancelled it, nor the child the cascade cancelled while the dead
/// engine still held it. A final run is never executed again, so a lease left on it would stay
/// in the store for good.
#[tokio::test]
async fn a_run_ended_in_the_store_keeps_no_lease() {
    let harness = Harness::new();
    let blocks = Arc::new(Blocks::default());
    let engine = blocking_builder(
        &harness,
        vec![
            spawn(json!([{"key": "busy", "controller": "blocker", "input": 0}])),
            join(),
            finish(),
        ],
        blocks.clone(),
    )
    .build()
    .unwrap();
    let parent = start(&engine, "held", tree_config(json!({}))).await;
    let busy = child("held", 0, "busy");
    blocks.wait_started(1).await;
    // The process dies: its leases stay in the store, unexpired.
    drop(engine);
    for run in [&parent, &busy] {
        assert!(head(&harness.store, run).await.lease.is_some(), "{run}");
    }

    let other = bare(&harness, Arc::new(harness.store.clone()));
    other.cancel(&parent, Some("enough".into())).await.unwrap();
    assert_eq!(cancelled_because(&other, &busy).await, parent_ended("held"));
    for run in [&parent, &busy] {
        let head = head(&harness.store, run).await;
        assert_eq!(head.status, Some(RunStatus::Cancelled), "{run}");
        assert_eq!(head.lease, None, "{run}");
    }
    harness.check.assert_clean();
}

#[tokio::test]
async fn recovering_a_child_of_a_final_parent_cancels_it() {
    let harness = Harness::new();
    let engine = builder(
        &harness,
        vec![
            spawn(json!([
                {"key": "a", "controller": "asker", "input": 0},
                {"key": "b", "controller": "asker", "input": 1}
            ])),
            join(),
            finish(),
        ],
    )
    .build()
    .unwrap();
    let parent = start(&engine, "orphans", tree_config(json!({}))).await;
    let (a, b) = (child("orphans", 0, "a"), child("orphans", 0, "b"));
    let request = wait_for_status(&engine, &a, RunStatus::AwaitingInput)
        .await
        .pending[0]
        .id()
        .clone();
    wait_for_status(&engine, &b, RunStatus::AwaitingInput).await;
    engine.shutdown().await;
    // The parent is cancelled by an engine that stops before its cascade.
    assert!(crashing(&harness).cancel(&parent, None).await.is_err());
    // A tree is not reclaimed while one of its runs has not ended; a child never alone.
    let store = &harness.store as &dyn Store;
    assert_eq!(
        reins_core::store::descendants(store, &parent)
            .await
            .unwrap(),
        [a.clone(), b.clone()]
    );
    assert!(!reins_core::store::eligible(store, &parent).await.unwrap());

    let next = builder(&harness, Vec::new()).build().unwrap();
    // `resolve` on a child recovers it: its parent ended, so it is cancelled, and the input it
    // waited for is no longer pending.
    let error = next
        .resolve(
            &a,
            &request,
            ResolveResponse::Input(InputResponse::new(json!("late"))),
        )
        .await
        .unwrap_err();
    assert_eq!(code(&error), "request_not_pending", "{error:?}");
    assert_eq!(cancelled_because(&next, &a).await, parent_ended("orphans"));
    // `resume` of the final parent cancels the children its engine left.
    let snapshot = next.resume(&parent).await.unwrap();
    assert_eq!(snapshot.status, RunStatus::Cancelled);
    assert_eq!(cancelled_because(&next, &b).await, parent_ended("orphans"));
    assert!(reins_core::store::eligible(store, &parent).await.unwrap());
    assert!(!reins_core::store::eligible(store, &a).await.unwrap());
    harness.check.assert_clean();
}

#[tokio::test]
async fn the_cascade_reaches_grandchildren() {
    let harness = Harness::new();
    let engine = builder(
        &harness,
        vec![
            spawn(json!([{"key": "m", "controller": "middle", "input": 0}])),
            join(),
            finish(),
        ],
    )
    .build()
    .unwrap();
    let parent = start(&engine, "deep", tree_config(json!({}))).await;
    let middle = child("deep", 0, "m");
    let grandchild = child("deep/0/m", 0, "g");
    wait_for_status(&engine, &grandchild, RunStatus::AwaitingInput).await;
    engine.cancel(&parent, None).await.unwrap();
    assert_eq!(
        cancelled_because(&engine, &middle).await,
        parent_ended("deep")
    );
    assert_eq!(
        cancelled_because(&engine, &grandchild).await,
        parent_ended("deep/0/m")
    );
    // Retention takes the tree from its root, children before their parents.
    let store = &harness.store as &dyn Store;
    assert_eq!(
        reins_core::store::descendants(store, &parent)
            .await
            .unwrap(),
        [grandchild.clone(), middle.clone()]
    );
    assert!(reins_core::store::eligible(store, &parent).await.unwrap());
    assert!(!reins_core::store::eligible(store, &middle).await.unwrap());
    assert!(!reins_core::store::eligible(store, &grandchild)
        .await
        .unwrap());
    harness.check.assert_clean();
}

// ---------------------------------------------------------------------------------------------
// Stores and timing that misbehave (C9)

/// A cancel of the parent while its children are being created (between two writes W1): the
/// cascade of the cancel finds only the children that exist by then, and the ones created after
/// it are cancelled once the creation ends. No child is left running for a parent that ended.
#[tokio::test]
async fn a_cancel_while_children_are_created_reaches_every_child() {
    let harness = Harness::new();
    let probe = Probe::new(harness.store.clone());
    let keys = ["a", "b", "c"];
    let runs: Vec<RunId> = keys.iter().map(|key| child("hurried", 0, key)).collect();
    let gate = probe.gate(&runs[1]);
    let specs: Vec<Value> = keys
        .iter()
        .map(|key| json!({"key": key, "controller": "asker", "input": 0}))
        .collect();
    let engine = builder(&harness, vec![spawn(json!(specs)), join(), finish()])
        .store(probe.clone() as Arc<dyn Store>)
        .build()
        .unwrap();
    let parent = start(&engine, "hurried", tree_config(json!({}))).await;
    // `a` exists; `b` waits at the gate, `c` comes after it.
    gate.reached.notified().await;
    engine.cancel(&parent, Some("enough".into())).await.unwrap();
    assert_eq!(cancelled_because(&engine, &parent).await, "enough");
    // The cascade of the cancel cancels `a` and finds neither `b` nor `c` (it reads `c` last).
    assert_eq!(
        cancelled_because(&engine, &runs[0]).await,
        parent_ended("hurried")
    );
    for _ in 0..PATIENCE {
        if probe.was_loaded(&runs[2]) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(probe.was_loaded(&runs[2]), "the cascade looked for c");
    assert!(harness.store.load(&runs[2]).await.unwrap().is_none());
    gate.open.add_permits(1);
    // The creation goes on: `b` and `c` are created, then cancelled for their parent.
    for run in &runs[1..] {
        for _ in 0..PATIENCE {
            if harness.store.load(run).await.unwrap().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            cancelled_because(&engine, run).await,
            parent_ended("hurried"),
            "{run}"
        );
    }
    harness.check.assert_clean();
}

#[tokio::test]
async fn a_child_missing_from_the_store_is_a_failed_result() {
    let harness = Harness::new();
    let probe = Probe::new(harness.store.clone());
    let engine = builder(
        &harness,
        vec![
            spawn(json!([{"key": "a", "controller": "asker", "input": 0}])),
            join(),
            finish(),
        ],
    )
    .store(probe.clone() as Arc<dyn Store>)
    .build()
    .unwrap();
    let parent = start(&engine, "lost", tree_config(json!({}))).await;
    let a = child("lost", 0, "a");
    wait_for_status(&engine, &a, RunStatus::AwaitingInput).await;
    probe.hide(&a);
    let result = ended(&engine, &parent).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    let joined = &received(&result)[1]["value"]["children"][0];
    assert_eq!(joined["status"], "failed");
    assert_eq!(joined["error"]["code"], "internal");
    assert!(joined["error"]["message"]
        .as_str()
        .unwrap()
        .contains("missing from the store"));
    harness.check.assert_clean();
}

#[tokio::test]
async fn head_reads_that_fail_are_tried_again() {
    let harness = Harness::new();
    let probe = Probe::new(harness.store.clone());
    probe.flaky.store(40, Ordering::SeqCst);
    let engine = builder(
        &harness,
        vec![
            spawn(json!([
                {"key": "a", "controller": "echo", "input": 1},
                {"key": "b", "controller": "echo", "input": 2}
            ])),
            join(),
            finish(),
        ],
    )
    .store(probe.clone() as Arc<dyn Store>)
    .build()
    .unwrap();
    let parent = start(&engine, "shaky", tree_config(json!({}))).await;
    let result = ended(&engine, &parent).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(probe.flaky.load(Ordering::SeqCst), 0);
    let joined = &received(&result)[1]["value"]["children"];
    assert_eq!(joined[0]["output"], json!({"echo": 1}));
    assert_eq!(joined[1]["output"], json!({"echo": 2}));
    assert_eq!(
        count(&all_events(&engine, &parent).await, "child.finished"),
        2
    );
    harness.check.assert_clean();
}

#[tokio::test]
async fn a_child_ends_while_its_parent_runs_a_tool() {
    let harness = Harness::new();
    let engine = builder(
        &harness,
        vec![
            spawn(json!([{"key": "a", "controller": "echo", "input": 1}])),
            json!({"type": "tool", "name": "await_end", "args": {}}),
            join(),
            finish(),
        ],
    )
    .build()
    .unwrap();
    let parent = start(&engine, "busy", tree_config(json!({}))).await;
    let result = ended(&engine, &parent).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    let events = received(&result);
    assert_eq!(events[1]["value"], json!({"seen": true}));
    // The end was recorded during the call, and the call's own commit kept it.
    let log = types(&all_events(&engine, &parent).await);
    let finished = log
        .iter()
        .position(|kind| kind == "child.finished")
        .unwrap();
    let completed = log
        .iter()
        .position(|kind| kind == "tool.completed")
        .unwrap();
    assert!(finished < completed, "{log:?}");
    let stored = record(&harness.store, &parent).await;
    assert_eq!(stored["child_usage"]["steps"], 1);
    assert_eq!(result.usage.steps, 5);
    harness.check.assert_clean();
}

// ---------------------------------------------------------------------------------------------
// The exit test of the plan, on memory workspaces (C18's twin)

const LEFT: &str = "a, edited on the left\n";
const RIGHT: &str = "b, edited on the right\n";
const ONE: &str = "c, as one wrote it\n";
const TWO: &str = "c, as two wrote it\n";

fn edit(key: &str, path: &str, content: &str) -> Value {
    json!({"key": key, "controller": "editor", "input": {"path": path, "content": content}})
}

/// The diff of a joined child, applied with `take`.
fn take(result: &Value) -> Value {
    json!({"type": "tool", "name": "take", "args": {"diff": result["diffs"][0]}})
}

/// The parent of the exit test: two children edit disjoint files, their patches are applied;
/// two more edit the same file, the second patch conflicts, and a third child merges both
/// versions; its patch is applied and the run finishes on the merge's joined evidence. Every
/// event is recorded in `state.events` and is the output; any other event fails the run.
fn exit_parent() -> FnController {
    FnController::new(|call: DecideCall| -> Result<Decision, ErrorObject> {
        let mut state = call.state.clone();
        let step = state.get("step").and_then(Value::as_u64).unwrap_or(0);
        let event = serde_json::to_value(&call.event).unwrap();
        let mut events = state.get("events").cloned().unwrap_or_else(|| json!([]));
        if step > 0 {
            events.as_array_mut().unwrap().push(event.clone());
        }
        state.insert("events".into(), events.clone());
        state.insert("step".into(), json!(step + 1));
        // Every action succeeds but the `take` of the second overlapping patch.
        let failed = event.get("error").is_some();
        let next = if step > 0 && failed != (step == 8) {
            json!({"type": "fail", "error": {"code": "blocked", "message": format!("unexpected at step {step}: {event}")}})
        } else {
            let children = event["value"]["children"].clone();
            match step {
                0 => spawn(json!([edit("left", "a.txt", LEFT), edit("right", "b.txt", RIGHT)])),
                1 | 5 | 9 => join(),
                2 => {
                    state.insert("first".into(), children.clone());
                    take(&children[0])
                }
                3 => take(&state["first"][1]),
                4 => spawn(json!([edit("one", "c.txt", ONE), edit("two", "c.txt", TWO)])),
                6 => {
                    state.insert("second".into(), children.clone());
                    take(&children[0])
                }
                7 => take(&state["second"][1]),
                8 => {
                    // The conflict: a child merges what `two` wrote into what `one` left.
                    let ours = state["second"][0]["output"]["content"].as_str().unwrap();
                    let theirs = state["second"][1]["output"]["content"].as_str().unwrap();
                    spawn(json!([edit("merge", "c.txt", &format!("{ours}{theirs}"))]))
                }
                10 => take(&children[0]),
                11 => json!({"type": "finish", "output": events}),
                _ => json!({"type": "fail", "error": {"code": "blocked", "message": "out of steps"}}),
            }
        };
        Ok(Decision::new(state, action(next)))
    })
    .with_capabilities(CapabilitySet::all())
}

#[tokio::test]
async fn exit_test_on_memory_workspaces() {
    let harness = Harness::new();
    let engine = builder(&harness, Vec::new()).build().unwrap();
    let files = [("a.txt", "a\n"), ("b.txt", "b\n"), ("c.txt", "c\n")];
    let parent = engine
        .start(start_params(
            "exit",
            json!({}),
            Some(workspace(&files)),
            tree_config(json!({
                "controller": {"kind": "builtin", "name": "exit"},
                "verify": {"require": ["tests"]}
            })),
        ))
        .await
        .unwrap()
        .run;
    let result = ended(&engine, &parent).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    let events = received(&result);
    let r0 = revision_of_files(&files);
    let left = revision_of_files(&[("a.txt", LEFT), ("b.txt", "b\n"), ("c.txt", "c\n")]);
    let r2 = revision_of_files(&[("a.txt", LEFT), ("b.txt", RIGHT), ("c.txt", "c\n")]);
    let r3 = revision_of_files(&[("a.txt", LEFT), ("b.txt", RIGHT), ("c.txt", ONE)]);
    let merged = format!("{ONE}{TWO}");
    let m = revision_of_files(&[("a.txt", LEFT), ("b.txt", RIGHT), ("c.txt", &merged)]);

    // 1-2: two children from R0, each with one diff from R0 and evidence at its own revision.
    let first = events[1]["value"]["children"].as_array().unwrap();
    assert_eq!(first[0]["diffs"][0]["base_revision"], r0.as_str());
    assert_eq!(first[0]["diffs"][0]["revision"], left.as_str());
    assert_eq!(first[1]["diffs"][0]["base_revision"], r0.as_str());
    for joined in first {
        assert_eq!(joined["status"], "completed");
        assert_eq!(joined["evidence"][0]["name"], "tests");
        assert_eq!(
            joined["evidence"][0]["revision"],
            joined["diffs"][0]["revision"]
        );
    }
    // 3: applying the left diff gives the left child's revision: equal content, equal revision
    // across runs. The right one does not overlap.
    assert_eq!(events[2]["value"]["revision"], left.as_str());
    assert_eq!(events[3]["value"]["revision"], r2.as_str());
    // 4-5: two children from R2 that rewrite the same file; the first applies, the second is
    // stale.
    let second = events[5]["value"]["children"].as_array().unwrap();
    assert_eq!(second[0]["diffs"][0]["base_revision"], r2.as_str());
    assert_eq!(events[6]["value"]["revision"], r3.as_str());
    let conflict = &events[7]["error"];
    assert_eq!(conflict["code"], "stale_revision", "{conflict}");
    assert_eq!(conflict["data"]["paths"], json!(["c.txt"]));
    assert_eq!(conflict["data"]["actual"], r3.as_str());
    // 6-7: the merge starts from R3, and its diff applies to the unchanged parent.
    let merge = events[9]["value"]["children"][0].clone();
    assert_eq!(merge["diffs"][0]["base_revision"], r3.as_str());
    assert_eq!(merge["diffs"][0]["revision"], m.as_str());
    assert_eq!(events[10]["value"]["revision"], m.as_str());

    // The run's result leads from R0 to M and carries the merge's joined evidence, which
    // passed the gate: the parent ran no check of its own.
    assert_eq!(result.diffs.len(), 1);
    assert_eq!(result.diffs[0].base_revision, r0);
    assert_eq!(result.diffs[0].revision, m);
    let merge_run = merge["run"].as_str().unwrap();
    let item = result
        .evidence
        .iter()
        .find(|item| item.revision.as_ref() == Some(&m))
        .expect("the merge's evidence");
    assert!(item.passed);
    assert_eq!(item.name.as_str(), "tests");
    assert!(item.effect.as_str().starts_with(&format!("{merge_run}/")));
    assert_eq!(serde_json::to_value(item).unwrap(), merge["evidence"][0]);
    assert_eq!(file(&harness, &parent, "a.txt").await.unwrap(), LEFT);
    assert_eq!(file(&harness, &parent, "b.txt").await.unwrap(), RIGHT);
    assert_eq!(file(&harness, &parent, "c.txt").await.unwrap(), merged);

    let log = all_events(&engine, &parent).await;
    let failed: Vec<&Value> = log
        .iter()
        .filter(|event| event["type"] == "tool.failed")
        .collect();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["error"]["code"], "stale_revision");
    assert_eq!(failed[0]["error"]["data"]["paths"], json!(["c.txt"]));
    assert_eq!(count(&log, "approval.requested"), 0);
    assert_eq!(count(&log, "child.started"), 5);
    assert_eq!(count(&log, "child.finished"), 5);
    // Every child completed on its own, with evidence at its own final revision.
    for joined in first.iter().chain(second).chain([&merge]) {
        let run = run_id(joined["run"].as_str().unwrap());
        let own = engine.result(&run, None).await.unwrap();
        assert_eq!(own.status, RunStatus::Completed, "{run}");
        assert_eq!(own.evidence.len(), 1, "{run}");
        assert_eq!(
            Some(&own.diffs[0].revision),
            own.evidence[0].revision.as_ref(),
            "{run}"
        );
    }
    harness.check.assert_clean();
}

// ---------------------------------------------------------------------------------------------
// Diffs of joined children named by reference (C11, the engine's side)

/// `{"run", "ref"}` of the first diff of the joined child `joined`.
fn diff_ref(joined: &Value) -> Value {
    json!({"run": joined["run"], "ref": joined["diffs"][0]["ref"]})
}

fn apply(diff_ref: Value) -> Value {
    json!({"type": "tool", "name": "apply", "args": {"diff_ref": diff_ref}})
}

/// The parent of the diff_ref test: three children edit `c.txt` (two of them) and
/// `protected/p.txt`; the parent joins them and applies, in order, the diff of `one`, the diff
/// of `two` (it overlaps), the diff of `guarded` (the policy denies paths under `protected/`),
/// a diff of a run that is not its child, and a reference the child's result does not list.
/// It finishes with every event it received.
fn applier() -> FnController {
    FnController::new(|call: DecideCall| -> Result<Decision, ErrorObject> {
        let mut state = call.state.clone();
        let step = state.get("step").and_then(Value::as_u64).unwrap_or(0);
        let mut events = state.get("events").cloned().unwrap_or_else(|| json!([]));
        if step > 0 {
            events
                .as_array_mut()
                .unwrap()
                .push(serde_json::to_value(&call.event).unwrap());
        }
        state.insert("step".into(), json!(step + 1));
        if step == 2 {
            state.insert("children".into(), events[1]["value"]["children"].clone());
        }
        let children = state.get("children").cloned().unwrap_or(Value::Null);
        let next = match step {
            0 => spawn(json!([
                edit("one", "c.txt", ONE),
                edit("two", "c.txt", TWO),
                edit("guarded", "protected/p.txt", "p\n")
            ])),
            1 => join(),
            2 => apply(diff_ref(&children[0])),
            3 => apply(diff_ref(&children[1])),
            4 => apply(diff_ref(&children[2])),
            5 => apply(json!({"run": "stranger", "ref": children[0]["diffs"][0]["ref"]})),
            6 => apply(json!({"run": children[0]["run"], "ref": children[1]["diffs"][0]["ref"]})),
            _ => json!({"type": "finish", "output": events}),
        };
        state.insert("events".into(), events);
        Ok(Decision::new(state, action(next)))
    })
    .with_capabilities(CapabilitySet::all())
}

/// The engine resolves a `diff_ref` before the policy is asked: the policy's path rules see the
/// diff's paths, an overlapping diff is `stale_revision` without an approval, references that do
/// not name a joined child's diff are refused, and the approval of the one that applies names
/// the child's diff as its `patch_ref`, bound to the digests of the files it touches. The tool
/// receives the diff in `call.patch`.
#[tokio::test]
async fn a_diff_ref_is_resolved_and_checked_before_the_policy_is_asked() {
    let harness = Harness::new();
    let engine = builder(&harness, Vec::new()).build().unwrap();
    let files = [("c.txt", "c\n")];
    let parent = engine
        .start(start_params(
            "applies",
            json!({}),
            Some(workspace(&files)),
            tree_config(json!({
                "controller": {"kind": "builtin", "name": "applier"},
                "policy": {"default": "allow", "rules": [
                    {"tool": "apply", "paths": ["protected/**"], "decision": "deny"},
                    {"tool": "apply", "decision": "defer"}
                ]}
            })),
        ))
        .await
        .unwrap()
        .run;

    // The diff of `one` asks for an approval: its patch_ref is the child's diff, stored in the
    // parent, and it is bound to the digest c.txt has in the parent (the diff's base content).
    let waiting = wait_for_status(&engine, &parent, RunStatus::AwaitingApproval).await;
    let PendingRequest::Approval(approval) = &waiting.pending[0] else {
        panic!("an approval: {waiting:?}");
    };
    let one = child("applies", 0, "one");
    let own = engine.result(&one, None).await.unwrap();
    let stored = engine
        .artifact(
            &parent,
            approval.patch_ref.as_ref().expect("a patch_ref"),
            None,
            None,
        )
        .await
        .unwrap();
    let theirs = engine
        .artifact(&one, &own.diffs[0].reference, None, None)
        .await
        .unwrap();
    assert_eq!(stored.content, theirs.content);
    assert_eq!(
        approval.paths.as_deref(),
        Some(["c.txt".to_owned()].as_slice())
    );
    let hashes = approval.base_hashes.as_ref().expect("base_hashes");
    assert_eq!(
        hashes.get("c.txt"),
        Some(&Some(reins_core::hash::digest(b"c\n")))
    );
    engine
        .resolve(
            &parent,
            waiting.pending[0].id(),
            ResolveResponse::Approval(ApprovalResponse::allow()),
        )
        .await
        .unwrap();

    let result = ended(&engine, &parent).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    let events = received(&result);
    let r1 = revision_of_files(&[("c.txt", ONE)]);
    assert_eq!(events[2]["value"]["revision"], r1.as_str(), "{}", events[2]);
    // The diff of `two` overlaps what `one` changed since their base revision.
    let conflict = &events[3]["error"];
    assert_eq!(conflict["code"], "stale_revision", "{conflict}");
    assert_eq!(conflict["data"]["paths"], json!(["c.txt"]));
    assert_eq!(conflict["data"]["actual"], r1.as_str());
    assert_eq!(
        conflict["data"]["expected"],
        revision_of_files(&files).as_str()
    );
    // The policy's path rule sees the diff's paths.
    let denied = &events[4]["error"];
    assert_eq!(denied["code"], "denied", "{denied}");
    assert_eq!(denied["data"]["source"], "policy", "{denied}");
    // References that do not name the diff of a joined child.
    let stranger = &events[5]["error"];
    assert_eq!(stranger["code"], "validation_failed", "{stranger}");
    assert_eq!(stranger["data"]["reason"], "not_joined", "{stranger}");
    assert_eq!(stranger["data"]["path"], "/diff_ref/run", "{stranger}");
    let unknown = &events[6]["error"];
    assert_eq!(unknown["code"], "validation_failed", "{unknown}");
    assert_eq!(unknown["data"]["reason"], "unknown_diff", "{unknown}");
    assert_eq!(unknown["data"]["path"], "/diff_ref/ref", "{unknown}");

    // One approval only, and the tool ran once: every other call stopped before the policy
    // asked the host, or at the policy.
    let log = all_events(&engine, &parent).await;
    assert_eq!(count(&log, "approval.requested"), 1);
    assert_eq!(count(&log, "tool.started"), 1);
    assert_eq!(file(&harness, &parent, "c.txt").await.unwrap(), ONE);
    assert_eq!(file(&harness, &parent, "protected/p.txt").await, None);
    harness.check.assert_clean();
}

// ---------------------------------------------------------------------------------------------
// The evidence a join records (section 5.3 in the parent)

/// The size of the padding of each `fat` evidence item: three of them exceed the least
/// `results.revision_evidence_bytes`, two do not.
const FAT: usize = 25_000;

/// `fat` reports the evidence `tests`, passed, with `FAT` bytes of data.
fn fat_tool() -> FnTool {
    let declaration = spec(json!({
        "name": "fat", "description": "Runs the tests, verbosely.",
        "input_schema": {"type": "object"}, "effects": ["fs.read"], "idempotent": true
    }));
    FnTool::new(declaration, |_call, _progress, _cancel| async move {
        let mut output = ToolOutput::new(json!({"passed": true})).with_evidence(
            "tests".parse().unwrap(),
            true,
            Some("all tests passed"),
        );
        output.evidence[0].data = Some(json!({"log": "x".repeat(FAT)}));
        Ok(output)
    })
}

/// Runs `fat` and finishes: a child that changes nothing, so its evidence is bound to the
/// revision its parent had at the spawn.
fn checker() -> FnController {
    reacting(|call| match &call.event {
        ControllerEvent::Start => json!({"type": "tool", "name": "fat", "args": {}}),
        ControllerEvent::Tool { result: Ok(_), .. } => {
            json!({"type": "finish", "output": "checked"})
        }
        other => unexpected(other),
    })
}

/// Joined evidence keeps its child's binding and counts against this run's bound of the
/// evidence of one revision: a join that would record more is refused as `too_large`, naming
/// `results.revision_evidence_bytes`, and records nothing; joins within the bound record theirs.
#[tokio::test]
async fn joined_evidence_counts_against_the_evidence_bound_of_its_revision() {
    let harness = Harness::new();
    let keys = ["a", "b", "c"];
    let runs: Vec<RunId> = keys.iter().map(|key| child("verbose", 0, key)).collect();
    let specs: Vec<Value> = keys
        .iter()
        .map(|key| json!({"key": key, "controller": "checker", "input": 0}))
        .collect();
    let join = |runs: &[RunId]| json!({"type": "join", "runs": runs.iter().map(RunId::as_str).collect::<Vec<_>>()});
    let engine = builder(
        &harness,
        vec![
            spawn(json!(specs)),
            join(&runs),
            join(&runs[..2]),
            join(&runs[2..]),
            finish(),
        ],
    )
    .result_limits(ResultLimits::default().with_revision_evidence_bytes(65_536))
    .controller("checker", controller(checker()))
    .tool(tool(fat_tool()))
    .build()
    .unwrap();
    let parent = start(
        &engine,
        "verbose",
        tree_config(json!({"tools": ["fat"], "budget": {"max_steps": 100}})),
    )
    .await;
    let result = ended(&engine, &parent).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    let events = received(&result);
    // All three: refused, nothing recorded.
    let refused = &events[1]["error"];
    assert_eq!(refused["code"], "validation_failed", "{refused}");
    assert_eq!(refused["data"]["reason"], "too_large", "{refused}");
    assert_eq!(refused["data"]["path"], "/runs", "{refused}");
    assert_eq!(
        refused["data"]["bound"], "results.revision_evidence_bytes",
        "{refused}"
    );
    assert_eq!(refused["data"]["limit"], 65_536, "{refused}");
    assert!(
        refused["data"]["size"].as_u64().unwrap() > 65_536,
        "{refused}"
    );
    // Two: joined, both items recorded.
    assert_eq!(
        events[2]["value"]["children"].as_array().unwrap().len(),
        2,
        "{}",
        events[2]
    );
    // The third would bring the revision's evidence over the bound.
    let over = &events[3]["error"];
    assert_eq!(over["data"]["reason"], "too_large", "{over}");
    assert_eq!(
        over["data"]["bound"], "results.revision_evidence_bytes",
        "{over}"
    );
    let log = all_events(&engine, &parent).await;
    assert_eq!(count(&log, "evidence.recorded"), 2);
    // Each child recorded its own evidence within its own bound.
    for run in &runs {
        let own = engine.result(run, None).await.unwrap();
        assert_eq!(own.status, RunStatus::Completed, "{run}");
        assert_eq!(own.evidence.len(), 1, "{run}");
    }
    harness.check.assert_clean();
}
