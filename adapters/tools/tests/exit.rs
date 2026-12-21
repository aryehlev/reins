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
use reins_core::store::{Commit, LeaseChange, MemoryStore, Store};
use reins_core::testing::{Fault, FaultyStore};
use reins_core::time::{Clock, ManualClock};
use reins_core::tool::{Reconciliation, Tool, ToolCall, ToolOutput};
use reins_core::wire::SchemaCheck;
use reins_core::workspace::{Workspace, WorkspaceProvider};
use reins_protocol::capability::CapabilitySet;
use reins_protocol::common::{EffectClass, RunStatus, ToolSpec, WorkspaceKind};
use reins_protocol::config::RunConfig;
use reins_protocol::controller::{Action, ControllerEvent};
use reins_protocol::host::{
    ApprovalResponse, PendingApproval, PendingRequest, ResolveResponse, ResultResult, StartParams,
    Task,
};
use reins_protocol::ident::{ArtifactId, RunId, WorkspaceId};
use reins_protocol::{ErrorCode, ErrorObject};
use reins_tools::tools::{ApplyPatch, ReadTool, WriteTool};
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
            // Newer versions of git start maintenance in the background after a commit.
            "-c",
            "maintenance.auto=false",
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

// ----------------------------------------------------------------------------------------
// Child runs (revision 1.4, children C11 and C18): children produce checked patches, the
// parent applies them with `workspace.apply_patch` and `diff_ref`, and resolves a conflict
// ----------------------------------------------------------------------------------------

const LEFT: &str = "a, edited on the left\n";
const RIGHT: &str = "b, edited on the right\n";
const ONE: &str = "c, as one wrote it\n";
const TWO: &str = "c, as two wrote it\n";
/// The check `tests` of the tree: every text file ends with a newline.
const FILE_TESTS: &str = "import pathlib\nimport unittest\n\n\nclass FilesTest(unittest.TestCase):\n    def test_lines_end(self):\n        for path in sorted(pathlib.Path('.').glob('*.txt')):\n            self.assertTrue(path.read_text().endswith('\\n'), path)\n\n\nif __name__ == '__main__':\n    unittest.main()\n";

/// A repository with `a.txt`, `b.txt`, `c.txt` and the test of the check `tests`.
fn tree_repo() -> Repo {
    let dir = tempfile::tempdir().unwrap();
    let original = dir.path().join("checkout");
    fs::create_dir_all(&original).unwrap();
    for (name, content) in [
        ("a.txt", "a\n"),
        ("b.txt", "b\n"),
        ("c.txt", "c\n"),
        ("test_files.py", FILE_TESTS),
    ] {
        fs::write(original.join(name), content).unwrap();
    }
    Repo {
        original: fs::canonicalize(&original).unwrap(),
        state: dir.path().join("state"),
        _dir: dir,
    }
}

/// A child: reads `input.path`, writes `input.content` over it (bound to the digest it read),
/// runs the check `tests` unless `input.check` is false, and finishes with what it wrote. Any
/// other event fails it.
fn editor() -> FnController {
    FnController::new(|call: DecideCall| -> Result<Decision, ErrorObject> {
        let input = &call.input;
        let wrote = json!({"type": "finish", "output": {"path": input["path"], "content": input["content"]}});
        let next = match &call.event {
            ControllerEvent::Start => {
                json!({"type": "tool", "name": "workspace.read", "args": {"path": input["path"]}})
            }
            ControllerEvent::Tool {
                name,
                result: Ok(output),
            } if name.as_str() == "workspace.read" => json!({"type": "tool", "name": "workspace.write", "args": {
                "path": input["path"], "content": input["content"], "base_hash": output.value["digest"]
            }}),
            ControllerEvent::Tool {
                name,
                result: Ok(_),
            } if name.as_str() == "workspace.write" => {
                if input["check"] == false {
                    wrote
                } else {
                    json!({"type": "tool", "name": "check", "args": {"name": "tests"}})
                }
            }
            ControllerEvent::Tool {
                name,
                result: Ok(output),
            } if name.as_str() == "check" && output.value["passed"] == true => wrote,
            other => {
                json!({"type": "fail", "error": {"code": "blocked", "message": format!("unexpected {}", serde_json::to_value(other).unwrap())}})
            }
        };
        Ok(Decision::new(call.state.clone(), action(next)))
    })
    .with_capabilities(CapabilitySet::all())
}

fn spawn(children: Value) -> Value {
    json!({"type": "spawn", "children": children})
}

fn edit(key: &str, path: &str, content: &str) -> Value {
    json!({"key": key, "controller": "editor", "input": {"path": path, "content": content}})
}

/// Apply the diff of a joined child with `workspace.apply_patch` and `diff_ref`.
fn take(joined: &Value) -> Value {
    json!({"type": "tool", "name": "workspace.apply_patch", "args": {
        "diff_ref": {"run": joined["run"], "ref": joined["diffs"][0]["ref"]}
    }})
}

/// A parent that runs `script`: at step `n` (the start is step 0) it records the event it
/// received in `state.events` and takes the action `script(n, events, state)`; at the end it
/// finishes with the events.
fn scripted_parent(
    script: impl Fn(u64, &Value, &mut Map<String, Value>) -> Value + Send + Sync + 'static,
) -> FnController {
    FnController::new(move |call: DecideCall| -> Result<Decision, ErrorObject> {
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
        let next = script(step, &events, &mut state);
        state.insert("events".into(), events);
        Ok(Decision::new(state, action(next)))
    })
    .with_capabilities(CapabilitySet::all())
}

/// An engine for trees of runs over `store`: the parent controller `parent`, the child
/// controller `editor`, and the built-in tools `workspace.read`, `workspace.write`,
/// `workspace.apply_patch` (reading diff_refs through `StoreArtifacts`) and `check`.
async fn tree_engine(
    store: Arc<dyn Store>,
    state: &Path,
    parent: FnController,
    check: &Arc<SchemaCheck>,
) -> Engine {
    let executor = Arc::new(Executor::new());
    let workspaces = DirWorkspaces::builder(state)
        .executor(executor.clone())
        .build()
        .unwrap();
    let sink: Arc<dyn ArtifactSink> = StoreArtifacts::new(store.clone());
    let tests = CheckTool::new(executor.clone())
        .detect(false)
        .profile(
            CheckProfile::new("tests", &["python3", "-m", "unittest", "-q"])
                .counts(Counts::Unittest)
                .env("PYTHONDONTWRITEBYTECODE", "1")
                .timeout_ms(60_000),
        )
        .unwrap()
        .artifacts(sink.clone());
    Engine::builder()
        .store(store)
        .workspaces(Arc::new(workspaces) as Arc<dyn WorkspaceProvider>)
        .clock(Arc::new(ManualClock::at_example_time()))
        .tap(check.clone())
        .isolation(&executor.available().await)
        .watch_ms(20)
        .controller("parent", Arc::new(parent))
        .controller("editor", Arc::new(editor()))
        .tool(Arc::new(ReadTool))
        .tool(Arc::new(WriteTool))
        .tool(Arc::new(ApplyPatch::new(Some(sink))))
        .tool(Arc::new(tests))
        .build()
        .unwrap()
}

fn tree_params(run: &str, original: &Path, kind: WorkspaceKind, extra: Value) -> StartParams {
    let mut config = json!({
        "version": 1,
        "controller": {"kind": "builtin", "name": "parent"},
        "tools": ["workspace.read", "workspace.write", "workspace.apply_patch", "check"],
        "policy": {"default": "allow"},
        "grants": ["fs.read", "fs.write", "exec"],
        "budget": {"max_steps": 100}
    });
    for (key, member) in extra.as_object().unwrap() {
        config[key] = member.clone();
    }
    let mut task = Task::new(json!({}));
    task.workspace = Some(DirWorkspaces::spec(
        kind,
        original,
        vec![EffectClass::FsRead, EffectClass::FsWrite, EffectClass::Exec],
    ));
    StartParams {
        task,
        config: serde_json::from_value(config).unwrap(),
        run: Some(RunId::new(run).unwrap()),
    }
}

/// Settle `run`, allowing every approval it asks for; the approvals, in order.
async fn allowing(engine: &Engine, run: &RunId) -> (ResultResult, Vec<PendingApproval>) {
    let mut approvals = Vec::new();
    loop {
        let result = settle(engine, run).await;
        if result.status != RunStatus::AwaitingApproval {
            return (result, approvals);
        }
        for pending in engine.pending(run).await.unwrap() {
            if let PendingRequest::Approval(approval) = pending {
                engine
                    .resolve(
                        run,
                        &approval.id,
                        ResolveResponse::Approval(ApprovalResponse::allow()),
                    )
                    .await
                    .unwrap();
                approvals.push(approval);
            }
        }
    }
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
                .map(|event| serde_json::to_value(event).unwrap()),
        );
    }
}

fn count(events: &[Value], kind: &str) -> usize {
    events.iter().filter(|event| event["type"] == kind).count()
}

/// The plan's exit test (children C18): two children produce checked patches, the parent
/// applies both; two more rewrite the same file, the second patch is a conflict
/// (`stale_revision`), and a third child merges both versions. The parent finishes on the
/// merge's joined evidence and runs no check of its own.
#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn children_produce_checked_patches_and_the_controller_resolves_a_conflict() {
    if !python() {
        return;
    }
    let repo = tree_repo();
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let check = Arc::new(SchemaCheck::new());
    // Every action succeeds but the apply of the second overlapping patch (step 8).
    let parent = scripted_parent(|step, events, state| {
        let event = events
            .as_array()
            .unwrap()
            .last()
            .cloned()
            .unwrap_or_default();
        if step > 0 && event.get("error").is_some() != (step == 8) {
            return json!({"type": "fail", "error": {"code": "blocked", "message": format!("unexpected at step {step}: {event}")}});
        }
        let children = event["value"]["children"].clone();
        match step {
            0 => spawn(json!([
                edit("left", "a.txt", LEFT),
                edit("right", "b.txt", RIGHT)
            ])),
            1 | 5 | 9 => json!({"type": "join"}),
            2 => {
                state.insert("first".into(), children.clone());
                take(&children[0])
            }
            3 => take(&state["first"][1]),
            4 => spawn(json!([
                edit("one", "c.txt", ONE),
                edit("two", "c.txt", TWO)
            ])),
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
    });
    let engine = tree_engine(store.clone(), &repo.state, parent, &check).await;
    let run = RunId::new("tree").unwrap();
    let policy = json!({"default": "allow", "rules": [{"tool": "workspace.apply_patch", "decision": "defer"}]});
    engine
        .start(tree_params(
            run.as_str(),
            &repo.original,
            WorkspaceKind::Local,
            json!({"policy": policy, "verify": {"require": ["tests"]}}),
        ))
        .await
        .unwrap();
    let (result, approvals) = allowing(&engine, &run).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:#?}");
    let events = result.output.clone().unwrap();
    let events = events.as_array().unwrap();

    // 1-2: two children from R0, each with one diff from R0 and passing evidence at its own
    // final revision.
    let first = events[1]["value"]["children"].as_array().unwrap();
    let r0 = first[0]["diffs"][0]["base_revision"].clone();
    for joined in first {
        assert_eq!(joined["status"], "completed", "{joined}");
        assert_eq!(joined["diffs"].as_array().unwrap().len(), 1, "{joined}");
        assert_eq!(joined["diffs"][0]["base_revision"], r0);
        assert_eq!(joined["evidence"][0]["name"], "tests");
        assert_eq!(joined["evidence"][0]["passed"], true);
        assert_eq!(
            joined["evidence"][0]["revision"],
            joined["diffs"][0]["revision"]
        );
    }
    // 3: applying the left diff gives the left child's revision: equal content, equal revision
    // across runs. The right one touches another file and applies on top.
    assert_eq!(events[2]["value"]["base_revision"], r0);
    assert_eq!(
        events[2]["value"]["revision"],
        first[0]["diffs"][0]["revision"]
    );
    let r2 = events[3]["value"]["revision"].clone();
    assert_ne!(r2, first[1]["diffs"][0]["revision"]);
    // 4-5: two children from R2 rewrite the same file; the first applies, the second is a
    // conflict that names the overlap, the base and the current revision, and changes nothing.
    let second = events[5]["value"]["children"].as_array().unwrap();
    assert_eq!(second[0]["diffs"][0]["base_revision"], r2);
    assert_eq!(second[1]["diffs"][0]["base_revision"], r2);
    let r3 = events[6]["value"]["revision"].clone();
    assert_eq!(r3, second[0]["diffs"][0]["revision"]);
    let conflict = &events[7]["error"];
    assert_eq!(conflict["code"], "stale_revision", "{conflict}");
    assert_eq!(conflict["data"]["paths"], json!(["c.txt"]));
    assert_eq!(conflict["data"]["expected"], r2);
    assert_eq!(conflict["data"]["actual"], r3);
    // 6-7: the merge starts from R3, and its diff applies to the unchanged parent, which gets
    // the merge's revision M.
    let merge = events[9]["value"]["children"][0].clone();
    assert_eq!(merge["status"], "completed", "{merge}");
    assert_eq!(merge["diffs"][0]["base_revision"], r3);
    let m = merge["diffs"][0]["revision"].clone();
    assert_eq!(events[10]["value"]["revision"], m);

    // The run's result leads from R0 to M and carries the merge's joined evidence, which
    // passed the gate: the parent ran no check of its own.
    assert_eq!(result.diffs.len(), 1);
    assert_eq!(json!(result.diffs[0].base_revision), r0);
    assert_eq!(json!(result.diffs[0].revision), m);
    let merge_run = merge["run"].as_str().unwrap();
    let item = result
        .evidence
        .iter()
        .find(|item| json!(item.revision) == m)
        .expect("the merge's evidence");
    assert!(item.passed);
    assert_eq!(item.name.as_str(), "tests");
    assert!(item.effect.as_str().starts_with(&format!("{merge_run}/")));
    assert_eq!(serde_json::to_value(item).unwrap(), merge["evidence"][0]);
    assert!(result
        .evidence
        .iter()
        .all(|item| item.effect.as_str().contains('/')));

    // The local repository holds the merged content; the children's workspaces were their own.
    assert_eq!(
        fs::read_to_string(repo.original.join("a.txt")).unwrap(),
        LEFT
    );
    assert_eq!(
        fs::read_to_string(repo.original.join("b.txt")).unwrap(),
        RIGHT
    );
    assert_eq!(
        fs::read_to_string(repo.original.join("c.txt")).unwrap(),
        format!("{ONE}{TWO}")
    );

    let log = all_events(&engine, &run).await;
    let failed: Vec<&Value> = log
        .iter()
        .filter(|event| event["type"] == "tool.failed")
        .collect();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["error"]["code"], "stale_revision");
    assert_eq!(failed[0]["error"]["data"]["paths"], json!(["c.txt"]));
    assert_eq!(count(&log, "child.started"), 5);
    assert_eq!(count(&log, "child.finished"), 5);
    // Every apply_patch that applied asked for an approval; the conflicting one did not: the
    // engine resolves a diff_ref and checks it for overlaps before it asks the policy. Each
    // approval names the child's diff as its patch_ref, stored in the parent, and is bound to
    // the digest each file it touches had (the base content of the child's diff).
    assert_eq!(approvals.len(), 4);
    let applied = [&first[0], &first[1], &second[0], &merge];
    for (approval, joined) in approvals.iter().zip(applied) {
        assert_eq!(approval.tool.as_str(), "workspace.apply_patch");
        let patch_ref = approval
            .patch_ref
            .as_ref()
            .expect("the approval's patch_ref");
        let stored = engine.artifact(&run, patch_ref, None, None).await.unwrap();
        let child = RunId::new(joined["run"].as_str().unwrap()).unwrap();
        let reference: ArtifactId = joined["diffs"][0]["ref"].as_str().unwrap().parse().unwrap();
        let own = engine
            .artifact(&child, &reference, None, None)
            .await
            .unwrap();
        assert_eq!(stored.content, own.content, "{child}");
        let files: Vec<&str> = joined["diffs"][0]["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|file| file["path"].as_str().unwrap())
            .collect();
        let hashes = approval
            .base_hashes
            .as_ref()
            .expect("the approval's base_hashes");
        assert_eq!(
            hashes.keys().map(String::as_str).collect::<Vec<_>>(),
            files,
            "{child}"
        );
        assert_eq!(
            approval.paths.as_deref().map(|paths| paths.len()),
            Some(files.len())
        );
    }
    // Every child completed on its own, with evidence at its own final revision.
    for joined in first.iter().chain(second).chain([&merge]) {
        let child = RunId::new(joined["run"].as_str().unwrap()).unwrap();
        let own = engine.result(&child, None).await.unwrap();
        assert_eq!(own.status, RunStatus::Completed, "{child}");
        assert_eq!(own.evidence.len(), 1, "{child}");
        assert_eq!(
            Some(&own.diffs[0].revision),
            own.evidence[0].revision.as_ref(),
            "{child}"
        );
    }
    check.assert_clean();
}

/// `diff_ref` names a child the run joined and a diff of its result; `StoreArtifacts` reads
/// it from the store and checks its digest.
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[tokio::test]
async fn diff_refs_name_the_diffs_of_joined_children_only() {
    let repo = tree_repo();
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let check = Arc::new(SchemaCheck::new());
    let missing = "diff_0000000000000000";
    let parent = scripted_parent(move |step, events, state| {
        let event = events
            .as_array()
            .unwrap()
            .last()
            .cloned()
            .unwrap_or_default();
        let apply = |run: &Value, reference: &Value| json!({"type": "tool", "name": "workspace.apply_patch", "args": {"diff_ref": {"run": run, "ref": reference}}});
        match step {
            // A run that is not a child.
            0 => apply(&json!("nobody"), &json!(missing)),
            1 => spawn(
                json!([{"key": "left", "controller": "editor", "input": {"path": "a.txt", "content": LEFT, "check": false}}]),
            ),
            // A child that is not joined yet.
            2 => {
                let child = event["value"]["children"][0]["run"].clone();
                state.insert("child".into(), child.clone());
                apply(&child, &json!(missing))
            }
            3 => json!({"type": "join"}),
            // A diff its result does not list.
            4 => {
                state.insert("joined".into(), event["value"]["children"][0].clone());
                apply(&state["child"], &json!(missing))
            }
            5 => take(&state["joined"]),
            _ => json!({"type": "finish", "output": events}),
        }
    });
    let engine = tree_engine(store.clone(), &repo.state, parent, &check).await;
    let run = RunId::new("refs").unwrap();
    engine
        .start(tree_params(
            run.as_str(),
            &repo.original,
            WorkspaceKind::Disposable,
            json!({}),
        ))
        .await
        .unwrap();
    let result = settle(&engine, &run).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:#?}");
    let events = result.output.clone().unwrap();
    let reasons: Vec<Value> = [0, 2, 4]
        .into_iter()
        .map(|index| {
            let error = &events[index]["error"];
            assert_eq!(error["code"], "validation_failed", "{error}");
            json!([error["data"]["path"], error["data"]["reason"]])
        })
        .collect();
    assert_eq!(
        reasons,
        [
            json!(["/diff_ref/run", "not_joined"]),
            json!(["/diff_ref/run", "not_joined"]),
            json!(["/diff_ref/ref", "unknown_diff"]),
        ]
    );
    let joined = &events[3]["value"]["children"][0];
    assert_eq!(
        events[5]["value"]["revision"],
        joined["diffs"][0]["revision"]
    );
    assert_eq!(
        result.diffs[0].revision.as_str(),
        joined["diffs"][0]["revision"]
    );

    // Read through the sink directly: the diff of the joined child, then the refusals.
    let sink = StoreArtifacts::new(store.clone());
    let child = RunId::new(joined["run"].as_str().unwrap()).unwrap();
    let reference: ArtifactId = joined["diffs"][0]["ref"].as_str().unwrap().parse().unwrap();
    let diff = sink.joined_diff(&run, &child, &reference).await.unwrap();
    assert_eq!(json!(diff.diff), joined["diffs"][0]);
    assert!(
        diff.text.contains(&format!("+{}", LEFT.trim_end())),
        "{}",
        diff.text
    );
    let error = sink
        .joined_diff(&RunId::new("nowhere").unwrap(), &child, &reference)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::NotFound);
    // A result whose digest does not match the stored diff: not a diff it can apply.
    let stored = store.load(&child).await.unwrap().unwrap();
    let mut record = stored.record.clone();
    record["result"]["diffs"][0]["digest"] = json!(reins_core::hash::digest(b"other"));
    store
        .commit(Commit {
            run: child.clone(),
            owner: "test".to_owned(),
            expected_version: stored.version,
            now_ms: 0,
            record,
            events: Vec::new(),
            effects: Vec::new(),
            artifacts: Vec::new(),
            lease: LeaseChange::Keep,
            force: true,
        })
        .await
        .unwrap();
    let error = sink
        .joined_diff(&run, &child, &reference)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ValidationFailed);
    let data = error.data.as_ref().unwrap();
    assert_eq!(data["reason"], "not_a_diff");
    assert_eq!(data["path"], "/diff_ref/ref");
    check.assert_clean();
}
