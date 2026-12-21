//! Shared fixtures of the integration tests: the shout.py example of the specification, its
//! patches, a patch tool, the prototype's `check_patch` declaration, and an engine harness.

#![allow(dead_code)]

use std::sync::Arc;
use std::time::Duration;

use reins_core::controller::Controller;
use reins_core::engine::{Engine, EngineBuilder};
use reins_core::error::Error;
use reins_core::model::ScriptedProvider;
use reins_core::store::{MemoryStore, Store};
use reins_core::time::ManualClock;
use reins_core::tool::{FnTool, Tool, ToolOutput};
use reins_core::wire::SchemaCheck;
use reins_core::workspace::{MemoryWorkspaces, WorkspaceProvider};
use reins_protocol::common::{EffectClass, IsolationLevel, RunStatus, ToolSpec, WorkspaceSpec};
use reins_protocol::config::RunConfig;
use reins_protocol::events::AnyEvent;
use reins_protocol::host::{ResultResult, StartParams, Task};
use reins_protocol::ident::{RevisionId, RunId};
use reins_protocol::ErrorObject;
use serde_json::{json, Value};

pub const TASK: &str = "Return an empty string if the input is empty.";
pub const SHOUT: &str = "def shout(text):\n    return text.upper() + \"!\"\n";
pub const FIRST_PATCH: &str = "--- a/shout.py\n+++ b/shout.py\n@@ -1,2 +1,4 @@\n def shout(text):\n+    if text is None:\n+        return \"\"\n     return text.upper() + \"!\"\n";
pub const SECOND_PATCH: &str = "--- a/shout.py\n+++ b/shout.py\n@@ -1,2 +1,4 @@\n def shout(text):\n+    if not text:\n+        return \"\"\n     return text.upper() + \"!\"\n";
/// shout.py after [`SECOND_PATCH`].
pub const SECOND_PATCHED: &str =
    "def shout(text):\n    if not text:\n        return \"\"\n    return text.upper() + \"!\"\n";

/// The revision of a workspace that holds only shout.py with `content` (section 10.10: equal
/// content, equal revision).
pub fn shout_revision(content: &str) -> RevisionId {
    reins_core::testing::revision_of_files(&[("shout.py", content)])
}

pub fn run_id(text: &str) -> RunId {
    RunId::new(text).unwrap()
}

pub fn config(value: Value) -> RunConfig {
    serde_json::from_value(value).expect("a valid run configuration")
}

pub fn spec(value: Value) -> ToolSpec {
    serde_json::from_value(value).expect("a valid tool specification")
}

/// The workspace of the examples: shout.py, with the given grants.
pub fn shout_workspace(grants: &[EffectClass]) -> WorkspaceSpec {
    MemoryWorkspaces::spec(&[("shout.py", SHOUT)], grants.to_vec())
}

pub fn all_grants() -> Vec<EffectClass> {
    vec![EffectClass::FsRead, EffectClass::FsWrite, EffectClass::Exec]
}

/// The declaration of the prototype's `check_patch` (examples/harness_demo/tools.py).
pub fn check_patch_spec() -> ToolSpec {
    spec(json!({
        "name": "check_patch",
        "description": "Apply a unified diff to a scratch copy of the workspace and run the tests.",
        "input_schema": {"type": "object", "properties": {"patch": {"type": "string", "description": "Unified diff against shout.py.", "maxLength": 20000}}, "required": ["patch"], "additionalProperties": false},
        "output_schema": {"type": "object", "properties": {"passed": {"type": "boolean", "description": "True when every test passed."}, "failure": {"type": "string", "description": "The first failure, when one test failed."}}, "required": ["passed"], "additionalProperties": false},
        "effects": ["fs.read", "exec"],
        "idempotent": true,
        "isolation": "process"
    }))
}

/// A patch tool: applies `args.patch` to its workspace after checking the base hashes the engine
/// bound the call to (taken when it was authorized), as `workspace.apply_patch` will. Not
/// idempotent.
pub fn apply_patch_tool() -> FnTool {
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

/// An engine with the usual fixtures and a schema check on everything it produces.
pub struct Harness {
    pub store: MemoryStore,
    pub workspaces: Arc<MemoryWorkspaces>,
    pub clock: Arc<ManualClock>,
    pub check: Arc<SchemaCheck>,
}

impl Harness {
    pub fn new() -> Self {
        Self {
            store: MemoryStore::new(),
            workspaces: Arc::new(MemoryWorkspaces::new()),
            clock: Arc::new(ManualClock::at_example_time()),
            check: Arc::new(SchemaCheck::new()),
        }
    }

    /// A builder over the shared store, workspaces, clock and check. Two builders of one harness
    /// model two processes over one database and one file system.
    pub fn builder(&self) -> EngineBuilder {
        Engine::builder()
            .store(Arc::new(self.store.clone()) as Arc<dyn Store>)
            .workspaces(self.workspaces.clone() as Arc<dyn WorkspaceProvider>)
            .clock(self.clock.clone())
            .tap(self.check.clone())
            .isolation(&[IsolationLevel::None, IsolationLevel::Process])
    }
}

pub fn start_params(
    run: &str,
    input: Value,
    workspace: Option<WorkspaceSpec>,
    config: RunConfig,
) -> StartParams {
    let mut task = Task::new(input);
    task.workspace = workspace;
    StartParams {
        task,
        config,
        run: Some(run_id(run)),
    }
}

/// Wait until the run is no longer `running` (or the real-time limit passes).
pub async fn settle(engine: &Engine, run: &RunId) -> ResultResult {
    for _ in 0..200 {
        let result = engine.result(run, Some(50)).await.unwrap();
        if result.status != RunStatus::Running {
            return result;
        }
    }
    panic!("the run {run} did not settle");
}

/// Wait until `condition` holds for the run's durable events.
pub async fn wait_for_events(
    engine: &Engine,
    run: &RunId,
    condition: impl Fn(&[Value]) -> bool,
) -> Vec<Value> {
    for _ in 0..400 {
        let events = all_events(engine, run).await;
        if condition(&events) {
            return events;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!(
        "the condition on the events of {run} did not hold: {:#?}",
        all_events(engine, run).await
    );
}

/// Every durable event of a run, as JSON.
pub async fn all_events(engine: &Engine, run: &RunId) -> Vec<Value> {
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

pub fn types(events: &[Value]) -> Vec<String> {
    events
        .iter()
        .map(|event| event["type"].as_str().unwrap().to_owned())
        .collect()
}

pub fn count(events: &[Value], kind: &str) -> usize {
    events.iter().filter(|event| event["type"] == kind).count()
}

pub fn code(error: &Error) -> String {
    error.code().as_str().to_owned()
}

pub fn provider(values: &[(&str, Value)]) -> Arc<ScriptedProvider> {
    let mut provider = ScriptedProvider::new();
    for (role, value) in values {
        provider = provider.respond_value(role, value.clone());
    }
    Arc::new(provider)
}

pub fn controller<C: Controller + 'static>(controller: C) -> Arc<dyn Controller> {
    Arc::new(controller)
}

pub fn tool<T: Tool + 'static>(tool: T) -> Arc<dyn Tool> {
    Arc::new(tool)
}

/// A tool that counts its executions and otherwise behaves like the tool it wraps.
pub struct Counting {
    inner: Arc<dyn Tool>,
    pub count: Arc<std::sync::atomic::AtomicUsize>,
}

impl Counting {
    pub fn new(inner: impl Tool + 'static) -> Self {
        Self {
            inner: Arc::new(inner),
            count: Arc::default(),
        }
    }

    /// The same tool, sharing the count: the "same code" registered with a second engine.
    pub fn share(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            count: self.count.clone(),
        }
    }

    pub fn executions(&self) -> usize {
        self.count.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl Tool for Counting {
    fn spec(&self) -> ToolSpec {
        self.inner.spec()
    }

    fn paths(&self, args: &serde_json::Map<String, Value>) -> Option<Vec<String>> {
        self.inner.paths(args)
    }

    fn patch(&self, args: &serde_json::Map<String, Value>) -> Option<String> {
        self.inner.patch(args)
    }

    fn patch_ref(
        &self,
        args: &serde_json::Map<String, Value>,
    ) -> Option<reins_core::tool::PatchRef> {
        self.inner.patch_ref(args)
    }

    fn patch_paths(&self, text: &str) -> Option<Vec<String>> {
        self.inner.patch_paths(text)
    }

    async fn invoke(
        &self,
        call: reins_core::tool::ToolCall,
        progress: reins_core::call::ProgressSink,
        cancel: reins_core::call::CancelToken,
    ) -> Result<ToolOutput, ErrorObject> {
        self.count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.invoke(call, progress, cancel).await
    }

    async fn reconcile(
        &self,
        call: reins_core::tool::ToolCall,
    ) -> reins_core::tool::Reconciliation {
        self.inner.reconcile(call).await
    }
}

/// The content of a file of a run's workspace `ws_1`.
pub async fn file(harness: &Harness, run: &RunId, path: &str) -> Option<String> {
    use reins_core::workspace::Workspace;
    let workspace = harness.workspaces.get(run, &"ws_1".parse().unwrap())?;
    workspace
        .read(path)
        .await
        .unwrap()
        .map(|bytes| String::from_utf8(bytes).unwrap())
}

/// Wait until the run is in a final state (or the real-time limit passes).
pub async fn ended(engine: &Engine, run: &RunId) -> ResultResult {
    for _ in 0..400 {
        let result = engine.result(run, Some(50)).await.unwrap();
        if result.status.is_final() {
            return result;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("the run {run} did not end");
}
