//! An engine over directory workspaces with the real workspace tools of `reins-tools`, the
//! built-in `coding.repair` and `coding.review` registered through [`reins_coding::register`],
//! a `check` tool that needs no interpreter (it passes when `calc.py` adds), a patch tool that
//! counts its executions, a manual clock and a tap that validates every message. A
//! [`Deployment`] is what every engine (process) of a test shares; [`Deployment::engine`] is
//! one process.

use std::path::Path;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};

use reins_coding::register::{repair_factory, review_factory};
use reins_coding::{REPAIR, REVIEW};
use reins_core::controller::{Controller, ControllerFactory, DecideCall, Decision};
use reins_core::engine::Engine;
use reins_core::model::ModelProvider;
use reins_core::store::Store;
use reins_core::time::ManualClock;
use reins_core::tool::{FnTool, Tool, ToolOutput};
use reins_core::wire::SchemaCheck;
use reins_core::workspace::WorkspaceProvider;
use reins_protocol::capability::CapabilitySet;
use reins_protocol::common::{EffectClass, RunStatus, ToolSpec, WorkspaceKind};
use reins_protocol::config::RunConfig;
use reins_protocol::host::{ResultResult, StartParams, Task};
use reins_protocol::ident::RunId;
use reins_protocol::{ErrorCode, ErrorObject, Name};
use reins_tools::{ArtifactSink, DirWorkspaces, Executor, StoreArtifacts, Toolbox};
use serde_json::{json, Map, Value};

use super::Counted;

/// The failing output the content check reports, like unittest's.
pub const FAILURE: &str = "F.\n======================================================================\nFAIL: test_adds (test_calc.AddTest.test_adds)\n----------------------------------------------------------------------\nAssertionError: -1 != 5\n";

/// `check`: passes when `calc.py` returns `a + b`. Idempotent and deterministic, so a recovery
/// that runs it again sees the same outcome.
pub fn content_check() -> FnTool {
    let spec: ToolSpec = serde_json::from_value(json!({
        "name": "check",
        "description": "Run a check profile by name and return its evidence.",
        "input_schema": {
            "type": "object",
            "properties": {"name": {"type": "string"}},
            "required": ["name"],
            "additionalProperties": false
        },
        "effects": ["fs.read"],
        "idempotent": true
    }))
    .unwrap();
    FnTool::new(spec, |call, _, _| async move {
        let workspace = call
            .workspace
            .ok_or_else(|| ErrorObject::new(ErrorCode::ToolFailed, "no workspace"))?;
        let content = workspace.read("calc.py").await?.unwrap_or_default();
        let passed = String::from_utf8_lossy(&content).contains("return a + b");
        let profile = call.args["name"]
            .as_str()
            .unwrap_or("python.test")
            .to_owned();
        let summary = if passed {
            "2 passed"
        } else {
            "1 failed, 1 passed"
        };
        let value = json!({
            "name": profile,
            "passed": passed,
            "exit_code": if passed { 0 } else { 1 },
            "stdout_tail": "",
            "stderr_tail": if passed { "OK\n" } else { FAILURE },
        });
        Ok(
            ToolOutput::new(value).with_evidence(
                Name::new(profile).unwrap(),
                passed,
                Some(summary),
            ),
        )
    })
}

/// Records every decision of the controllers a factory builds.
pub struct Recorder {
    pub inner: Arc<dyn Controller>,
    pub log: Arc<Mutex<Vec<(DecideCall, Decision)>>>,
}

#[async_trait::async_trait]
impl Controller for Recorder {
    async fn decide(&self, call: DecideCall) -> Result<Decision, ErrorObject> {
        let decision = self.inner.decide(call.clone()).await?;
        self.log.lock().unwrap().push((call, decision.clone()));
        Ok(decision)
    }

    fn capabilities(&self) -> CapabilitySet {
        self.inner.capabilities()
    }
}

/// A factory that builds through `inner` and records the decisions.
pub fn recording(
    inner: Arc<ControllerFactory>,
    log: Arc<Mutex<Vec<(DecideCall, Decision)>>>,
) -> Arc<ControllerFactory> {
    Arc::new(
        move |options: Option<&Map<String, Value>>| -> Result<Arc<dyn Controller>, ErrorObject> {
            Ok(Arc::new(Recorder {
                inner: inner(options)?,
                log: log.clone(),
            }))
        },
    )
}

/// What every engine of a test shares.
pub struct Deployment {
    pub executor: Arc<Executor>,
    pub provider: Arc<dyn ModelProvider>,
    pub patches: Arc<AtomicUsize>,
    pub clock: Arc<ManualClock>,
    pub check: Arc<SchemaCheck>,
    pub decisions: Arc<Mutex<Vec<(DecideCall, Decision)>>>,
    /// Tools added to (or replacing by name) the standard set.
    pub extra: Vec<Arc<dyn Tool>>,
}

impl Deployment {
    pub fn new(provider: Arc<dyn ModelProvider>) -> Self {
        Self {
            executor: Arc::new(Executor::new()),
            provider,
            patches: Arc::default(),
            clock: Arc::new(ManualClock::at_example_time()),
            check: Arc::new(SchemaCheck::new()),
            decisions: Arc::default(),
            extra: Vec::new(),
        }
    }

    /// The tools of every engine: the workspace tools (with the counting patch tool), the
    /// content check, and the extra ones.
    pub fn tools(&self, sink: Arc<dyn ArtifactSink>) -> Vec<Arc<dyn Tool>> {
        let mut tools: Vec<Arc<dyn Tool>> = Toolbox::new(self.executor.clone())
            .artifacts(sink.clone())
            .workspace_tools()
            .into_iter()
            .filter(|tool| tool.spec().name.as_str() != "workspace.apply_patch")
            .collect();
        tools.push(Arc::new(Counted::new(sink, self.patches.clone())));
        tools.push(Arc::new(content_check()));
        for tool in &self.extra {
            let name = tool.spec().name;
            tools.retain(|known| known.spec().name != name);
            tools.push(tool.clone());
        }
        tools
    }

    /// One process: an engine over `store` whose workspaces live under `state`. The controller
    /// factories are built anew, so every engine has its own controller instances.
    pub async fn engine(&self, store: Arc<dyn Store>, state: &Path) -> (Engine, DirWorkspaces) {
        let workspaces = DirWorkspaces::builder(state)
            .executor(self.executor.clone())
            .build()
            .unwrap();
        let sink: Arc<dyn ArtifactSink> = StoreArtifacts::new(store.clone());
        let tools = self.tools(sink);
        let specs: Vec<ToolSpec> = tools.iter().map(|tool| tool.spec()).collect();
        let mut builder = Engine::builder()
            .store(store)
            .workspaces(Arc::new(workspaces.clone()) as Arc<dyn WorkspaceProvider>)
            .clock(self.clock.clone())
            .tap(self.check.clone())
            .isolation(&self.executor.available().await)
            .controller_factory(
                REPAIR,
                recording(repair_factory(&specs), self.decisions.clone()),
            )
            .controller_factory(REVIEW, review_factory(&specs))
            .model_provider("scripted", self.provider.clone());
        for tool in tools {
            builder = builder.tool(tool);
        }
        (builder.build().unwrap(), workspaces)
    }
}

/// The names of the tools a run of the loop may use by default.
pub const RUN_TOOLS: [&str; 6] = [
    "workspace.read",
    "workspace.list",
    "workspace.search",
    "workspace.diff",
    "workspace.apply_patch",
    "check",
];

/// Start parameters for `controller` (`coding.repair` or `coding.review`) on a disposable copy
/// of `original`.
pub fn params(
    run: &str,
    original: &Path,
    controller: &str,
    options: Value,
    policy: Value,
    require: &[&str],
    max_steps: u64,
) -> StartParams {
    let mut config = json!({
        "version": 1,
        "controller": {"kind": "builtin", "name": controller, "options": options},
        "models": {"coder": {"provider": "scripted"}, "reviewer": {"provider": "scripted"}},
        "tools": RUN_TOOLS.iter().chain(["workspace.write"].iter()).collect::<Vec<_>>(),
        "policy": policy,
        "grants": ["fs.read", "fs.write"],
        "budget": {"max_steps": max_steps}
    });
    if !require.is_empty() {
        config["verify"] = json!({"require": require});
    }
    let config: RunConfig = serde_json::from_value(config).unwrap();
    let mut task = Task::new(json!({"task": super::TASK}));
    task.workspace = Some(DirWorkspaces::spec(
        WorkspaceKind::Disposable,
        original,
        vec![EffectClass::FsRead, EffectClass::FsWrite],
    ));
    StartParams {
        task,
        config,
        run: Some(RunId::new(run).unwrap()),
    }
}

/// Wait until the run ends or waits for the host.
pub async fn settle(engine: &Engine, run: &RunId) -> ResultResult {
    for _ in 0..2400 {
        let result = engine.result(run, Some(25)).await.unwrap();
        if result.status.is_final() || result.status == RunStatus::AwaitingApproval {
            return result;
        }
    }
    panic!("the run {run} did not settle");
}
