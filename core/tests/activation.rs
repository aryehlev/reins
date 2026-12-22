//! How a run becomes active in an engine, and what is left when it does not (specification
//! sections 8.3, 10.3 and 10.11): one run started by two engines over the same workspaces, failed
//! starts, panics, runs that are slow to open or that fail to for a passing reason, a lease that is
//! renewed or lost meanwhile, a call that is still ending when its run is recovered, a signal to a
//! child that is being admitted, and a shutdown in the middle of all that.

mod support;

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use reins_core::call::{CancelToken, ProgressSink};
use reins_core::controller::{Controller, DecideCall, Decision, FnController};
use reins_core::engine::{ChildSettings, Engine, EngineBuilder};
use reins_core::extensions::{Extensions, RunInfo};
use reins_core::store::{
    ArtifactRecord, Commit, EffectRecord, Lease, MemoryStore, RunHead, Store, StoreError, StoredRun,
};
use reins_core::time::{Clock, ManualClock};
use reins_core::tool::{FnTool, Reconciliation, Tool, ToolCall, ToolOutput};
use reins_core::workspace::{
    MemoryWorkspaces, OpenWorkspace, RunClaim, Workspace, WorkspaceProvider,
};
use reins_protocol::capability::CapabilitySet;
use reins_protocol::common::{RunStatus, ToolSpec};
use reins_protocol::config::RunConfig;
use reins_protocol::controller::{Action, ControllerEvent};
use reins_protocol::host::{InputResponse, ResolveResponse, StartParams};
use reins_protocol::ident::{EffectId, RunId};
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::{json, Map, Value};
use support::*;
use tokio::sync::watch;

/// How long a test waits before it asserts that something did not happen.
const MOMENT: Duration = Duration::from_millis(50);

fn decided(value: Value) -> Result<Decision, ErrorObject> {
    let action: Action = serde_json::from_value(value).unwrap();
    Ok(Decision::new(Map::new(), action))
}

fn passing(message: &str) -> ErrorObject {
    ErrorObject::new(ErrorCode::Internal, message).with_retryable(true)
}

// ---------------------------------------------------------------------------------------------
// Gates

/// A place where something waits until the test lets it pass.
#[derive(Clone)]
struct Gate {
    /// How many came here.
    reached: Arc<watch::Sender<usize>>,
    /// How many of them may pass.
    passing: Arc<watch::Sender<usize>>,
}

impl Gate {
    fn new() -> Self {
        Self {
            reached: Arc::new(watch::channel(0).0),
            passing: Arc::new(watch::channel(0).0),
        }
    }

    fn arrive(&self) -> usize {
        let mut place = 0;
        self.reached.send_modify(|reached| {
            *reached += 1;
            place = *reached;
        });
        place
    }

    async fn pass(&self) {
        let place = self.arrive();
        let mut passing = self.passing.subscribe();
        passing.wait_for(|passing| *passing >= place).await.unwrap();
    }

    /// How many came here.
    fn count(&self) -> usize {
        *self.reached.borrow()
    }

    async fn reached(&self) {
        self.reached_by(1).await;
    }

    async fn reached_by(&self, count: usize) {
        let mut reached = self.reached.subscribe();
        reached.wait_for(|reached| *reached >= count).await.unwrap();
    }

    fn let_one_pass(&self) {
        self.passing.send_modify(|passing| *passing += 1);
    }

    /// Let everything pass from now on.
    fn open(&self) {
        self.passing.send_replace(usize::MAX);
    }

    /// Open it at the end of the test, also when that fails: a thread waits here.
    fn open_at_the_end(&self) -> impl Drop {
        struct Opened(Gate);
        impl Drop for Opened {
            fn drop(&mut self) {
                self.0.open();
            }
        }
        Opened(self.clone())
    }
}

/// The gates of the runs that have one.
#[derive(Clone, Default)]
struct Gates(Arc<Mutex<HashMap<String, Gate>>>);

impl Gates {
    fn at(&self, run: &str) -> Gate {
        let mut gates = self.0.lock().unwrap();
        gates
            .entry(run.to_owned())
            .or_insert_with(Gate::new)
            .clone()
    }

    async fn pass(&self, run: &RunId) {
        let gate = self.0.lock().unwrap().get(run.as_str()).cloned();
        if let Some(gate) = gate {
            gate.pass().await;
        }
    }
}

// ---------------------------------------------------------------------------------------------
// A store with switches

/// What becomes of the next creation of a run.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Creation {
    /// The store is unavailable, and the run is not created.
    Refused,
    /// The run is created, and the caller is told that the store is unavailable.
    Unknown,
    /// The store has a defect: it panics, and the run is not created.
    Broken,
}

/// A view of a store: that of one engine, which can lose sight of it.
struct View {
    inner: MemoryStore,
    down: AtomicBool,
    creation: Mutex<Option<Creation>>,
    /// Creations of these runs wait here, before the store has them.
    creates: Gates,
    /// Commits of these runs wait here, holding the lock of the run in their engine.
    commits: Gates,
    /// The leases of these runs are not taken back before their gate opens.
    releases: Gates,
}

impl View {
    fn of(harness: &Harness) -> Arc<Self> {
        Arc::new(Self {
            inner: harness.store.clone(),
            down: AtomicBool::new(false),
            creation: Mutex::default(),
            creates: Gates::default(),
            commits: Gates::default(),
            releases: Gates::default(),
        })
    }

    fn set_down(&self, down: bool) {
        self.down.store(down, Ordering::SeqCst);
    }

    fn up(&self) -> Result<(), StoreError> {
        if self.down.load(Ordering::SeqCst) {
            return Err(StoreError::Unavailable("it cannot be reached".into()));
        }
        Ok(())
    }
}

#[async_trait]
impl Store for View {
    async fn create(&self, commit: Commit) -> Result<u64, StoreError> {
        self.up()?;
        self.creates.pass(&commit.run).await;
        let lost = || StoreError::Unavailable("the answer was lost".into());
        let creation = self.creation.lock().unwrap().take();
        match creation {
            None => self.inner.create(commit).await,
            Some(Creation::Refused) => Err(lost()),
            Some(Creation::Unknown) => {
                self.inner.create(commit).await?;
                Err(lost())
            }
            Some(Creation::Broken) => panic!("a defect"),
        }
    }

    async fn load(&self, run: &RunId) -> Result<Option<StoredRun>, StoreError> {
        self.up()?;
        self.inner.load(run).await
    }

    async fn head(&self, run: &RunId) -> Result<Option<RunHead>, StoreError> {
        self.up()?;
        self.inner.head(run).await
    }

    async fn commit(&self, commit: Commit) -> Result<u64, StoreError> {
        self.up()?;
        self.commits.pass(&commit.run).await;
        self.inner.commit(commit).await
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
        self.inner.acquire(run, owner, now_ms, until_ms).await
    }

    async fn release(&self, run: &RunId, owner: &str) -> Result<(), StoreError> {
        self.up()?;
        self.releases.pass(run).await;
        // Like any store on a disk or behind a network, it does not answer at the first poll.
        tokio::task::yield_now().await;
        self.inner.release(run, owner).await
    }

    async fn runs(&self) -> Result<Vec<RunId>, StoreError> {
        self.up()?;
        self.inner.runs().await
    }
}

async fn lease(harness: &Harness, run: &RunId) -> Option<Lease> {
    harness.store.head(run).await.unwrap().unwrap().lease
}

// ---------------------------------------------------------------------------------------------
// Workspaces shared by several engines

type Claims = Arc<Mutex<HashMap<RunId, Arc<tokio::sync::Mutex<()>>>>>;

/// The workspaces of several processes, as a directory they share would hold them: an open that is
/// not a reopen places the content anew, whatever is there, and a run's identifier is claimed by
/// one process at a time. The log says what was opened and released, and whether the run was
/// claimed at that moment.
#[derive(Clone)]
struct Shared {
    inner: Arc<MemoryWorkspaces>,
    claims: Claims,
    /// How long a claim waits for another one.
    patience: Duration,
    opens: Gates,
    failures: Arc<Mutex<HashMap<String, VecDeque<ErrorObject>>>>,
    /// How long an open takes that fails: it waits for a lock, say.
    failing: Duration,
    /// The workspaces of this run have a defect: opening one panics.
    broken: Option<&'static str>,
    log: Arc<Mutex<Vec<String>>>,
}

impl Shared {
    fn over(harness: &Harness) -> Self {
        Self {
            inner: harness.workspaces.clone(),
            claims: Claims::default(),
            patience: Duration::from_secs(30),
            opens: Gates::default(),
            failures: Arc::default(),
            failing: Duration::ZERO,
            broken: None,
            log: Arc::default(),
        }
    }

    /// The next open of a workspace of `run` fails.
    fn fail(&self, run: &str, error: ErrorObject) {
        let mut failures = self.failures.lock().unwrap();
        failures.entry(run.to_owned()).or_default().push_back(error);
    }

    fn slot(&self, run: &RunId) -> Arc<tokio::sync::Mutex<()>> {
        let mut claims = self.claims.lock().unwrap();
        claims.entry(run.clone()).or_default().clone()
    }

    fn note(&self, what: &str, run: &RunId) {
        let claimed = match self.slot(run).try_lock() {
            Ok(_) => "",
            Err(_) => ", claimed",
        };
        let mut log = self.log.lock().unwrap();
        log.push(format!("{what} {run}{claimed}"));
    }

    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }
}

#[async_trait]
impl WorkspaceProvider for Shared {
    async fn open(&self, request: OpenWorkspace) -> Result<Arc<dyn Workspace>, ErrorObject> {
        self.note(if request.reopen { "reopen" } else { "open" }, &request.run);
        assert_ne!(Some(request.run.as_str()), self.broken, "a defect");
        self.opens.pass(&request.run).await;
        let failure = {
            let mut failures = self.failures.lock().unwrap();
            let next = failures.get_mut(request.run.as_str());
            next.and_then(VecDeque::pop_front)
        };
        if let Some(error) = failure {
            tokio::time::sleep(self.failing).await;
            return Err(error);
        }
        if !request.reopen {
            self.inner.release_run(&request.run).await?;
        }
        self.inner.open(request).await
    }

    async fn release_run(&self, run: &RunId) -> Result<bool, ErrorObject> {
        self.note("release", run);
        self.inner.release_run(run).await
    }

    async fn claim(&self, run: &RunId) -> Result<RunClaim, ErrorObject> {
        tokio::time::timeout(self.patience, self.slot(run).lock_owned())
            .await
            .map(RunClaim::new)
            .map_err(|_| passing("the run is being started elsewhere"))
    }
}

// ---------------------------------------------------------------------------------------------
// Extensions that take their time

/// Extensions whose opening can be held up or fail, by run.
#[derive(Clone, Default)]
struct Workers {
    opens: Gates,
    failures: Arc<Mutex<HashMap<String, VecDeque<ErrorObject>>>>,
    /// The workers of this run have a defect: opening them panics.
    broken: Option<&'static str>,
    open: Arc<Mutex<Vec<String>>>,
    /// Runs that were closed although they were not open.
    unasked: Arc<Mutex<Vec<String>>>,
}

impl Workers {
    fn fail(&self, run: &str, error: ErrorObject) {
        let mut failures = self.failures.lock().unwrap();
        failures.entry(run.to_owned()).or_default().push_back(error);
    }

    fn is_open(&self, run: &RunId) -> bool {
        let open = self.open.lock().unwrap();
        open.iter().any(|open| open == run.as_str())
    }

    /// Wait until nothing is open any more, each closed once: a close runs on a task of its own.
    async fn closed(&self) {
        for _ in 0..1_000 {
            if self.open.lock().unwrap().is_empty() {
                assert!(self.unasked.lock().unwrap().is_empty());
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("left open: {:?}", self.open.lock().unwrap());
    }
}

#[async_trait]
impl Extensions for Workers {
    async fn open(&self, run: RunInfo<'_>) -> Result<(), ErrorObject> {
        self.opens.pass(run.run).await;
        assert_ne!(Some(run.run.as_str()), self.broken, "a defect");
        let failure = {
            let mut failures = self.failures.lock().unwrap();
            let next = failures.get_mut(run.run.as_str());
            next.and_then(VecDeque::pop_front)
        };
        if let Some(error) = failure {
            return Err(error);
        }
        self.open.lock().unwrap().push(run.run.to_string());
        Ok(())
    }

    async fn close(&self, run: &RunId) {
        let mut open = self.open.lock().unwrap();
        match open.iter().position(|open| open == run.as_str()) {
            Some(index) => drop(open.remove(index)),
            None => self.unasked.lock().unwrap().push(run.to_string()),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Controllers and engines

/// Calls the tool `name` once and finishes with its result.
fn caller(name: &'static str) -> FnController {
    FnController::new(move |call: DecideCall| match &call.event {
        ControllerEvent::Start => decided(json!({"type": "tool", "name": name, "args": {}})),
        ControllerEvent::Tool { result, .. } => {
            let output = match result {
                Ok(output) => output.value.clone(),
                Err(error) => error.to_value(),
            };
            decided(json!({"type": "finish", "output": output}))
        }
        other => panic!("unexpected {other:?}"),
    })
    .with_capabilities(CapabilitySet::all())
}

/// `patch` changes `shout.py`.
fn patch() -> FnTool {
    let declaration = spec(json!({"name": "patch", "description": "Changes the file.",
        "input_schema": {"type": "object"}, "effects": ["fs.write"], "idempotent": true}));
    FnTool::new(
        declaration,
        |call: ToolCall, _progress, _cancel| async move {
            let content = Some(b"changed\n".to_vec());
            call.workspace.unwrap().write("shout.py", content).await?;
            Ok(ToolOutput::new(json!("changed")))
        },
    )
}

fn call_config(tool: &str) -> RunConfig {
    config(
        json!({"version": 1, "controller": {"kind": "builtin", "name": "caller"},
        "tools": [tool], "policy": {"default": "allow"}, "grants": ["fs.read", "fs.write"]}),
    )
}

/// An engine whose runs change their workspace.
fn patching(harness: &Harness, workspaces: &Shared, workers: &Workers) -> EngineBuilder {
    harness
        .builder()
        .workspaces(Arc::new(workspaces.clone()))
        .extensions(Arc::new(workers.clone()))
        .controller("caller", controller(caller("patch")))
        .tool(tool(patch()))
}

async fn start_patching(engine: &Engine, run: &str) -> Result<RunId, reins_core::Error> {
    let workspace = Some(shout_workspace(&all_grants()));
    let params = start_params(run, json!({}), workspace, call_config("patch"));
    engine.start(params).await.map(|started| started.run)
}

/// Spawns `children` and finishes with what the join returned.
fn parent(children: Value) -> FnController {
    FnController::new(move |call: DecideCall| match &call.event {
        ControllerEvent::Start => decided(json!({"type": "spawn", "children": children})),
        ControllerEvent::Spawn { .. } => decided(json!({"type": "join"})),
        other => decided(json!({"type": "finish",
            "output": serde_json::to_value(other).unwrap()})),
    })
    .with_capabilities(CapabilitySet::all())
}

/// Asks for an input and finishes with it.
fn asker() -> FnController {
    FnController::new(|call: DecideCall| match &call.event {
        ControllerEvent::Start => decided(json!({"type": "input", "prompt": "?"})),
        ControllerEvent::Input { result } => {
            decided(json!({"type": "finish", "output": result.clone().unwrap()}))
        }
        other => panic!("unexpected {other:?}"),
    })
    .with_capabilities(CapabilitySet::all())
}

/// The ID of a decide request and the inputs of its signals.
type Request = (String, Vec<Value>);

/// Finishes with the inputs of the signals of its request, behind a gate for the runs that have
/// one, and keeps its requests.
#[derive(Clone, Default)]
struct Thinker {
    gates: Gates,
    requests: Arc<Mutex<Vec<Request>>>,
}

impl Thinker {
    fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }
}

#[async_trait]
impl Controller for Thinker {
    fn capabilities(&self) -> CapabilitySet {
        CapabilitySet::all()
    }

    async fn decide(&self, call: DecideCall) -> Result<Decision, ErrorObject> {
        let signals: Vec<Value> = call
            .signals
            .iter()
            .flatten()
            .map(|signal| signal.input.clone())
            .collect();
        let request = (call.id.to_string(), signals.clone());
        self.requests.lock().unwrap().push(request);
        self.gates.pass(&call.run).await;
        decided(json!({"type": "finish", "output": signals}))
    }
}

/// An engine for a parent with the children `a` and `b`, which `thinker` decides.
fn family(harness: &Harness, thinker: &Thinker) -> EngineBuilder {
    let children = json!([
        {"key": "a", "controller": "thinker", "input": 0},
        {"key": "b", "controller": "thinker", "input": 1}
    ]);
    harness
        .builder()
        .watch_ms(5)
        .controller("parent", controller(parent(children)))
        .controller("asker", controller(asker()))
        .controller("thinker", controller(thinker.clone()))
}

fn family_config(controller: &str, slots: u64) -> RunConfig {
    config(
        json!({"version": 1, "controller": {"kind": "builtin", "name": controller},
        "policy": {"default": "allow"}, "grants": ["fs.read", "fs.write"],
        "budget": {"max_steps": 100, "max_concurrency": slots}}),
    )
}

async fn start_family(engine: &Engine, run: &str, controller: &str, slots: u64) -> RunId {
    let params = family_params(run, controller, slots);
    engine.start(params).await.unwrap().run
}

fn family_params(run: &str, controller: &str, slots: u64) -> StartParams {
    let workspace = Some(shout_workspace(&all_grants()));
    start_params(run, json!({}), workspace, family_config(controller, slots))
}

/// Wait until `condition` holds.
async fn until(what: &str, mut condition: impl AsyncFnMut() -> bool) {
    for _ in 0..4_000 {
        if condition().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("it did not happen: {what}");
}

/// Shut the engine down, which must not wait for what the test holds up.
async fn shut_down(engine: &Engine) {
    tokio::time::timeout(Duration::from_secs(20), engine.shutdown())
        .await
        .expect("the engine shuts down");
}

// ---------------------------------------------------------------------------------------------
// One run started by two engines

/// The second engine found no run and then waited for its workers, while the first one started the
/// run and ended it. Its start holds up nothing meanwhile, and does not touch the work of the run.
#[tokio::test]
async fn a_start_that_was_overtaken_leaves_the_run_its_workspace() {
    let harness = Harness::new();
    let workspaces = Shared::over(&harness);
    let (quick, slow) = (Workers::default(), Workers::default());
    let gate = slow.opens.at("same");
    let first = patching(&harness, &workspaces, &quick).build().unwrap();
    let second = Arc::new(patching(&harness, &workspaces, &slow).build().unwrap());

    let overtaken = tokio::spawn({
        let second = second.clone();
        async move { start_patching(&second, "same").await }
    });
    gate.reached().await;
    let run = start_patching(&first, "same").await.unwrap();
    assert_eq!(ended(&first, &run).await.status, RunStatus::Completed);
    gate.open();
    let error = overtaken.await.unwrap().unwrap_err();
    assert_eq!(code(&error), "conflict", "{error}");
    assert_eq!(
        error.object().data.as_ref().unwrap()["reason"],
        "run_exists"
    );

    assert_eq!(workspaces.log(), ["open same, claimed"]);
    let content = file(&harness, &run, "shout.py").await;
    assert_eq!(content.as_deref(), Some("changed\n"));
    let result = first.result(&run, None).await.unwrap();
    assert_eq!(result.diffs.len(), 1, "{result:?}");
    slow.closed().await;
    quick.closed().await;
    harness.check.assert_clean();
}

/// The second engine asks while the first one opens the workspace: it waits, finds the run, and
/// opens nothing.
#[tokio::test]
async fn a_start_waits_for_the_one_in_another_engine() {
    let harness = Harness::new();
    let workspaces = Shared::over(&harness);
    let gate = workspaces.opens.at("same");
    let build = || {
        let engine = patching(&harness, &workspaces, &Workers::default()).build();
        Arc::new(engine.unwrap())
    };
    let engines = [build(), build()];
    let start = |engine: &Arc<Engine>| {
        let engine = engine.clone();
        tokio::spawn(async move { start_patching(&engine, "same").await })
    };
    let first = start(&engines[0]);
    gate.reached().await;
    let second = start(&engines[1]);
    tokio::time::sleep(MOMENT).await;
    assert!(!second.is_finished());
    assert_eq!(workspaces.log(), ["open same, claimed"]);
    gate.open();
    let run = first.await.unwrap().unwrap();
    let error = second.await.unwrap().unwrap_err();
    assert_eq!(code(&error), "conflict", "{error}");
    assert_eq!(ended(&engines[0], &run).await.status, RunStatus::Completed);
    assert_eq!(workspaces.log(), ["open same, claimed"]);
    harness.check.assert_clean();
}

/// A claim that stays held elsewhere fails the start with an error that says to try again.
#[tokio::test]
async fn a_start_does_not_wait_for_a_claim_forever() {
    let harness = Harness::new();
    let workspaces = Shared {
        patience: Duration::from_millis(20),
        ..Shared::over(&harness)
    };
    let workers = Workers::default();
    let engine = patching(&harness, &workspaces, &workers).build().unwrap();
    let held = workspaces.claim(&run_id("busy")).await.unwrap();
    let error = start_patching(&engine, "busy").await.unwrap_err();
    assert_eq!(code(&error), "internal", "{error}");
    assert!(error.object().is_retryable(), "{error}");
    assert_eq!(workspaces.log(), Vec::<String>::new());
    workers.closed().await;
    drop(held);
    let run = start_patching(&engine, "busy").await.unwrap();
    assert_eq!(ended(&engine, &run).await.status, RunStatus::Completed);
    harness.check.assert_clean();
}

// ---------------------------------------------------------------------------------------------
// Failed starts

/// A start that fails after its workspace was opened releases it, before another start can have
/// the run, also when it panics; one that fails before that has nothing to release.
#[tokio::test]
async fn a_failed_start_releases_the_workspace_it_opened() {
    let harness = Harness::new();
    let workspaces = Shared::over(&harness);
    let workers = Workers::default();
    let view = View::of(&harness);
    let engine = patching(&harness, &workspaces, &workers)
        .store(view.clone())
        .build()
        .unwrap();

    let refusal = ErrorObject::new(ErrorCode::Internal, "no worker");
    workers.fail("r", refusal.clone());
    start_patching(&engine, "r").await.unwrap_err();
    assert_eq!(workspaces.log(), Vec::<String>::new());
    workspaces.fail("r", refusal);
    start_patching(&engine, "r").await.unwrap_err();
    assert_eq!(workspaces.log(), ["open r, claimed"]);

    for (creation, refused) in [
        (Creation::Refused, "the answer was lost"),
        (Creation::Broken, "panicked: a defect"),
    ] {
        let before = workspaces.log().len();
        *view.creation.lock().unwrap() = Some(creation);
        let error = start_patching(&engine, "r").await.unwrap_err();
        assert_eq!(code(&error), "internal", "{error}");
        assert!(error.to_string().ends_with(refused), "{error}");
        assert_eq!(
            workspaces.log()[before..],
            ["open r, claimed", "release r, claimed"]
        );
        assert_eq!(file(&harness, &run_id("r"), "shout.py").await, None);
        workers.closed().await;
    }

    let run = start_patching(&engine, "r").await.unwrap();
    assert_eq!(ended(&engine, &run).await.status, RunStatus::Completed);
    harness.check.assert_clean();
}

/// A start whose run may be stored keeps the workspace: the run is there to be resumed, or the
/// store does not say.
#[tokio::test]
async fn a_start_with_an_unknown_outcome_keeps_the_workspace() {
    let harness = Harness::new();
    let workspaces = Shared::over(&harness);
    let workers = Workers::default();
    let view = View::of(&harness);
    let engine = patching(&harness, &workspaces, &workers)
        .store(view.clone())
        .build()
        .unwrap();
    *view.creation.lock().unwrap() = Some(Creation::Unknown);
    start_patching(&engine, "stored").await.unwrap_err();
    assert_eq!(workspaces.log(), ["open stored, claimed"]);
    let run = engine.resume(&run_id("stored")).await.unwrap().run;
    assert_eq!(ended(&engine, &run).await.status, RunStatus::Completed);

    // The store goes away while the workspace is opened, and stays away.
    let gate = workspaces.opens.at("lost");
    let engine = Arc::new(engine);
    let starting = tokio::spawn({
        let engine = engine.clone();
        async move { start_patching(&engine, "lost").await }
    });
    gate.reached().await;
    view.set_down(true);
    gate.open();
    starting.await.unwrap().unwrap_err();
    view.set_down(false);
    assert_eq!(workspaces.log().last().unwrap(), "open lost, claimed");
    workers.closed().await;
    harness.check.assert_clean();
}

/// The host stops waiting while the workers or the workspace of its run are being opened: what is
/// open is given back, no run is created, and the same start succeeds afterwards.
#[tokio::test]
async fn a_start_nobody_waits_for_gives_back_what_it_opened() {
    for held in ["workers", "workspace"] {
        let harness = Harness::new();
        let workspaces = Shared::over(&harness);
        let workers = Workers::default();
        let gates = match held {
            "workers" => &workers.opens,
            _ => &workspaces.opens,
        };
        let gate = gates.at("r");
        let engine = patching(&harness, &workspaces, &workers).build().unwrap();
        let engine = Arc::new(engine);
        let starting = tokio::spawn({
            let engine = engine.clone();
            async move { start_patching(&engine, "r").await }
        });
        gate.reached().await;
        starting.abort();
        assert!(starting.await.unwrap_err().is_cancelled());
        workers.closed().await;
        assert!(harness.store.runs().await.unwrap().is_empty(), "{held}");
        gate.open();
        let run = start_patching(&engine, "r").await.unwrap();
        assert_eq!(ended(&engine, &run).await.status, RunStatus::Completed);
        assert_eq!(workspaces.log().last().unwrap(), "open r, claimed");
        harness.check.assert_clean();
    }
}

/// The host stops waiting while its run is being created: nobody could tell whether it exists, so
/// it does, and it goes on like any other.
#[tokio::test]
async fn a_start_nobody_waits_for_finishes_the_creation_it_began() {
    let harness = Harness::new();
    let workspaces = Shared::over(&harness);
    let workers = Workers::default();
    let view = View::of(&harness);
    let gate = view.creates.at("r");
    let engine = patching(&harness, &workspaces, &workers)
        .store(view.clone())
        .build();
    let engine = Arc::new(engine.unwrap());
    let starting = tokio::spawn({
        let engine = engine.clone();
        async move { start_patching(&engine, "r").await }
    });
    gate.reached().await;
    starting.abort();
    assert!(starting.await.unwrap_err().is_cancelled());
    gate.open();
    let run = run_id("r");
    until("the run is created", async || {
        harness.store.head(&run).await.unwrap().is_some()
    })
    .await;
    assert_eq!(ended(&engine, &run).await.status, RunStatus::Completed);
    assert_eq!(workspaces.log(), ["open r, claimed"]);
    workers.closed().await;
    harness.check.assert_clean();
}

/// A workspace that cannot be opened right now says nothing about the configuration.
#[tokio::test]
async fn a_start_that_may_succeed_later_says_so() {
    let harness = Harness::new();
    let workspaces = Shared::over(&harness);
    let engine = patching(&harness, &workspaces, &Workers::default())
        .build()
        .unwrap();
    workspaces.fail("r", passing("the workspace is locked"));
    let error = start_patching(&engine, "r").await.unwrap_err();
    assert_eq!(code(&error), "internal", "{error}");
    assert!(error.object().is_retryable(), "{error}");
    workspaces.fail("r", ErrorObject::new(ErrorCode::Internal, "no such root"));
    let error = start_patching(&engine, "r").await.unwrap_err();
    assert_eq!(code(&error), "validation_failed", "{error}");
    harness.check.assert_clean();
}

// ---------------------------------------------------------------------------------------------
// Runs that are slow to open

/// A child whose workspace takes long to open holds up neither its sibling nor other runs.
#[tokio::test]
async fn a_child_that_is_slow_to_open_holds_up_nobody() {
    let harness = Harness::new();
    let workspaces = Shared::over(&harness);
    let gate = workspaces.opens.at("p/0/a");
    let build = || {
        let engine = family(&harness, &Thinker::default());
        engine.workspaces(Arc::new(workspaces.clone())).build()
    };
    let crashed = build().unwrap();
    let other = start_family(&crashed, "other", "asker", 1).await;
    settle(&crashed, &other).await;
    drop(crashed);

    let engine = build().unwrap();
    let parent = start_family(&engine, "p", "parent", 2).await;
    gate.reached().await;
    let sibling = run_id("p/0/b");
    assert_eq!(ended(&engine, &sibling).await.status, RunStatus::Completed);
    let resumed = tokio::time::timeout(Duration::from_secs(10), engine.resume(&other)).await;
    resumed.expect("another run is resumed meanwhile").unwrap();
    gate.open();
    let result = ended(&engine, &parent).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    harness.check.assert_clean();
}

/// `recover_all` recovers the others while one run is slow to open, and names them all in the
/// order of the store.
#[tokio::test]
async fn a_run_that_is_slow_to_open_holds_up_no_other_recovery() {
    let harness = Harness::new();
    let workspaces = Shared::over(&harness);
    let thinker = Thinker::default();
    let gates = ["r1", "r2", "r3"].map(|run| thinker.gates.at(run));
    let build = || {
        let engine = family(&harness, &thinker);
        engine.workspaces(Arc::new(workspaces.clone())).build()
    };
    let first = build().unwrap();
    let mut runs = Vec::new();
    for (run, gate) in ["r1", "r2", "r3"].iter().zip(&gates) {
        runs.push(start_family(&first, run, "thinker", 1).await);
        gate.reached().await;
    }
    shut_down(&first).await;
    for gate in &gates {
        gate.open();
    }

    let slow = workspaces.opens.at("r1");
    let second = Arc::new(build().unwrap());
    let recovering = tokio::spawn({
        let second = second.clone();
        async move { second.recover_all().await.unwrap() }
    });
    slow.reached().await;
    for run in &runs[1..] {
        assert_eq!(ended(&second, run).await.status, RunStatus::Completed);
    }
    assert!(!recovering.is_finished());
    slow.open();
    assert_eq!(recovering.await.unwrap(), runs);
    assert_eq!(ended(&second, &runs[0]).await.status, RunStatus::Completed);
    harness.check.assert_clean();
}

/// What fails for a passing reason is tried again: neither the workers nor the workspace of a
/// child that are not available for a moment end it.
#[tokio::test]
async fn a_child_that_cannot_be_opened_for_a_moment_is_tried_again() {
    let harness = Harness::new();
    let workspaces = Shared::over(&harness);
    let workers = Workers::default();
    workers.fail("p/0/a", passing("the worker is busy"));
    workspaces.fail("p/0/a", passing("the workspace is locked"));
    workspaces.fail("p/0/b", ErrorObject::new(ErrorCode::Internal, "it is gone"));
    let engine = family(&harness, &Thinker::default())
        .workspaces(Arc::new(workspaces.clone()))
        .extensions(Arc::new(workers.clone()))
        .build()
        .unwrap();
    let parent = start_family(&engine, "p", "parent", 2).await;
    let result = ended(&engine, &parent).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    let ends = [run_id("p/0/a"), run_id("p/0/b")].map(|child| {
        let engine = &engine;
        async move { ended(engine, &child).await.status }
    });
    let [a, b] = ends;
    // The other child is failed at once: nothing would ever drive it.
    assert_eq!(
        (a.await, b.await),
        (RunStatus::Completed, RunStatus::Failed)
    );
    workers.closed().await;
    harness.check.assert_clean();
}

// ---------------------------------------------------------------------------------------------
// The lease of a run that is slow to open

/// A child that cannot be opened for a while is left alone between the tries: it does not take the
/// only place at every tick, and its workers are not started at every tick.
#[tokio::test]
async fn a_child_that_keeps_failing_does_not_keep_the_others_waiting() {
    let harness = Harness::new();
    let workspaces = Shared::over(&harness);
    for _ in 0..10_000 {
        workspaces.fail("p/0/a", passing("locked"));
    }
    let engine = family(&harness, &Thinker::default())
        .workspaces(Arc::new(workspaces.clone()))
        .children(ChildSettings::default().with_engine_active(1))
        .build()
        .unwrap();
    start_family(&engine, "p", "parent", 2).await;
    until("the other child is driven", async || {
        let child = engine.result(&run_id("p/0/b"), None).await;
        child.is_ok_and(|child| child.status == RunStatus::Completed)
    })
    .await;
    let log = workspaces.log();
    let tries = log.iter().filter(|line| line.contains("p/0/a")).count();
    assert!((1..50).contains(&tries), "{tries}");
    shut_down(&engine).await;
}

/// The pauses grow also when each open takes longer than the longest of them, as one that waits for
/// a lock does. And a child that can be opened has its turn before those that failed, although
/// there are more of these than places.
#[tokio::test(start_paused = true)]
async fn children_that_are_slow_to_fail_rest_like_any_and_let_others_pass() {
    for places in [1, 64] {
        let harness = Harness::new();
        let workspaces = Shared {
            failing: Duration::from_millis(5_100),
            ..Shared::over(&harness)
        };
        for run in ["p/0/a", "p/0/b"] {
            for _ in 0..1_000 {
                workspaces.fail(run, passing("locked"));
            }
        }
        let children = json!([
            {"key": "a", "controller": "thinker", "input": 0},
            {"key": "b", "controller": "thinker", "input": 1},
            {"key": "c", "controller": "thinker", "input": 2}
        ]);
        let engine = family(&harness, &Thinker::default())
            .watch_ms(250)
            .controller("parent", controller(parent(children)))
            .workspaces(Arc::new(workspaces.clone()))
            .children(ChildSettings::default().with_engine_active(places))
            .build()
            .unwrap();
        start_family(&engine, "p", "parent", 3).await;
        tokio::time::sleep(Duration::from_secs(60)).await;
        let child = engine.result(&run_id("p/0/c"), None).await.unwrap();
        assert_eq!(child.status, RunStatus::Completed, "{places}");
        if places > 1 {
            // An open and a pause take a little more than 10 s together.
            let before = workspaces.log().len();
            tokio::time::sleep(Duration::from_secs(600)).await;
            let tries = workspaces.log().len() - before;
            assert!((100..130).contains(&tries), "{tries}");
        }
        shut_down(&engine).await;
    }
}

/// So has a child of another parent, whichever parent's tick comes first when the only place is
/// free, and also when it failed once itself.
#[tokio::test(start_paused = true)]
async fn a_child_that_can_be_opened_has_its_turn_among_the_failing_ones_of_another_parent() {
    let often = [0, 1].into_iter().flat_map(|failures| {
        [5_000, 5_050, 5_100, 5_200]
            .into_iter()
            .flat_map(move |takes| {
                [10, 60, 110, 160, 210].map(|later| (250, failures, takes, later))
            })
    });
    let seldom = [100, 1_000, 2_000, 3_000, 4_000].map(|later| (10_000, 0, 5_100, later));
    for (watch, failures, takes, later) in often.chain(seldom) {
        let what = format!(
            "a tick every {watch} ms, {failures} failures, opens of {takes} ms, {later} ms later"
        );
        let harness = Harness::new();
        let workspaces = Shared {
            failing: Duration::from_millis(takes),
            ..Shared::over(&harness)
        };
        for run in ["p/0/a", "p/0/b"] {
            for _ in 0..100 {
                workspaces.fail(run, passing("locked"));
            }
        }
        for _ in 0..failures {
            workspaces.fail("q/0/c", passing("locked"));
        }
        let child = |key: &str| json!({"key": key, "controller": "thinker", "input": 0});
        let locked = json!([child("a"), child("b")]);
        let engine = family(&harness, &Thinker::default())
            .watch_ms(watch)
            .controller("locked", controller(parent(locked)))
            .controller("other", controller(parent(json!([child("c")]))))
            .workspaces(Arc::new(workspaces.clone()))
            .children(ChildSettings::default().with_engine_active(1))
            .build()
            .unwrap();
        start_family(&engine, "p", "locked", 3).await;
        tokio::time::sleep(Duration::from_millis(1_000 + later)).await;
        start_family(&engine, "q", "other", 3).await;
        tokio::time::sleep(Duration::from_secs(30)).await;
        let child = engine.result(&run_id("q/0/c"), None).await.unwrap();
        assert_eq!(child.status, RunStatus::Completed, "{what}");
        // Nothing is ahead of the failing ones any more: they are tried again.
        let before = workspaces.log().len();
        tokio::time::sleep(Duration::from_millis(30_000.max(watch * 6))).await;
        assert!(workspaces.log().len() > before + 3, "{what}");
        shut_down(&engine).await;
    }
}

/// Takes five seconds for its only decision.
struct Slow;

#[async_trait]
impl Controller for Slow {
    fn capabilities(&self) -> CapabilitySet {
        CapabilitySet::all()
    }

    async fn decide(&self, _: DecideCall) -> Result<Decision, ErrorObject> {
        tokio::time::sleep(Duration::from_secs(5)).await;
        decided(json!({"type": "finish", "output": 0}))
    }
}

/// Children that did not fail go before one that failed, but not for ever: in an engine whose
/// places are never enough, those that come a minute later wait for it.
#[tokio::test(start_paused = true)]
async fn a_child_that_failed_once_has_its_turn_in_a_busy_engine() {
    // How much later than the end of another child, and the ticks, every second parent comes.
    for shift in [0, 70, 140, 210, 333] {
        let harness = Harness::new();
        let workspaces = Shared::over(&harness);
        workspaces.fail("q/0/c", passing("locked"));
        let child = |controller: &str| json!([{"key": "c", "controller": controller, "input": 0}]);
        let engine = family(&harness, &Thinker::default())
            .watch_ms(250)
            .controller("slow", controller(Slow))
            .controller("busy", controller(parent(child("slow"))))
            .controller("other", controller(parent(child("thinker"))))
            .workspaces(Arc::new(workspaces.clone()))
            .children(ChildSettings::default().with_engine_active(1))
            .build()
            .unwrap();
        let begun = tokio::time::Instant::now();
        start_family(&engine, "q", "other", 1).await;
        for number in 0..3 {
            start_family(&engine, &format!("p{number}"), "busy", 1).await;
        }
        for number in 3.. {
            tokio::time::sleep(Duration::from_millis(5_000 + shift * (number % 2))).await;
            let child = engine.result(&run_id("q/0/c"), None).await.unwrap();
            if child.status == RunStatus::Completed {
                break;
            }
            let waited = begun.elapsed();
            assert!(waited < Duration::from_secs(90), "{shift} ms: {waited:?}");
            start_family(&engine, &format!("p{number}"), "busy", 1).await;
        }
        // Until then the others went first.
        assert!(begun.elapsed() > Duration::from_secs(60), "{shift} ms");
        shut_down(&engine).await;
    }
}

/// Children that did not fail do not wait for one another: a place that becomes free is not kept
/// for one that asked earlier and is gone.
#[tokio::test(start_paused = true)]
async fn a_free_place_is_not_kept_for_a_child_that_is_gone() {
    let harness = Harness::new();
    let thinker = Thinker::default();
    let first = thinker.gates.at("p/0/c");
    let child = json!([{"key": "c", "controller": "thinker", "input": 0}]);
    let engine = family(&harness, &thinker)
        .watch_ms(250)
        .controller("one", controller(parent(child)))
        .children(ChildSettings::default().with_engine_active(1))
        .build()
        .unwrap();
    start_family(&engine, "p", "one", 1).await;
    first.reached().await;
    let gone = start_family(&engine, "q", "one", 1).await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    start_family(&engine, "r", "one", 1).await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    engine.cancel(&gone, None).await.unwrap();
    first.open();
    tokio::time::sleep(Duration::from_secs(1)).await;
    let child = engine.result(&run_id("r/0/c"), None).await.unwrap();
    assert_eq!(child.status, RunStatus::Completed);
    shut_down(&engine).await;
}

/// A child that is cancelled while it is opened is let go at the next renewal of its lease: its
/// place is free for others, its workers are closed, and nobody holds a lease on it.
#[tokio::test]
async fn a_child_cancelled_while_it_is_opened_is_let_go() {
    let harness = Harness::new();
    let workspaces = Shared::over(&harness);
    let workers = Workers::default();
    let slow = workspaces.opens.at("p/0/b");
    let engine = family(&harness, &Thinker::default())
        .workspaces(Arc::new(workspaces.clone()))
        .extensions(Arc::new(workers.clone()))
        .children(ChildSettings::default().with_engine_active(1))
        .build()
        .unwrap();
    let parent = start_family(&engine, "p", "parent", 2).await;
    slow.reached().await;
    engine.cancel(&parent, None).await.unwrap();
    let child = run_id("p/0/b");
    until("the child is cancelled", async || {
        engine.result(&child, None).await.unwrap().status == RunStatus::Cancelled
    })
    .await;
    assert!(workers.is_open(&child));
    until("the child is let go", async || {
        harness.clock.advance(1_000);
        !workers.is_open(&child) && lease(&harness, &child).await.is_none()
    })
    .await;
    let other = start_family(&engine, "q", "parent", 1).await;
    assert_eq!(ended(&engine, &other).await.status, RunStatus::Completed);
    workers.closed().await;
    harness.check.assert_clean();
}

/// Opening a run may take longer than its lease lasts: the lease is renewed meanwhile.
#[tokio::test]
async fn the_lease_is_renewed_while_the_run_is_opened() {
    let harness = Harness::new();
    let workers = Workers::default();
    let thinker = Thinker::default();
    let build = || family(&harness, &thinker).lease_ms(30_000);
    let first = build().build().unwrap();
    let decision = thinker.gates.at("r");
    let run = start_family(&first, "r", "thinker", 1).await;
    decision.reached().await;
    shut_down(&first).await;
    decision.open();

    let gate = workers.opens.at("r");
    let second = build().extensions(Arc::new(workers.clone())).build();
    let second = Arc::new(second.unwrap());
    let resuming = tokio::spawn({
        let (second, run) = (second.clone(), run.clone());
        async move { second.resume(&run).await }
    });
    gate.reached().await;
    let mut expires = lease(&harness, &run).await.unwrap().expires_at_ms;
    let taken = expires;
    while expires < taken + 60_000 {
        harness.clock.advance(10_000);
        let before = expires;
        until("the lease is renewed", async || {
            expires = lease(&harness, &run).await.unwrap().expires_at_ms;
            expires > before
        })
        .await;
    }
    let third = build().build().unwrap();
    let error = third.resume(&run).await.unwrap_err();
    assert_eq!(code(&error), "conflict", "{error}");
    gate.open();
    resuming.await.unwrap().unwrap();
    assert_eq!(ended(&second, &run).await.status, RunStatus::Completed);
    harness.check.assert_clean();
}

/// A process that was stopped while it opened a child finds that another one has the child: it
/// neither drives it nor fails it, whether the open succeeded or not.
#[tokio::test]
async fn a_child_lost_while_it_was_opened_is_left_to_its_new_owner() {
    for failure in [None, Some(ErrorObject::new(ErrorCode::Internal, "gone"))] {
        let harness = Harness::new();
        let workers = Workers::default();
        let gate = workers.opens.at("p/0/b");
        let (stopped, owner) = (Thinker::default(), Thinker::default());
        let first = family(&harness, &stopped)
            .extensions(Arc::new(workers.clone()))
            .build()
            .unwrap();
        let parent = start_family(&first, "p", "parent", 2).await;
        gate.reached().await;
        if let Some(error) = &failure {
            workers.fail("p/0/b", error.clone());
        }

        // For the other process, whose clock went on, the lease has run out.
        let later = ManualClock::new(harness.clock.now_ms() + 60_000);
        let second = family(&harness, &owner)
            .clock(Arc::new(later))
            .build()
            .unwrap();
        let child = run_id("p/0/b");
        let decision = owner.gates.at("p/0/b");
        second.resume(&child).await.unwrap();
        decision.reached().await;
        gate.open();
        // It tries again at each tick, and is refused.
        tokio::time::sleep(MOMENT).await;
        let kept = lease(&harness, &child).await.unwrap();
        assert_eq!(kept.owner, second.owner(), "{failure:?}");
        decision.open();
        assert_eq!(ended(&second, &child).await.status, RunStatus::Completed);
        assert_eq!(ended(&first, &parent).await.status, RunStatus::Completed);
        let asked = stopped.requests();
        assert!(
            asked.iter().all(|(id, _)| !id.starts_with("p/0/b")),
            "{asked:?}"
        );
        harness.check.assert_clean();
    }
}

/// Forks its workspace behind a gate, and keeps what became of it.
#[derive(Clone)]
struct Trial {
    gate: Gate,
    outcomes: Arc<Mutex<Vec<Result<String, ErrorObject>>>>,
}

impl Trial {
    fn new() -> Self {
        Self {
            gate: Gate::new(),
            outcomes: Arc::default(),
        }
    }

    fn outcomes(&self) -> Vec<Result<String, ErrorObject>> {
        self.outcomes.lock().unwrap().clone()
    }

    fn tool(&self) -> FnTool {
        let declaration = spec(json!({"name": "trial", "description": "Forks.",
            "input_schema": {"type": "object"}, "effects": ["fs.read"], "idempotent": true}));
        let trial = self.clone();
        FnTool::new(declaration, move |call: ToolCall, _progress, _cancel| {
            let trial = trial.clone();
            async move {
                trial.gate.pass().await;
                let from = call.workspace.unwrap().id().clone();
                let forked = call.forks.unwrap().fork(&from).await;
                let outcome = forked.map(|fork| fork.id().to_string());
                trial.outcomes.lock().unwrap().push(outcome.clone());
                outcome.map(|fork| ToolOutput::new(json!(fork)))
            }
        })
    }
}

/// A fork replaces what it finds under its identifier. A process that lost its run without
/// noticing yet makes none: the identifier may be that of a fork of the new owner.
#[tokio::test]
async fn an_engine_that_lost_its_run_makes_no_fork() {
    let harness = Harness::new();
    let build = |clock: Arc<ManualClock>, trial: &Trial| {
        // It looks at the store so rarely that only the fork itself can find out.
        let engine = harness.builder().watch_ms(3_600_000).clock(clock);
        let engine = engine.controller("caller", controller(caller("trial")));
        engine.tool(tool(trial.tool())).build().unwrap()
    };
    let (stopped, owner) = (Trial::new(), Trial::new());
    let first = build(harness.clock.clone(), &stopped);
    let workspace = Some(shout_workspace(&all_grants()));
    let params = start_params("r", json!({}), workspace, call_config("trial"));
    let run = first.start(params).await.unwrap().run;
    stopped.gate.reached().await;

    let later = ManualClock::new(harness.clock.now_ms() + 60_000);
    let second = build(Arc::new(later), &owner);
    second.resume(&run).await.unwrap();
    owner.gate.reached().await;
    stopped.gate.open();
    until("the first engine tries to fork", async || {
        !stopped.outcomes().is_empty()
    })
    .await;
    let refused = stopped.outcomes().remove(0).unwrap_err();
    assert_eq!(refused.code, ErrorCode::Conflict, "{refused:?}");
    let fork = "ws_2".parse().unwrap();
    assert!(harness.workspaces.get(&run, &fork).is_none());
    owner.gate.open();
    let result = ended(&second, &run).await;
    assert_eq!(result.output, Some(json!("ws_2")), "{result:?}");
    assert!(harness.workspaces.get(&run, &fork).is_some());
    harness.check.assert_clean();
}

/// A tool may keep the calls it was given. That keeps neither the engine nor its store, which a
/// store on disk would show by its lock, and a fork through such a call is refused.
#[tokio::test]
async fn a_tool_that_keeps_its_call_does_not_keep_the_engine() {
    let harness = Harness::new();
    let kept: Arc<Mutex<Option<ToolCall>>> = Arc::default();
    let declaration = spec(json!({"name": "keep", "description": "Keeps its call.",
        "input_schema": {"type": "object"}, "effects": ["fs.read"], "idempotent": true}));
    let keep = FnTool::new(declaration, {
        let kept = kept.clone();
        move |call: ToolCall, _progress, _cancel| {
            *kept.lock().unwrap() = Some(call);
            async { Ok(ToolOutput::new(json!("kept"))) }
        }
    });
    let view = View::of(&harness);
    let store = Arc::downgrade(&view);
    let engine = harness.builder().store(view as Arc<dyn Store>);
    let engine = engine.controller("caller", controller(caller("keep")));
    let engine = engine.tool(tool(keep)).build().unwrap();
    let workspace = Some(shout_workspace(&all_grants()));
    let params = start_params("r", json!({}), workspace, call_config("keep"));
    let run = engine.start(params).await.unwrap().run;
    assert_eq!(ended(&engine, &run).await.output, Some(json!("kept")));
    shut_down(&engine).await;
    drop(engine);
    until("the store is given back", async || {
        store.strong_count() == 0
    })
    .await;
    let call = kept.lock().unwrap().take().unwrap();
    let from = call.workspace.unwrap().id().clone();
    let refused = call.forks.unwrap().fork(&from).await.map(|_| ());
    assert_eq!(refused.unwrap_err().code, ErrorCode::Internal);
}

/// Calls the tool `late` until it returns the identifier of a fork, waits, and finishes with it.
#[derive(Clone)]
struct Again(Gate);

#[async_trait]
impl Controller for Again {
    fn capabilities(&self) -> CapabilitySet {
        CapabilitySet::all()
    }

    async fn decide(&self, call: DecideCall) -> Result<Decision, ErrorObject> {
        match &call.event {
            ControllerEvent::Tool {
                result: Ok(output), ..
            } if output.value != Value::Null => {
                self.0.pass().await;
                decided(json!({"type": "finish", "output": output.value}))
            }
            _ => decided(json!({"type": "tool", "name": "late", "args": {}})),
        }
    }
}

/// The calls of a run allocate the same identifier for their first fork until one of them has
/// recorded it. A call that is over makes none, whether it passed its deadline and is winding
/// down or returned and left its forks to somebody: it would replace that of a later call.
#[tokio::test]
async fn a_call_that_is_over_makes_no_fork() {
    for returns in [false, true] {
        let harness = Harness::new();
        let begun = Gate::new();
        let kept: Arc<Mutex<Option<ToolCall>>> = Arc::default();
        let declaration = spec(json!({"name": "late", "description": "Forks.",
            "input_schema": {"type": "object"}, "effects": ["fs.read"], "idempotent": true}));
        let late = FnTool::new(declaration, {
            let (begun, kept) = (begun.clone(), kept.clone());
            move |call: ToolCall, _progress, _cancel| {
                let (begun, kept) = (begun.clone(), kept.clone());
                async move {
                    if begun.arrive() == 1 {
                        *kept.lock().unwrap() = Some(call);
                        if !returns {
                            std::future::pending::<()>().await;
                        }
                        return Ok(ToolOutput::new(Value::Null));
                    }
                    let from = call.workspace.unwrap().id().clone();
                    let fork = call.forks.unwrap().fork(&from).await?;
                    fork.write("shout.py", Some(b"mine\n".to_vec())).await?;
                    Ok(ToolOutput::new(json!(fork.id())))
                }
            }
        });
        let forked = Gate::new();
        let engine = harness
            .builder()
            .controller("caller", controller(Again(forked.clone())))
            .tool(tool(late))
            .build()
            .unwrap();
        let mut config = call_config("late");
        config.deadlines = serde_json::from_value(json!({"tool_ms": 1_000})).unwrap();
        let workspace = Some(shout_workspace(&all_grants()));
        let params = start_params("r", json!({}), workspace, config);
        let run = engine.start(params).await.unwrap().run;
        begun.reached().await;
        if !returns {
            harness.clock.advance(2_000);
        }
        forked.reached().await;
        let call = kept.lock().unwrap().take().unwrap();
        let from = call.workspace.unwrap().id().clone();
        let refused = call.forks.unwrap().fork(&from).await.map(|_| ());
        assert_eq!(refused.unwrap_err().code, ErrorCode::Internal);
        forked.open();
        let output = ended(&engine, &run).await.output;
        assert_eq!(output, Some(json!("ws_2")), "{returns}");
        let fork = harness.workspaces.get(&run, &"ws_2".parse().unwrap());
        let content = fork.unwrap().read("shout.py").await.unwrap();
        assert_eq!(content.as_deref(), Some(&b"mine\n"[..]), "{returns}");
        harness.check.assert_clean();
    }
}

// ---------------------------------------------------------------------------------------------
// Calls that are still ending

/// Pays when its gate opens, whether it was told to stop or not (a request that was sent already),
/// and says of an earlier call whether it paid.
#[derive(Clone)]
struct Pay {
    gate: Gate,
    /// The thread waits, so that not even an abort ends the call.
    blocking: bool,
    running: Arc<AtomicUsize>,
    /// Calls that ended without paying.
    aborted: Arc<AtomicUsize>,
    paid: Arc<AtomicUsize>,
    asked: Arc<AtomicUsize>,
}

impl Pay {
    fn new(blocking: bool) -> Self {
        Self {
            gate: Gate::new(),
            blocking,
            running: Arc::default(),
            aborted: Arc::default(),
            paid: Arc::default(),
            asked: Arc::default(),
        }
    }

    fn paid(&self) -> usize {
        self.paid.load(Ordering::SeqCst)
    }

    fn asked(&self) -> usize {
        self.asked.load(Ordering::SeqCst)
    }

    fn aborted(&self) -> usize {
        self.aborted.load(Ordering::SeqCst)
    }

    /// Whether a call goes on. One that was told to stop has a second of real time: on a machine
    /// that stands still for longer, it is aborted before the test lets it pay.
    fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst) > 0
    }
}

/// Counts a call until it returns or is aborted.
struct Running {
    running: Arc<AtomicUsize>,
    aborted: Arc<AtomicUsize>,
    paid: bool,
}

impl Drop for Running {
    fn drop(&mut self) {
        let aborted = usize::from(!self.paid);
        self.aborted.fetch_add(aborted, Ordering::SeqCst);
        self.running.fetch_sub(1, Ordering::SeqCst);
    }
}

#[async_trait]
impl Tool for Pay {
    fn spec(&self) -> ToolSpec {
        spec(
            json!({"name": "pay", "description": "Pays.", "input_schema": {"type": "object"},
            "effects": ["fs.write"], "idempotent": false}),
        )
    }

    async fn invoke(
        &self,
        _call: ToolCall,
        _progress: ProgressSink,
        _cancel: CancelToken,
    ) -> Result<ToolOutput, ErrorObject> {
        self.running.fetch_add(1, Ordering::SeqCst);
        let mut running = Running {
            running: self.running.clone(),
            aborted: self.aborted.clone(),
            paid: false,
        };
        if self.blocking {
            let place = self.gate.arrive();
            tokio::task::block_in_place(|| {
                while *self.gate.passing.borrow() < place {
                    std::thread::sleep(Duration::from_millis(5));
                }
            });
        } else {
            self.gate.pass().await;
        }
        self.paid.fetch_add(1, Ordering::SeqCst);
        running.paid = true;
        Ok(ToolOutput::new(json!("paid")))
    }

    async fn reconcile(&self, _call: ToolCall) -> Reconciliation {
        self.asked.fetch_add(1, Ordering::SeqCst);
        match self.paid() {
            0 => Reconciliation::NotApplied,
            _ => Reconciliation::Applied(ToolOutput::new(json!("paid"))),
        }
    }
}

fn paying(harness: &Harness, store: Arc<dyn Store>, pay: &Pay) -> Arc<Engine> {
    paying_in(harness, store, pay, harness.workspaces.clone())
}

fn paying_in(
    harness: &Harness,
    store: Arc<dyn Store>,
    pay: &Pay,
    workspaces: Arc<dyn WorkspaceProvider>,
) -> Arc<Engine> {
    let engine = harness
        .builder()
        .store(store)
        .workspaces(workspaces)
        .controller("caller", controller(caller("pay")))
        .tool(tool(pay.clone()))
        .build();
    Arc::new(engine.unwrap())
}

/// Start a run whose call has begun and does not end.
async fn start_paying(engine: &Engine, pay: &Pay) -> RunId {
    let workspace = Some(shout_workspace(&all_grants()));
    let params = start_params("pays", json!({}), workspace, call_config("pay"));
    let run = engine.start(params).await.unwrap().run;
    pay.gate.reached().await;
    run
}

/// The store is away for a moment in which the host signals the run: the engine gives the run up,
/// tells its call to stop and recovers the run as soon as the store is back.
async fn interrupt(engine: &Engine, view: &View, run: &RunId) {
    view.set_down(true);
    engine.signal(run, json!("hi")).await.unwrap_err();
    view.set_down(false);
}

/// The run is recovered while the call it was interrupted in still goes on: the tool is asked
/// about the call once it has ended, and the call is not made again.
#[tokio::test]
async fn a_call_that_is_still_ending_is_not_repeated() {
    let harness = Harness::new();
    let view = View::of(&harness);
    let pay = Pay::new(false);
    let engine = paying(&harness, view.clone(), &pay);
    let run = start_paying(&engine, &pay).await;
    interrupt(&engine, &view, &run).await;
    wait_for_events(&engine, &run, |events| count(events, "run.resumed") == 1).await;
    tokio::time::sleep(MOMENT).await;
    let asked = pay.asked();
    pay.gate.open();
    let result = ended(&engine, &run).await;
    if pay.aborted() > 0 {
        // The machine stood still for longer than the call had to end: this run tells nothing.
        return;
    }
    assert_eq!(asked, 0);
    assert_eq!(result.output, Some(json!("paid")), "{result:?}");
    assert_eq!((pay.asked(), pay.paid()), (1, 1));
    let events = all_events(&engine, &run).await;
    assert_eq!(count(&events, "tool.started"), 1, "{:?}", types(&events));
    harness.check.assert_clean();
}

/// The recovery of a run whose call is still ending is given up, because the engine shuts down or
/// because it fails for a moment: the run is given up only when the call has ended, so that the
/// next engine does not find that nothing was paid while the call goes on.
#[tokio::test]
async fn a_recovery_that_is_given_up_keeps_the_run_while_its_call_is_ending() {
    for shuts_down in [true, false] {
        let harness = Harness::new();
        let view = View::of(&harness);
        let workspaces = Shared::over(&harness);
        let pay = Pay::new(false);
        let provider = Arc::new(workspaces.clone());
        let engine = paying_in(&harness, view.clone(), &pay, provider);
        let run = start_paying(&engine, &pay).await;
        let reopening = workspaces.opens.at("pays");
        interrupt(&engine, &view, &run).await;
        reopening.reached().await;
        let stopping = match shuts_down {
            true => Some(tokio::spawn({
                let engine = engine.clone();
                async move { shut_down(&engine).await }
            })),
            false => {
                for _ in 0..1_000 {
                    workspaces.fail("pays", passing("locked for a moment"));
                }
                reopening.open();
                None
            }
        };
        let other = paying(&harness, Arc::new(harness.store.clone()), &pay);
        until("the other engine has the run", async || {
            other.resume(&run).await.is_ok()
        })
        .await;
        // The call had a second to end, and was aborted.
        assert_eq!(pay.aborted(), 1, "{shuts_down}");
        pay.gate.open();
        let result = ended(&other, &run).await;
        assert_eq!(result.output, Some(json!("paid")), "{result:?}");
        assert_eq!(pay.paid(), 1, "{shuts_down}");
        if let Some(stopping) = stopping {
            stopping.await.unwrap();
        }
        shut_down(&engine).await;
        harness.check.assert_clean();
    }
}

/// A call that goes on although it was aborted leaves its outcome unknown: the tool is not asked,
/// since it could only say that nothing has happened yet.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_call_that_does_not_end_has_an_unknown_outcome() {
    let harness = Harness::new();
    let view = View::of(&harness);
    let pay = Pay::new(true);
    let _opened = pay.gate.open_at_the_end();
    let engine = paying(&harness, view.clone(), &pay);
    let run = start_paying(&engine, &pay).await;
    interrupt(&engine, &view, &run).await;
    let output = ended(&engine, &run).await.output.unwrap();
    assert_eq!(output["code"], "unknown_outcome", "{output}");
    assert_eq!((pay.asked(), pay.paid()), (0, 0));
    harness.check.assert_clean();
}

// ---------------------------------------------------------------------------------------------
// Panics

/// Whatever panics while a run is opened, its workers or its workspaces, nothing of the run stays
/// open, and nothing is closed that was not open. A child is failed: it would be opened again at
/// every tick, and its parent would wait for it.
#[tokio::test]
async fn a_panic_while_a_run_is_opened_leaves_nothing_open() {
    for in_workers in [true, false] {
        let harness = Harness::new();
        let thinker = Thinker::default();
        let build = |broken: Option<&'static str>| {
            let workers = Workers {
                broken: broken.filter(|_| in_workers),
                ..Workers::default()
            };
            let workspaces = Shared {
                broken: broken.filter(|_| !in_workers),
                ..Shared::over(&harness)
            };
            let engine = family(&harness, &thinker)
                .workspaces(Arc::new(workspaces))
                .extensions(Arc::new(workers.clone()));
            (Arc::new(engine.build().unwrap()), workers)
        };

        let (engine, workers) = build(Some("p/0/b"));
        let parent = start_family(&engine, "p", "parent", 2).await;
        assert_eq!(ended(&engine, &parent).await.status, RunStatus::Completed);
        let child = engine.result(&run_id("p/0/b"), None).await.unwrap();
        assert_eq!(child.status, RunStatus::Failed, "{child:?}");
        assert_eq!(child.error.unwrap().code, ErrorCode::Internal);
        workers.closed().await;

        let (engine, workers) = build(Some("never"));
        let starting = engine.start(family_params("never", "thinker", 1));
        let error = starting.await.unwrap_err();
        assert_eq!(code(&error), "internal", "{error}");
        workers.closed().await;

        let decision = thinker.gates.at("r");
        let (first, _) = build(None);
        let run = start_family(&first, "r", "thinker", 1).await;
        decision.reached().await;
        shut_down(&first).await;
        let (engine, workers) = build(Some("r"));
        let error = engine.resume(&run).await.unwrap_err();
        assert_eq!(code(&error), "internal", "{error}");
        assert_eq!(lease(&harness, &run).await, None);
        workers.closed().await;
        harness.check.assert_clean();
    }
}

// ---------------------------------------------------------------------------------------------
// Signals to a child that is being admitted

/// The signal is recorded before the child is activated, or the child is active and gets it like
/// any run: the engine does not commit it under its own feet.
#[tokio::test]
async fn a_signal_to_a_child_being_admitted_precedes_its_activation() {
    let harness = Harness::new();
    let view = View::of(&harness);
    let thinker = Thinker::default();
    let children = json!([
        {"key": "a", "controller": "asker", "input": 0},
        {"key": "b", "controller": "thinker", "input": 1}
    ]);
    let engine = family(&harness, &thinker)
        .store(view.clone())
        .controller("mixed", controller(parent(children)))
        .build();
    let engine = Arc::new(engine.unwrap());
    let parent = start_family(&engine, "p", "mixed", 1).await;
    let (a, b) = (run_id("p/0/a"), run_id("p/0/b"));
    let waiting = async || engine.result(&a, None).await;
    until("the first child asks", async || {
        waiting()
            .await
            .is_ok_and(|child| child.status == RunStatus::AwaitingInput)
    })
    .await;

    let commit = view.commits.at("p/0/b");
    let signalling = tokio::spawn({
        let (engine, b) = (engine.clone(), b.clone());
        async move { engine.signal(&b, json!("hello")).await }
    });
    commit.reached().await;
    // The first child ends, and the second one is admitted, while its signal is committed.
    let answer = ResolveResponse::Input(InputResponse::new(json!("yes")));
    let request = waiting().await.unwrap().pending[0].id().clone();
    engine.resolve(&a, &request, answer).await.unwrap();
    until("the second child is admitted", async || {
        let record = harness.store.load(&parent).await.unwrap().unwrap().record;
        record["children"][1]["state"] == "admitted"
    })
    .await;
    tokio::time::sleep(MOMENT).await;
    assert_eq!(thinker.requests(), []);
    commit.open();
    signalling.await.unwrap().unwrap();
    assert_eq!(ended(&engine, &b).await.output, Some(json!(["hello"])));
    assert_eq!(ended(&engine, &parent).await.status, RunStatus::Completed);
    let asked = [("p/0/b/0".to_owned(), vec![json!("hello")])];
    assert_eq!(thinker.requests(), asked);
    harness.check.assert_clean();
}

// ---------------------------------------------------------------------------------------------
// Who asked for the run

tokio::task_local! {
    /// Where a host operation came from.
    static ORIGIN: &'static str;
}

/// What was asked for, for which run, and by an operation from where.
type Seen = (&'static str, String, Option<&'static str>);

/// Extensions that look where the operation came from that needs them.
#[derive(Clone, Default)]
struct Origins {
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Origins {
    fn see(&self, asked: &'static str, run: RunInfo<'_>) {
        let origin = ORIGIN.try_with(|origin| *origin).ok();
        let run = run.run.to_string();
        self.seen.lock().unwrap().push((asked, run, origin));
    }
}

#[async_trait]
impl Extensions for Origins {
    async fn open(&self, run: RunInfo<'_>) -> Result<(), ErrorObject> {
        self.see("open", run);
        // The rest is polled another time.
        tokio::task::yield_now().await;
        self.see("opened", run);
        Ok(())
    }

    async fn controller(
        &self,
        run: RunInfo<'_>,
    ) -> Result<Option<Arc<dyn Controller>>, ErrorObject> {
        self.see("controller", run);
        Ok(None)
    }
}

/// A resolver may serve a run by where the operation came from that recovers it, which the host
/// has in a value local to its task.
#[tokio::test]
async fn extensions_are_opened_on_the_task_that_asks_for_the_run() {
    let harness = Harness::new();
    let thinker = Thinker::default();
    let gates = ["r1", "r2"].map(|run| thinker.gates.at(run));
    let first = family(&harness, &thinker).build().unwrap();
    for (run, gate) in ["r1", "r2"].iter().zip(&gates) {
        start_family(&first, run, "thinker", 1).await;
        gate.reached().await;
    }
    shut_down(&first).await;
    gates.iter().for_each(Gate::open);

    let origins = Origins::default();
    let engine = family(&harness, &thinker).extensions(Arc::new(origins.clone()));
    let engine = engine.build().unwrap();
    let (r1, r2) = (run_id("r1"), run_id("r2"));
    ORIGIN.scope("one", engine.resume(&r1)).await.unwrap();
    let resumed = ORIGIN.scope("all", engine.recover_all()).await.unwrap();
    assert!(resumed.contains(&r2), "{resumed:?}");
    let seen = origins.seen.lock().unwrap().clone();
    for (run, origin) in [("r1", "one"), ("r2", "all")] {
        let of_run = seen.iter().filter(|(_, seen, _)| seen == run);
        let of_run: Vec<_> = of_run.map(|(asked, _, origin)| (*asked, *origin)).collect();
        let expected = ["open", "opened", "controller"].map(|asked| (asked, Some(origin)));
        assert_eq!(of_run, expected, "{run}");
        assert_eq!(
            ended(&engine, &run_id(run)).await.status,
            RunStatus::Completed
        );
    }
    harness.check.assert_clean();
}

/// The host stops waiting while the run is being opened: the run is given back, with everything
/// that was opened for it, and can be resumed at once, here or elsewhere.
#[tokio::test]
async fn a_resume_nobody_waits_for_gives_the_run_back() {
    for held in ["workers", "workspace"] {
        let harness = Harness::new();
        let thinker = Thinker::default();
        let decision = thinker.gates.at("r");
        let first = family(&harness, &thinker).build().unwrap();
        let run = start_family(&first, "r", "thinker", 1).await;
        decision.reached().await;
        shut_down(&first).await;
        decision.open();

        let workspaces = Shared::over(&harness);
        let workers = Workers::default();
        let gates = if held == "workers" {
            &workers.opens
        } else {
            &workspaces.opens
        };
        let gate = gates.at("r");
        let engine = family(&harness, &thinker)
            .workspaces(Arc::new(workspaces.clone()))
            .extensions(Arc::new(workers.clone()))
            .build();
        let engine = Arc::new(engine.unwrap());
        let resuming = tokio::spawn({
            let (engine, run) = (engine.clone(), run.clone());
            async move { engine.resume(&run).await }
        });
        gate.reached().await;
        assert!(lease(&harness, &run).await.is_some(), "{held}");
        resuming.abort();
        until("the run is given back", async || {
            lease(&harness, &run).await.is_none()
        })
        .await;
        workers.closed().await;
        gate.open();
        engine.resume(&run).await.unwrap();
        assert_eq!(ended(&engine, &run).await.status, RunStatus::Completed);
        harness.check.assert_clean();
    }
}

/// Why a run was not recovered is known to whoever asked, and one that failed for a passing reason
/// can be tried again.
#[tokio::test]
async fn a_recovery_says_why_a_run_is_not_active() {
    let harness = Harness::new();
    let thinker = Thinker::default();
    let first = family(&harness, &thinker).build().unwrap();
    for run in ["locked", "broken", "fine"] {
        let gate = thinker.gates.at(run);
        start_family(&first, run, "thinker", 1).await;
        gate.reached().await;
    }
    shut_down(&first).await;

    let workspaces = Shared::over(&harness);
    workspaces.fail("locked", passing("the workspace is locked"));
    workspaces.fail("broken", ErrorObject::new(ErrorCode::Internal, "no root"));
    let engine = family(&harness, &Thinker::default())
        .workspaces(Arc::new(workspaces))
        .build()
        .unwrap();
    let outcomes: HashMap<String, _> = engine
        .recover_each()
        .await
        .unwrap()
        .into_iter()
        .map(|(run, outcome)| (run.to_string(), outcome))
        .collect();
    assert_eq!(outcomes.len(), 3, "{outcomes:?}");
    assert!(matches!(outcomes["fine"], Ok(true)), "{outcomes:?}");
    for (run, retryable) in [("locked", true), ("broken", false)] {
        let error = outcomes[run].as_ref().unwrap_err();
        assert_eq!(error.object().is_retryable(), retryable, "{run}: {error}");
        assert_eq!(lease(&harness, &run_id(run)).await, None, "{run}");
    }
    let locked = engine.resume(&run_id("locked")).await.unwrap().run;
    assert_eq!(ended(&engine, &locked).await.status, RunStatus::Completed);
    harness.check.assert_clean();
}

// ---------------------------------------------------------------------------------------------
// What a shutdown finds

/// A run that was being started: the host is told, everything that was open is given back, and no
/// run is created.
#[tokio::test]
async fn a_shutdown_gives_up_the_start_it_meets() {
    for held in ["workers", "workspace"] {
        let harness = Harness::new();
        let workspaces = Shared::over(&harness);
        let workers = Workers::default();
        let gates = match held {
            "workers" => &workers.opens,
            _ => &workspaces.opens,
        };
        let gate = gates.at("r");
        let engine = patching(&harness, &workspaces, &workers).build().unwrap();
        let engine = Arc::new(engine);
        let starting = tokio::spawn({
            let engine = engine.clone();
            async move { start_patching(&engine, "r").await }
        });
        gate.reached().await;
        shut_down(&engine).await;
        let error = starting.await.unwrap().unwrap_err();
        assert!(error.to_string().contains("shut down"), "{held}: {error}");
        workers.closed().await;
        gate.open();
        assert!(harness.store.runs().await.unwrap().is_empty(), "{held}");
        harness.check.assert_clean();
    }
}

/// A run that was being created: `shutdown` waits until the store has answered. The run is left
/// in the store without a lease, the host is told so, and another engine resumes it at once.
#[tokio::test]
async fn a_shutdown_leaves_the_run_that_was_being_created_to_be_resumed() {
    let harness = Harness::new();
    let workspaces = Shared::over(&harness);
    let workers = Workers::default();
    let view = View::of(&harness);
    let gate = view.creates.at("r");
    let engine = patching(&harness, &workspaces, &workers)
        .store(view.clone())
        .build();
    let engine = Arc::new(engine.unwrap());
    let starting = tokio::spawn({
        let engine = engine.clone();
        async move { start_patching(&engine, "r").await }
    });
    gate.reached().await;
    let stopping = tokio::spawn({
        let engine = engine.clone();
        async move { shut_down(&engine).await }
    });
    tokio::time::sleep(MOMENT).await;
    assert!(!stopping.is_finished(), "the run may be created any time");
    gate.open();
    stopping.await.unwrap();
    let run = run_id("r");
    assert_eq!(lease(&harness, &run).await, None);
    let error = starting.await.unwrap().unwrap_err();
    assert_eq!(code(&error), "internal", "{error}");
    assert!(error.to_string().contains("left to be resumed"), "{error}");
    workers.closed().await;
    let other = patching(&harness, &workspaces, &Workers::default())
        .build()
        .unwrap();
    other.resume(&run).await.unwrap();
    assert_eq!(ended(&other, &run).await.status, RunStatus::Completed);
    harness.check.assert_clean();
}

/// A child that was being activated: its lease is given up and its extensions are closed, whatever
/// it waited for.
#[tokio::test]
async fn a_shutdown_gives_up_the_child_it_was_activating() {
    for held in ["workers", "workspace"] {
        let harness = Harness::new();
        let workspaces = Shared::over(&harness);
        let workers = Workers::default();
        let gates = if held == "workers" {
            &workers.opens
        } else {
            &workspaces.opens
        };
        let gate = gates.at("p/0/b");
        let engine = family(&harness, &Thinker::default())
            .workspaces(Arc::new(workspaces.clone()))
            .extensions(Arc::new(workers.clone()))
            .build()
            .unwrap();
        start_family(&engine, "p", "parent", 2).await;
        gate.reached().await;
        shut_down(&engine).await;
        let child = run_id("p/0/b");
        assert_eq!(lease(&harness, &child).await, None, "{held}");
        workers.closed().await;
        gate.open();
        let other = family(&harness, &Thinker::default()).build().unwrap();
        other.resume(&child).await.unwrap();
        assert_eq!(ended(&other, &child).await.status, RunStatus::Completed);
        harness.check.assert_clean();
    }
}

/// A run that a host resumes: the operation fails, and nothing is kept of the run.
#[tokio::test]
async fn a_shutdown_gives_up_the_run_a_host_resumes() {
    let harness = Harness::new();
    let thinker = Thinker::default();
    let decision = thinker.gates.at("r");
    let first = family(&harness, &thinker).build().unwrap();
    let run = start_family(&first, "r", "thinker", 1).await;
    decision.reached().await;
    shut_down(&first).await;
    decision.open();

    let workspaces = Shared::over(&harness);
    let workers = Workers::default();
    let gate = workspaces.opens.at("r");
    let engine = family(&harness, &thinker)
        .workspaces(Arc::new(workspaces.clone()))
        .extensions(Arc::new(workers.clone()))
        .build();
    let engine = Arc::new(engine.unwrap());
    let resuming = tokio::spawn({
        let (engine, run) = (engine.clone(), run.clone());
        async move { engine.resume(&run).await }
    });
    gate.reached().await;
    shut_down(&engine).await;
    assert_eq!(lease(&harness, &run).await, None);
    let error = resuming.await.unwrap().unwrap_err();
    assert!(error.to_string().contains("shut down"), "{error}");
    workers.closed().await;
    harness.check.assert_clean();
}

/// A store that does not answer does not keep the engine from shutting down: the start that waits
/// for it is dropped there, so nothing of the engine creates the run afterwards.
#[tokio::test]
async fn a_shutdown_drops_the_start_that_waits_for_the_store() {
    let harness = Harness::new();
    let workspaces = Shared::over(&harness);
    let workers = Workers::default();
    let view = View::of(&harness);
    let gate = view.creates.at("r");
    let engine = patching(&harness, &workspaces, &workers)
        .store(view.clone())
        .build();
    let engine = Arc::new(engine.unwrap());
    let starting = tokio::spawn({
        let engine = engine.clone();
        async move { start_patching(&engine, "r").await }
    });
    gate.reached().await;
    shut_down(&engine).await;
    let given_up = tokio::time::timeout(Duration::from_secs(20), starting).await;
    let error = given_up
        .expect("the start is dropped")
        .unwrap()
        .unwrap_err();
    assert!(error.to_string().contains("shut down"), "{error}");
    workers.closed().await;
    gate.open();
    tokio::time::sleep(MOMENT).await;
    assert!(harness.store.runs().await.unwrap().is_empty());
    harness.check.assert_clean();
}

/// A host that awaits `shutdown` while it has an operation at work that it does not poll meanwhile
/// (the other branch of a `select!`, say): the shutdown does not wait for it for ever, whether it
/// opens a run or holds one that is active.
#[tokio::test]
async fn a_shutdown_does_not_wait_for_an_operation_nobody_polls() {
    let harness = Harness::new();
    let view = View::of(&harness);
    let workspaces = Shared::over(&harness);
    let gate = workspaces.opens.at("r");
    let commits = view.commits.at("asked");
    let engine = family(&harness, &Thinker::default())
        .store(view.clone())
        .workspaces(Arc::new(workspaces.clone()))
        .build();
    let engine = engine.unwrap();
    commits.let_one_pass();
    let asked = start_family(&engine, "asked", "asker", 1).await;
    until("the run asks", async || {
        engine.result(&asked, None).await.unwrap().status == RunStatus::AwaitingInput
    })
    .await;
    let request = engine.pending(&asked).await.unwrap()[0].id().clone();
    let answer = ResolveResponse::Input(InputResponse::new(json!("yes")));
    let mut resolving = std::pin::pin!(engine.resolve(&asked, &request, answer));
    let workspace = Some(shout_workspace(&all_grants()));
    let params = start_params("r", json!({}), workspace, family_config("thinker", 1));
    let mut starting = std::pin::pin!(engine.start(params));
    tokio::select! {
        biased;
        _ = &mut resolving => panic!("its commit is held"),
        _ = &mut starting => panic!("its workspace is held"),
        _ = async { tokio::join!(commits.reached_by(2), gate.reached()) } => {}
    }
    shut_down(&engine).await;
    // Polled again, both see that the engine has shut down.
    commits.open();
    gate.open();
    let error = starting.await.unwrap_err();
    assert!(error.to_string().contains("shut down"), "{error}");
    assert_eq!(
        harness.store.runs().await.unwrap(),
        std::slice::from_ref(&asked)
    );
    let _ = resolving.await;
    harness.check.assert_clean();
}

/// A run that waits to be recovered after the store was away, and the call it was interrupted in:
/// the lease is given up once the call has ended, so that no other engine makes the call again.
#[tokio::test]
async fn a_shutdown_gives_a_lease_up_after_the_calls_of_the_run() {
    for interrupted in [false, true] {
        let harness = Harness::new();
        let view = View::of(&harness);
        let pay = Pay::new(false);
        let engine = paying(&harness, view.clone(), &pay);
        let run = start_paying(&engine, &pay).await;
        if interrupted {
            interrupt(&engine, &view, &run).await;
        }
        let stopping = tokio::spawn({
            let engine = engine.clone();
            async move { shut_down(&engine).await }
        });
        tokio::time::sleep(MOMENT).await;
        let kept = lease(&harness, &run).await;
        assert!(kept.is_some() || !pay.is_running(), "{interrupted}");
        pay.gate.open();
        stopping.await.unwrap();
        assert_eq!(lease(&harness, &run).await, None, "{interrupted}");

        let other = paying(&harness, Arc::new(harness.store.clone()), &pay);
        other.resume(&run).await.unwrap();
        let result = ended(&other, &run).await;
        assert_eq!(result.output, Some(json!("paid")), "{result:?}");
        assert_eq!(pay.paid(), 1, "{interrupted}");
        harness.check.assert_clean();
    }
}

/// The lease of a run whose call cannot be ended is left to run out.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_shutdown_keeps_the_lease_of_a_call_that_does_not_end() {
    let harness = Harness::new();
    let pay = Pay::new(true);
    let _opened = pay.gate.open_at_the_end();
    let engine = paying(&harness, Arc::new(harness.store.clone()), &pay);
    let run = start_paying(&engine, &pay).await;
    shut_down(&engine).await;
    assert_eq!(pay.paid(), 0);
    assert!(lease(&harness, &run).await.is_some());
    harness.check.assert_clean();
}

/// A host operation that waited for its turn and finds the engine shut down gives the lease up
/// itself: the run is not active any more when the shutdown comes to it.
#[tokio::test]
async fn a_host_operation_that_meets_the_shutdown_gives_the_lease_up() {
    let harness = Harness::new();
    let view = View::of(&harness);
    let thinker = Thinker::default();
    thinker.gates.at("r");
    let engine = family(&harness, &thinker).store(view.clone()).build();
    let engine = Arc::new(engine.unwrap());
    let run = start_family(&engine, "r", "thinker", 1).await;
    thinker.gates.at("r").reached().await;
    let commit = view.commits.at("r");
    let signal = |input: &str| {
        let (engine, run, input) = (engine.clone(), run.clone(), json!(input));
        tokio::spawn(async move { engine.signal(&run, input).await })
    };
    // A signal reads the run and then changes it, and waits for the run's lock both times. The
    // third one has read it when the second one is being committed, and is the next to have it.
    let first = signal("one");
    commit.reached().await;
    let (second, third) = (signal("two"), signal("three"));
    tokio::time::sleep(MOMENT).await;
    commit.let_one_pass();
    first.await.unwrap().unwrap();
    commit.reached_by(2).await;
    tokio::time::sleep(MOMENT).await;
    let stopping = tokio::spawn({
        let engine = engine.clone();
        async move { shut_down(&engine).await }
    });
    tokio::time::sleep(MOMENT).await;
    commit.open();
    second.await.unwrap().unwrap();
    third.await.unwrap().unwrap_err();
    stopping.await.unwrap();
    assert_eq!(lease(&harness, &run).await, None);
    harness.check.assert_clean();
}

/// The store takes no lease back any more. The shutdown asks it once, not once for each run, and
/// ends all the same.
#[tokio::test]
async fn a_shutdown_does_not_wait_for_a_store_that_takes_no_lease_back() {
    let harness = Harness::new();
    let view = View::of(&harness);
    let thinker = Thinker::default();
    let engine = family(&harness, &thinker).store(view.clone()).build();
    let engine = engine.unwrap();
    let runs = ["r1", "r2", "r3"];
    for run in runs {
        let decision = thinker.gates.at(run);
        start_family(&engine, run, "thinker", 1).await;
        decision.reached().await;
    }
    let releases = runs.map(|run| view.releases.at(run));
    shut_down(&engine).await;
    let asked: usize = releases.iter().map(Gate::count).sum();
    assert_eq!(asked, 1);
    harness.check.assert_clean();
}

/// A call that cannot be ended keeps the lease of its own run only.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_shutdown_gives_up_the_other_leases_beside_a_call_that_does_not_end() {
    let harness = Harness::new();
    let pay = Pay::new(true);
    let _opened = pay.gate.open_at_the_end();
    let thinker = Thinker::default();
    let engine = family(&harness, &thinker)
        .store(View::of(&harness))
        .controller("caller", controller(caller("pay")))
        .tool(tool(pay.clone()))
        .build()
        .unwrap();
    let blocked = start_paying(&engine, &pay).await;
    let mut others = Vec::new();
    for index in 0..8 {
        let name = format!("r{index}");
        let decision = thinker.gates.at(&name);
        others.push(start_family(&engine, &name, "thinker", 1).await);
        decision.reached().await;
    }
    shut_down(&engine).await;
    assert!(lease(&harness, &blocked).await.is_some());
    for run in &others {
        assert_eq!(lease(&harness, run).await, None, "{run}");
    }
    harness.check.assert_clean();
}

/// Whoever still holds the engine after its shutdown cannot change a run with it: another one may
/// have the run by then.
#[tokio::test]
async fn an_engine_that_was_shut_down_changes_no_run() {
    let harness = Harness::new();
    let thinker = Thinker::default();
    let decision = thinker.gates.at("r");
    let engine = family(&harness, &thinker).build().unwrap();
    let run = start_family(&engine, "r", "thinker", 1).await;
    decision.reached().await;
    shut_down(&engine).await;
    let before = harness.store.head(&run).await.unwrap();
    let refused = [
        engine.cancel(&run, None).await.map(|_| ()),
        engine.resume(&run).await.map(|_| ()),
        engine.signal(&run, json!("hi")).await.map(|_| ()),
    ];
    for refused in refused {
        let error = refused.unwrap_err();
        assert!(error.to_string().contains("shut down"), "{error}");
    }
    assert_eq!(harness.store.head(&run).await.unwrap(), before);
    harness.check.assert_clean();
}

/// A cancel that is at work when its engine shuts down has ended when the shutdown returns, as one
/// of an active run does here, or changes nothing any more: it does not cancel the run under the
/// engine that has it next.
#[tokio::test(start_paused = true)]
async fn a_cancel_that_meets_the_shutdown_ends_with_it() {
    let harness = Harness::new();
    let thinker = Thinker::default();
    let next = family(&harness, &thinker).build().unwrap();
    for (run, active) in [("stored", false), ("active", true)] {
        // It waits for the workspace of the run, for its partial result, or for a signal that is
        // being committed.
        let view = View::of(&harness);
        let workspaces = Shared::over(&harness);
        let old = family(&harness, &thinker)
            .store(view.clone())
            .workspaces(Arc::new(workspaces.clone()))
            .build();
        let old = Arc::new(old.unwrap());
        let decision = thinker.gates.at(run);
        let first = family(&harness, &thinker).build().unwrap();
        let id = start_family(if active { &old } else { &first }, run, "thinker", 1).await;
        decision.reached().await;
        shut_down(&first).await;
        let opens = workspaces.opens.at(run);
        let commits = view.commits.at(run);
        let signalling = active.then(|| {
            let (old, id) = (old.clone(), id.clone());
            tokio::spawn(async move { old.signal(&id, json!("hi")).await })
        });
        if active {
            commits.reached().await;
        }
        let cancelling = tokio::spawn({
            let (old, id) = (old.clone(), id.clone());
            async move { old.cancel(&id, None).await }
        });
        if !active {
            opens.reached().await;
        }
        tokio::time::sleep(MOMENT).await;
        let stopping = tokio::spawn({
            let old = old.clone();
            async move { shut_down(&old).await }
        });
        tokio::time::sleep(MOMENT).await;
        commits.open();
        if let Some(signalling) = signalling {
            let _ = signalling.await.unwrap();
        }
        stopping.await.unwrap();
        if active {
            // What it waited for has come in time.
            let cancelled = cancelling.await.unwrap().unwrap();
            assert_eq!(cancelled.status, RunStatus::Cancelled);
            assert_eq!(lease(&harness, &id).await, None);
            continue;
        }

        next.resume(&id).await.unwrap();
        decision.reached_by(2).await;
        opens.open();
        let error = cancelling.await.unwrap().unwrap_err();
        assert!(error.to_string().contains("shut down"), "{error}");
        let head = harness.store.head(&id).await.unwrap().unwrap();
        assert_eq!(head.status, Some(RunStatus::Running), "{run}");
        decision.open();
        assert_eq!(ended(&next, &id).await.status, RunStatus::Completed);
    }
    harness.check.assert_clean();
}

/// A shutdown that meets a cancel waits for it, in its commit and before, while it opens the
/// workspace of the run: a user who cancels a run and leaves does not find it going on.
#[tokio::test(start_paused = true)]
async fn a_shutdown_waits_for_a_cancel_that_opens_the_workspace() {
    let harness = Harness::new();
    let thinker = Thinker::default();
    let decision = thinker.gates.at("r");
    let first = family(&harness, &thinker).build().unwrap();
    let run = start_family(&first, "r", "thinker", 1).await;
    decision.reached().await;
    shut_down(&first).await;

    let workspaces = Shared::over(&harness);
    let engine = family(&harness, &thinker).workspaces(Arc::new(workspaces.clone()));
    let engine = Arc::new(engine.build().unwrap());
    let opens = workspaces.opens.at("r");
    let cancelling = tokio::spawn({
        let (engine, run) = (engine.clone(), run.clone());
        async move { engine.cancel(&run, None).await }
    });
    opens.reached().await;
    let stopping = tokio::spawn({
        let engine = engine.clone();
        async move { shut_down(&engine).await }
    });
    tokio::time::sleep(MOMENT).await;
    assert!(!stopping.is_finished());
    opens.open();
    stopping.await.unwrap();
    let head = harness.store.head(&run).await.unwrap().unwrap();
    assert_eq!(head.status, Some(RunStatus::Cancelled));
    let cancelled = cancelling.await.unwrap().unwrap();
    assert_eq!(cancelled.status, RunStatus::Cancelled);
    harness.check.assert_clean();
}

/// A cancel that is still at work after two seconds fails, and changes nothing afterwards: another
/// engine may have the run by then.
#[tokio::test(start_paused = true)]
async fn a_cancel_that_takes_longer_than_the_shutdown_changes_nothing() {
    let harness = Harness::new();
    let thinker = Thinker::default();
    let next = family(&harness, &thinker).build().unwrap();
    for (run, active) in [("stored", false), ("active", true)] {
        let view = View::of(&harness);
        let old = family(&harness, &thinker).store(view.clone()).build();
        let old = Arc::new(old.unwrap());
        let decision = thinker.gates.at(run);
        let first = family(&harness, &thinker).build().unwrap();
        let id = start_family(if active { &old } else { &first }, run, "thinker", 1).await;
        decision.reached().await;
        shut_down(&first).await;
        let commits = view.commits.at(run);
        let cancelling = tokio::spawn({
            let (old, id) = (old.clone(), id.clone());
            async move { old.cancel(&id, None).await }
        });
        commits.reached().await;
        shut_down(&old).await;
        commits.open();
        let error = cancelling.await.unwrap().unwrap_err();
        assert!(error.to_string().contains("shut down"), "{run}: {error}");
        next.resume(&id).await.unwrap();
        decision.open();
        assert_eq!(ended(&next, &id).await.status, RunStatus::Completed);
    }
    harness.check.assert_clean();
}

/// Dropped in its commit, a cancel would be said to have failed, and the run might be cancelled
/// all the same.
#[tokio::test(start_paused = true)]
async fn a_shutdown_waits_for_the_commit_of_a_cancel() {
    let harness = Harness::new();
    let thinker = Thinker::default();
    let decision = thinker.gates.at("r");
    let first = family(&harness, &thinker).build().unwrap();
    let run = start_family(&first, "r", "thinker", 1).await;
    decision.reached().await;
    shut_down(&first).await;

    let view = View::of(&harness);
    let engine = family(&harness, &thinker).store(view.clone()).build();
    let engine = Arc::new(engine.unwrap());
    let commits = view.commits.at("r");
    let cancelling = tokio::spawn({
        let (engine, run) = (engine.clone(), run.clone());
        async move { engine.cancel(&run, None).await }
    });
    commits.reached().await;
    let stopping = tokio::spawn({
        let engine = engine.clone();
        async move { shut_down(&engine).await }
    });
    tokio::time::sleep(MOMENT).await;
    assert!(!stopping.is_finished());
    commits.open();
    stopping.await.unwrap();
    let head = harness.store.head(&run).await.unwrap().unwrap();
    assert_eq!(head.status, Some(RunStatus::Cancelled));
    assert_eq!(
        cancelling.await.unwrap().unwrap().status,
        RunStatus::Cancelled
    );
    harness.check.assert_clean();
}
