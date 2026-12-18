//! Exit test of the tools (offline): a tiny Python repository with a failing test, a disposable
//! workspace, a scripted controller and model, `workspace.apply_patch` → `check` → `finish`
//! with `verify.require` through reins-core's `Engine`. The result carries a verified diff and
//! passing evidence bound to the candidate revision, and the original checkout is
//! byte-identical afterwards. Further: policy denial and host denial change nothing, and a crash
//! at every store write never applies the patch twice (reconciliation from file hashes).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use reins_core::call::{CancelToken, ProgressSink};
use reins_core::controller::{Controller, DecideCall, Decision, FnController};
use reins_core::engine::Engine;
use reins_core::model::ScriptedProvider;
use reins_core::store::{MemoryStore, Store};
use reins_core::testing::{Fault, FaultyStore};
use reins_core::time::{Clock, ManualClock};
use reins_core::tool::{Reconciliation, Tool, ToolCall, ToolOutput};
use reins_core::wire::SchemaCheck;
use reins_core::workspace::{Workspace, WorkspaceProvider};
use reins_protocol::common::{EffectClass, RunStatus, ToolSpec, WorkspaceKind};
use reins_protocol::config::RunConfig;
use reins_protocol::controller::{Action, ControllerEvent};
use reins_protocol::host::{
    ApprovalResponse, PendingRequest, ResolveResponse, ResultResult, StartParams, Task,
};
use reins_protocol::ident::{RunId, WorkspaceId};
use reins_protocol::ErrorObject;
use reins_tools::tools::ApplyPatch;
use reins_tools::{
    ArtifactSink, CheckProfile, CheckTool, Counts, DirWorkspaces, Executor, StoreArtifacts,
};
use serde_json::{json, Map, Value};
use tempfile::TempDir;

const CALC: &str = "def add(a, b):\n    return a - b\n";
const TESTS: &str = "import unittest\n\nfrom calc import add\n\n\nclass AddTest(unittest.TestCase):\n    def test_adds(self):\n        self.assertEqual(add(2, 3), 5)\n\n    def test_zero(self):\n        self.assertEqual(add(0, 0), 0)\n\n\nif __name__ == \"__main__\":\n    unittest.main()\n";
const PATCH: &str = "--- a/calc.py\n+++ b/calc.py\n@@ -1,2 +1,2 @@\n def add(a, b):\n-    return a - b\n+    return a + b\n";
const FIXED: &str = "def add(a, b):\n    return a + b\n";
const AFTER_LEASE_MS: u64 = 61_000;

/// Whether python3 can run the exit tests. The exit tests are a required criterion, so a
/// missing python3 fails them loudly; `REINS_SKIP_PYTHON_TESTS=1` skips them explicitly.
fn python() -> bool {
    let installed = std::process::Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success());
    if installed {
        return true;
    }
    if std::env::var("REINS_SKIP_PYTHON_TESTS").as_deref() == Ok("1") {
        eprintln!("python3 is not installed; REINS_SKIP_PYTHON_TESTS=1 skips this exit test");
        return false;
    }
    panic!(
        "the exit tests need python3 (they run python3 -m unittest); install it, or set \
         REINS_SKIP_PYTHON_TESTS=1 to skip them explicitly"
    );
}

fn git_available() -> bool {
    std::process::Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .args([
            "-c",
            "user.name=Test Author",
            "-c",
            "user.email=author@example.invalid",
        ])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

/// A temporary directory with the original checkout and the provider's state directory.
struct Repo {
    _dir: TempDir,
    original: PathBuf,
    state: PathBuf,
}

fn repo() -> Repo {
    let dir = tempfile::tempdir().unwrap();
    let original = dir.path().join("checkout");
    fs::create_dir_all(&original).unwrap();
    fs::write(original.join("calc.py"), CALC).unwrap();
    fs::write(original.join("test_calc.py"), TESTS).unwrap();
    fs::write(original.join("README.md"), "A calculator.\n").unwrap();
    Repo {
        original: fs::canonicalize(&original).unwrap(),
        state: dir.path().join("state"),
        _dir: dir,
    }
}

/// Every file under `dir` with its bytes and permissions.
fn snapshot(dir: &Path) -> BTreeMap<String, (Vec<u8>, u32)> {
    let mut files = BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        for entry in fs::read_dir(&next).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let rel = path
                .strip_prefix(dir)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() {
                files.insert(format!("{rel}/"), (Vec::new(), mode(&meta)));
                stack.push(path);
            } else {
                files.insert(rel, (fs::read(&path).unwrap(), mode(&meta)));
            }
        }
    }
    files
}

#[cfg(unix)]
fn mode(meta: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode()
}

#[cfg(not(unix))]
fn mode(_meta: &fs::Metadata) -> u32 {
    0
}

fn action(value: Value) -> Action {
    serde_json::from_value(value).unwrap()
}

/// check (expected to fail) → model → apply_patch → check → finish. Any failed action ends the
/// run with `finish` naming it, so the tests can look at what happened.
fn decide(call: DecideCall) -> Result<Decision, ErrorObject> {
    let mut state = call.state.clone();
    let checks = state.get("checks").and_then(Value::as_u64).unwrap_or(0);
    let next = match &call.event {
        ControllerEvent::Start => {
            json!({"type": "tool", "name": "check", "args": {"name": "tests"}})
        }
        ControllerEvent::Tool {
            name,
            result: Ok(output),
        } if name.as_str() == "check" => {
            state.insert("checks".into(), json!(checks + 1));
            if checks == 0 {
                state.insert("first_passed".into(), output.value["passed"].clone());
                json!({"type": "model", "name": "coder", "args": {"task": call.input["task"]}})
            } else {
                json!({"type": "finish", "output": {
                    "fixed": output.value["passed"],
                    "first_passed": state["first_passed"],
                    "counts": output.value["counts"],
                }})
            }
        }
        ControllerEvent::Model {
            result: Ok(value), ..
        } => {
            json!({"type": "tool", "name": "workspace.apply_patch", "args": {"patch": value["patch"]}})
        }
        ControllerEvent::Tool {
            name,
            result: Ok(_),
        } if name.as_str() == "workspace.apply_patch" => {
            json!({"type": "tool", "name": "check", "args": {"name": "tests"}})
        }
        ControllerEvent::Tool {
            name,
            result: Err(error),
        } => {
            json!({"type": "finish", "output": {"failed": name, "code": error.code.as_str()}})
        }
        other => {
            json!({"type": "fail", "error": {"code": "internal", "message": format!("unexpected {}", other.event_type())}})
        }
    };
    Ok(Decision::new(state, action(next)))
}

/// `workspace.apply_patch`, counting its executions.
struct Counted {
    inner: ApplyPatch,
    executions: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl Tool for Counted {
    fn spec(&self) -> ToolSpec {
        self.inner.spec()
    }

    fn paths(&self, args: &Map<String, Value>) -> Option<Vec<String>> {
        self.inner.paths(args)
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
        self.inner.reconcile(call).await
    }
}

/// The code of one deployment: what every engine (process) of a test shares.
struct Deployment {
    executor: Arc<Executor>,
    provider: Arc<ScriptedProvider>,
    patches: Arc<AtomicUsize>,
    clock: Arc<ManualClock>,
    check: Arc<SchemaCheck>,
}

impl Deployment {
    fn new() -> Self {
        Self {
            executor: Arc::new(Executor::new()),
            provider: Arc::new(
                ScriptedProvider::new().respond_value("coder", json!({"patch": PATCH})),
            ),
            patches: Arc::default(),
            clock: Arc::new(ManualClock::at_example_time()),
            check: Arc::new(SchemaCheck::new()),
        }
    }

    /// An engine over `store` whose workspaces live under `state`: a new provider each time,
    /// as a new process would have.
    async fn engine(&self, store: Arc<dyn Store>, state: &Path) -> (Engine, DirWorkspaces) {
        let workspaces = DirWorkspaces::builder(state)
            .executor(self.executor.clone())
            .build()
            .unwrap();
        let sink: Arc<dyn ArtifactSink> = StoreArtifacts::new(store.clone());
        let check = CheckTool::new(self.executor.clone())
            .detect(false)
            .profile(
                CheckProfile::new("tests", &["python3", "-m", "unittest", "-q"])
                    .counts(Counts::Unittest)
                    .env("PYTHONDONTWRITEBYTECODE", "1")
                    .timeout_ms(60_000),
            )
            .unwrap()
            .artifacts(sink.clone());
        let controller: Arc<dyn Controller> = Arc::new(FnController::new(decide));
        let engine = Engine::builder()
            .store(store)
            .workspaces(Arc::new(workspaces.clone()) as Arc<dyn WorkspaceProvider>)
            .clock(self.clock.clone())
            .tap(self.check.clone())
            .isolation(&self.executor.available().await)
            .controller("fixer", controller)
            .model_provider("scripted", self.provider.clone())
            .tool(Arc::new(Counted {
                inner: ApplyPatch::new(Some(sink)),
                executions: self.patches.clone(),
            }))
            .tool(Arc::new(check))
            .build()
            .unwrap();
        (engine, workspaces)
    }
}

fn params(run: &str, original: &Path, policy: Value, verify: bool) -> StartParams {
    let mut config = json!({
        "version": 1,
        "controller": {"kind": "builtin", "name": "fixer"},
        "models": {"coder": {"provider": "scripted"}},
        "tools": ["workspace.apply_patch", "check"],
        "policy": policy,
        "grants": ["fs.read", "fs.write", "exec"],
        "budget": {"max_steps": 20}
    });
    if verify {
        config["verify"] = json!({"require": ["tests"]});
    }
    let config: RunConfig = serde_json::from_value(config).unwrap();
    let mut task = Task::new(json!({"task": "Make add() add."}));
    task.workspace = Some(DirWorkspaces::spec(
        WorkspaceKind::Disposable,
        original,
        vec![EffectClass::FsRead, EffectClass::FsWrite, EffectClass::Exec],
    ));
    StartParams {
        task,
        config,
        run: Some(RunId::new(run).unwrap()),
    }
}

async fn settle(engine: &Engine, run: &RunId) -> ResultResult {
    for _ in 0..1200 {
        let result = engine.result(run, Some(50)).await.unwrap();
        if result.status.is_final() || result.status == RunStatus::AwaitingApproval {
            return result;
        }
    }
    panic!("the run {run} did not settle");
}

fn ws_1() -> WorkspaceId {
    WorkspaceId::new("ws_1").unwrap()
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn a_failing_test_is_fixed_in_a_disposable_workspace_and_verified() {
    if !python() {
        return;
    }
    let repo = repo();
    let before = snapshot(&repo.original);
    let deployment = Deployment::new();
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let (engine, workspaces) = deployment.engine(store, &repo.state).await;
    let run = RunId::new("run_fix").unwrap();
    engine
        .start(params(
            run.as_str(),
            &repo.original,
            json!({"default": "allow"}),
            true,
        ))
        .await
        .unwrap();
    let result = settle(&engine, &run).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:#?}");
    let output = result.output.clone().unwrap();
    assert_eq!(
        output["first_passed"], false,
        "the test failed before the fix"
    );
    assert_eq!(output["fixed"], true);
    assert_eq!(
        output["counts"],
        json!({"tests": 2, "passed": 2, "failed": 0, "errors": 0, "skipped": 0})
    );
    assert_eq!(deployment.patches.load(Ordering::SeqCst), 1);

    // One verified diff, from the workspace's base revision to the candidate revision.
    assert_eq!(result.diffs.len(), 1);
    let diff_ref = &result.diffs[0];
    let workspace = workspaces.get(&run, &ws_1()).unwrap();
    assert_eq!(diff_ref.base_revision, workspace.base_revision());
    assert_eq!(diff_ref.revision, workspace.revision().await.unwrap());
    let verified = reins_tools::fetch(&engine, &run, diff_ref).await.unwrap();
    assert_eq!(
        verified.base_revision(),
        Some(diff_ref.base_revision.as_str())
    );
    assert_eq!(verified.revision(), Some(diff_ref.revision.as_str()));
    let files = verified.files();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, "calc.py");
    assert_eq!(
        files[0].base,
        Some(reins_core::hash::digest(CALC.as_bytes()))
    );
    assert_eq!(
        files[0].result,
        Some(reins_core::hash::digest(FIXED.as_bytes()))
    );
    assert!(verified
        .text()
        .contains("-    return a - b\n+    return a + b\n"));

    // Passing evidence, bound to exactly the candidate revision; the failing evidence is bound
    // to the base revision.
    let passing: Vec<_> = result
        .evidence
        .iter()
        .filter(|evidence| evidence.name.as_str() == "tests" && evidence.passed)
        .collect();
    assert_eq!(passing.len(), 1, "{:#?}", result.evidence);
    assert_eq!(passing[0].revision.as_ref(), Some(&diff_ref.revision));
    assert_eq!(passing[0].tool.as_str(), "check");
    let data = passing[0].data.as_ref().unwrap();
    assert_eq!(data["exit_code"], 0);
    assert!(
        data["log"]["ref"].is_string(),
        "the full log is an artifact"
    );
    let log = engine
        .artifact(
            &run,
            &data["log"]["ref"].as_str().unwrap().parse().unwrap(),
            None,
            None,
        )
        .await
        .unwrap();
    assert!(log.content.contains("Ran 2 tests"), "{}", log.content);
    if let Some(failing) = result
        .evidence
        .iter()
        .find(|evidence| evidence.name.as_str() == "tests" && !evidence.passed)
    {
        assert_eq!(failing.revision.as_ref(), Some(&diff_ref.base_revision));
    }

    // The original checkout is byte-identical.
    assert_eq!(snapshot(&repo.original), before);
    assert_eq!(
        fs::read_to_string(workspace.path().join("calc.py")).unwrap(),
        FIXED
    );

    // The host applies the verified diff to its own copy of the checkout, after checking every
    // base hash; applying twice is refused as stale.
    let target = repo.original.parent().unwrap().join("host-copy");
    fs::create_dir_all(&target).unwrap();
    for name in ["calc.py", "test_calc.py", "README.md"] {
        fs::copy(repo.original.join(name), target.join(name)).unwrap();
    }
    verified.check(&target).unwrap();
    let changed = verified.apply_to(&target).unwrap();
    assert_eq!(changed.len(), 1);
    assert_eq!(fs::read_to_string(target.join("calc.py")).unwrap(), FIXED);
    let again = verified.apply_to(&target).unwrap_err();
    assert_eq!(again.code, reins_protocol::ErrorCode::StaleRevision);
    verified.revert_from(&target).unwrap();
    assert_eq!(fs::read_to_string(target.join("calc.py")).unwrap(), CALC);
    assert_eq!(snapshot(&repo.original), before);
}

/// The exit scenario with an original that is a git repository (the path that clones it):
/// the original, `.git` included, is byte-identical afterwards, and the copy's own clone shows
/// the change.
#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn a_failing_test_is_fixed_in_a_copy_of_a_git_repository() {
    if !python() {
        return;
    }
    if !git_available() {
        panic!("the git variant of the exit test needs git");
    }
    let repo = repo();
    git(&repo.original, &["init", "--quiet", "-b", "main"]);
    git(&repo.original, &["add", "."]);
    git(&repo.original, &["commit", "--quiet", "-m", "a calculator"]);
    // An uncommitted change of the original travels with the copy.
    fs::write(
        repo.original.join("README.md"),
        "A calculator, being fixed.\n",
    )
    .unwrap();
    let status = git(&repo.original, &["status", "--porcelain"]);
    let before = snapshot(&repo.original);
    assert!(before.keys().any(|path| path.starts_with(".git/")));
    let deployment = Deployment::new();
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let (engine, workspaces) = deployment.engine(store, &repo.state).await;
    let run = RunId::new("run_git").unwrap();
    engine
        .start(params(
            run.as_str(),
            &repo.original,
            json!({"default": "allow"}),
            true,
        ))
        .await
        .unwrap();
    let result = settle(&engine, &run).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:#?}");
    assert_eq!(result.output.as_ref().unwrap()["fixed"], true);
    assert_eq!(deployment.patches.load(Ordering::SeqCst), 1);
    assert_eq!(result.diffs.len(), 1);
    let verified = reins_tools::fetch(&engine, &run, &result.diffs[0])
        .await
        .unwrap();
    let paths: Vec<String> = verified.files().into_iter().map(|file| file.path).collect();
    assert_eq!(paths, vec!["calc.py"]);
    let workspace = workspaces.get(&run, &ws_1()).unwrap();
    assert!(workspace.has_git());
    assert_eq!(
        git(workspace.path(), &["status", "--porcelain"]),
        " M README.md\n M calc.py\n"
    );
    assert_eq!(
        snapshot(&repo.original),
        before,
        "the original, .git included"
    );
    assert_eq!(git(&repo.original, &["status", "--porcelain"]), status);
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn a_denied_patch_changes_nothing() {
    if !python() {
        return;
    }
    let repo = repo();
    let before = snapshot(&repo.original);
    let deployment = Deployment::new();
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let (engine, workspaces) = deployment.engine(store, &repo.state).await;
    let run = RunId::new("run_denied").unwrap();
    let policy = json!({"default": "allow", "rules": [{"tool": "workspace.apply_patch", "decision": "deny"}]});
    engine
        .start(params(run.as_str(), &repo.original, policy, false))
        .await
        .unwrap();
    let result = settle(&engine, &run).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:#?}");
    assert_eq!(
        result.output,
        Some(json!({"failed": "workspace.apply_patch", "code": "denied"}))
    );
    assert_eq!(
        deployment.patches.load(Ordering::SeqCst),
        0,
        "a denied tool never runs"
    );
    let workspace = workspaces.get(&run, &ws_1()).unwrap();
    assert_eq!(
        fs::read_to_string(workspace.path().join("calc.py")).unwrap(),
        CALC
    );
    assert_eq!(
        workspace.revision().await.unwrap(),
        workspace.base_revision()
    );
    assert!(result
        .diffs
        .iter()
        .all(|diff| diff.base_revision == diff.revision));
    assert_eq!(snapshot(&repo.original), before);
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn a_deferred_patch_is_bound_to_base_hashes_and_a_host_denial_changes_nothing() {
    if !python() {
        return;
    }
    let repo = repo();
    let before = snapshot(&repo.original);
    let deployment = Deployment::new();
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let (engine, workspaces) = deployment.engine(store, &repo.state).await;
    let run = RunId::new("run_deferred").unwrap();
    let policy = json!({"default": "allow", "rules": [{"tool": "workspace.apply_patch", "paths": ["*.py"], "decision": "defer"}]});
    engine
        .start(params(run.as_str(), &repo.original, policy, false))
        .await
        .unwrap();
    let waiting = settle(&engine, &run).await;
    assert_eq!(waiting.status, RunStatus::AwaitingApproval, "{waiting:#?}");
    let pending = engine.pending(&run).await.unwrap();
    assert_eq!(pending.len(), 1);
    let PendingRequest::Approval(approval) = &pending[0] else {
        panic!("an approval request was expected");
    };
    assert_eq!(approval.tool.as_str(), "workspace.apply_patch");
    let bound = approval.base_hashes.clone().unwrap();
    assert_eq!(
        bound,
        [(
            "calc.py".to_owned(),
            Some(reins_core::hash::digest(CALC.as_bytes()))
        )]
        .into_iter()
        .collect()
    );
    let patch = engine
        .artifact(&run, approval.patch_ref.as_ref().unwrap(), None, None)
        .await
        .unwrap();
    assert_eq!(patch.content, PATCH);
    engine
        .resolve(
            &run,
            &approval.id,
            ResolveResponse::Approval(ApprovalResponse::deny()),
        )
        .await
        .unwrap();
    let result = settle(&engine, &run).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:#?}");
    assert_eq!(result.output.as_ref().unwrap()["code"], "denied");
    assert_eq!(deployment.patches.load(Ordering::SeqCst), 0);
    let workspace = workspaces.get(&run, &ws_1()).unwrap();
    assert_eq!(
        fs::read_to_string(workspace.path().join("calc.py")).unwrap(),
        CALC
    );
    assert_eq!(snapshot(&repo.original), before);
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn an_approval_is_invalidated_when_the_file_changed_meanwhile() {
    if !python() {
        return;
    }
    let repo = repo();
    let deployment = Deployment::new();
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let (engine, workspaces) = deployment.engine(store, &repo.state).await;
    let run = RunId::new("run_stale").unwrap();
    let policy = json!({"default": "allow", "rules": [{"tool": "workspace.apply_patch", "decision": "defer"}]});
    engine
        .start(params(run.as_str(), &repo.original, policy, false))
        .await
        .unwrap();
    assert_eq!(
        settle(&engine, &run).await.status,
        RunStatus::AwaitingApproval
    );
    // Someone edits the file the approval was bound to, keeping the patch applicable.
    let workspace = workspaces.get(&run, &ws_1()).unwrap();
    let edited = format!("{CALC}\n# edited\n");
    fs::write(workspace.path().join("calc.py"), &edited).unwrap();
    let pending = engine.pending(&run).await.unwrap();
    // The engine compares the files with the hashes the approval is bound to (taken from the
    // tool's paths) and refuses the allow.
    let refused = engine
        .resolve(
            &run,
            pending[0].id(),
            ResolveResponse::Approval(ApprovalResponse::allow()),
        )
        .await
        .unwrap_err();
    assert_eq!(refused.code().as_str(), "request_not_pending");
    assert_eq!(refused.data_member("state"), Some(&json!("invalidated")));
    let result = settle(&engine, &run).await;
    assert_eq!(
        result.output.as_ref().unwrap()["code"],
        "request_invalidated",
        "{result:#?}"
    );
    assert_eq!(deployment.patches.load(Ordering::SeqCst), 0);
    assert_eq!(
        fs::read_to_string(workspace.path().join("calc.py")).unwrap(),
        edited
    );
}

/// What must not depend on interruptions.
fn essence(result: &ResultResult) -> Value {
    let evidence: Vec<Value> = result
        .evidence
        .iter()
        .map(|evidence| json!([evidence.name, evidence.passed, evidence.revision]))
        .collect();
    json!({
        "status": result.status,
        "output": result.output,
        "diffs": result.diffs,
        "evidence": evidence,
        "error": result.error,
    })
}

/// Run the exit scenario with the store breaking at write `n` (`None`: never) and fresh engines
/// over the same store and state directory carrying on. Returns the final result, the number
/// of writes of the first engine and the number of patch executions.
struct Case {
    result: ResultResult,
    /// Writes of the first engine.
    writes: usize,
    /// Executions of the patch tool.
    patches: usize,
    /// Whether the original checkout is byte-identical.
    untouched: bool,
    /// Outcomes of `effect.reconciled` for the patch tool.
    reconciled: Vec<String>,
}

async fn crash_case(fault: Option<(usize, Fault)>) -> Case {
    let repo = repo();
    let before = snapshot(&repo.original);
    let deployment = Deployment::new();
    let store = MemoryStore::new();
    let run = RunId::new("run_matrix").unwrap();
    let mut first_writes = None;
    let stages: Vec<Option<(usize, Fault)>> = vec![fault, None];
    for stage in stages {
        let faulty = Arc::new(match stage {
            Some((n, kind)) => FaultyStore::new(Arc::new(store.clone()), n, kind),
            None => FaultyStore::counting(Arc::new(store.clone())),
        });
        let (engine, _) = deployment.engine(faulty.clone(), &repo.state).await;
        let alive = match store.load(&run).await.unwrap() {
            None => engine
                .start(params(
                    run.as_str(),
                    &repo.original,
                    json!({"default": "allow"}),
                    true,
                ))
                .await
                .is_ok(),
            Some(stored) => {
                let now = deployment.clock.now_ms();
                if stored
                    .lease
                    .as_ref()
                    .is_some_and(|lease| lease.expires_at_ms > now)
                {
                    deployment.clock.advance(AFTER_LEASE_MS);
                }
                engine.resume(&run).await.is_ok()
            }
        };
        if alive {
            for _ in 0..2400 {
                if faulty.tripped() {
                    break;
                }
                match engine.result(&run, Some(25)).await {
                    Ok(result) if result.status.is_final() => break,
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        }
        first_writes.get_or_insert(faulty.writes());
        if stage.is_none() {
            let result = engine.result(&run, None).await.unwrap();
            let page = engine.events(&run, 0, Some(1000), None).await.unwrap();
            let reconciled = page
                .events
                .iter()
                .map(|event| serde_json::to_value(event).unwrap())
                .filter(|event| {
                    event["type"] == "effect.reconciled" && event["tool"] == "workspace.apply_patch"
                })
                .map(|event| event["outcome"].as_str().unwrap_or_default().to_owned())
                .collect();
            let case = Case {
                result,
                writes: first_writes.unwrap_or(0),
                patches: deployment.patches.load(Ordering::SeqCst),
                untouched: snapshot(&repo.original) == before,
                reconciled,
            };
            engine.shutdown().await;
            return case;
        }
        engine.shutdown().await;
        // Let the dead engine's background work notice the broken store.
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    unreachable!("the last stage returns")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn a_crash_at_any_write_never_applies_the_patch_twice() {
    if !python() {
        return;
    }
    let baseline = crash_case(None).await;
    assert_eq!(
        baseline.result.status,
        RunStatus::Completed,
        "{:#?}",
        baseline.result
    );
    assert_eq!(baseline.patches, 1);
    assert!(baseline.untouched);
    assert!(baseline.reconciled.is_empty());
    let writes = baseline.writes;
    assert!(
        writes > 5,
        "the run writes at several boundaries ({writes})"
    );
    eprintln!("the baseline run writes {writes} times");
    let expected = essence(&baseline.result);
    let mut outcomes = std::collections::BTreeSet::new();
    for n in 1..=writes {
        for fault in [Fault::Fail, Fault::Crash] {
            let outcome = crash_case(Some((n, fault))).await;
            let case = format!("write {n}, {fault:?}");
            assert_eq!(essence(&outcome.result), expected, "{case}");
            assert_eq!(outcome.patches, 1, "{case}: the patch ran exactly once");
            assert!(outcome.untouched, "{case}: the original changed");
            outcomes.extend(outcome.reconciled);
        }
    }
    // Both kinds of interruption occurred: before the patch was applied and after it was
    // applied but before its result was recorded.
    assert!(outcomes.contains("not_applied"), "{outcomes:?}");
    assert!(outcomes.contains("applied"), "{outcomes:?}");
}
