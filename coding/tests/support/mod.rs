//! Fixtures shared by the engine-level tests: a tiny Python repository with a failing test, the
//! scripted model outputs that fix it, and helpers to look at runs.

#![allow(dead_code)]

pub mod driver;
pub mod http;
pub mod rig;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use reins_core::call::{CancelToken, ProgressSink};
use reins_core::engine::Engine;
use reins_core::model::ScriptedProvider;
use reins_core::tool::{Reconciliation, Tool, ToolCall, ToolOutput};
use reins_protocol::common::ToolSpec;
use reins_protocol::ident::RunId;
use reins_protocol::schema::Definition;
use reins_protocol::ErrorObject;
use reins_tools::tools::ApplyPatch;
use reins_tools::{ArtifactSink, CheckProfile, Counts};
use serde_json::{json, Map, Value};
use tempfile::TempDir;

pub const CALC: &str = "def add(a, b):\n    return a - b\n";
pub const TESTS: &str = "import unittest\n\nfrom calc import add\n\n\nclass AddTest(unittest.TestCase):\n    def test_adds(self):\n        self.assertEqual(add(2, 3), 5)\n\n    def test_zero(self):\n        self.assertEqual(add(0, 0), 0)\n\n\nif __name__ == \"__main__\":\n    unittest.main()\n";
/// A patch that does not fix the bug: add(2, 3) becomes 6.
pub const WRONG_PATCH: &str = "--- a/calc.py\n+++ b/calc.py\n@@ -1,2 +1,2 @@\n def add(a, b):\n-    return a - b\n+    return a * b\n";
/// The fix, after the wrong patch.
pub const RIGHT_PATCH: &str = "--- a/calc.py\n+++ b/calc.py\n@@ -1,2 +1,2 @@\n def add(a, b):\n-    return a * b\n+    return a + b\n";
/// The fix, from the original.
pub const PATCH: &str = "--- a/calc.py\n+++ b/calc.py\n@@ -1,2 +1,2 @@\n def add(a, b):\n-    return a - b\n+    return a + b\n";
pub const FIXED: &str = "def add(a, b):\n    return a + b\n";
/// `calc.py` after the wrong patch.
pub const WRONG: &str = "def add(a, b):\n    return a * b\n";

/// The revision of a workspace holding only `calc.py` with the content `calc`. Revision
/// identifiers are digests of the content (revision 1.4), so the synthetic revisions of the
/// direct `decide` tests are those of real content too.
pub fn revision_of(calc: &str) -> String {
    reins_core::testing::revision_of_files(&[("calc.py", calc)]).to_string()
}
pub const TASK: &str =
    "Make add() in calc.py add its arguments; the tests in test_calc.py must pass.";
/// More than the engine's lease (60 s): the lease of a dead process has expired.
pub const AFTER_LEASE_MS: u64 = 61_000;

/// Whether python3 can run the exit tests. They are a required criterion, so a missing python3
/// fails them loudly; `REINS_SKIP_PYTHON_TESTS=1` skips them explicitly.
pub fn python() -> bool {
    let installed = std::process::Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success());
    if installed {
        return true;
    }
    if std::env::var("REINS_SKIP_PYTHON_TESTS").as_deref() == Ok("1") {
        eprintln!("python3 is not installed; REINS_SKIP_PYTHON_TESTS=1 skips this test");
        return false;
    }
    panic!(
        "these tests need python3 (they run python3 -m unittest); install it, or set \
         REINS_SKIP_PYTHON_TESTS=1 to skip them explicitly"
    );
}

pub fn git_available() -> bool {
    std::process::Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
}

pub fn git(dir: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .args([
            // Newer versions of git start maintenance in the background after a commit.
            "-c",
            "maintenance.auto=false",
            "-c",
            "user.name=Test Author",
            "-c",
            "user.email=author@example.invalid",
            "-c",
            "init.defaultBranch=main",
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

/// A temporary directory with the original checkout and the workspaces' state directory.
pub struct Repo {
    _dir: TempDir,
    pub original: PathBuf,
    pub state: PathBuf,
}

/// The repository: `calc.py` with the bug, `test_calc.py` failing, a README; a git repository
/// with one commit when `with_git` (and git is installed).
pub fn repo(with_git: bool) -> Repo {
    let dir = tempfile::tempdir().unwrap();
    let original = dir.path().join("checkout");
    fs::create_dir_all(&original).unwrap();
    fs::write(original.join("calc.py"), CALC).unwrap();
    fs::write(original.join("test_calc.py"), TESTS).unwrap();
    fs::write(original.join("README.md"), "A calculator.\n").unwrap();
    if with_git && git_available() {
        git(&original, &["init", "-q"]);
        git(&original, &["add", "-A"]);
        git(&original, &["commit", "-q", "-m", "initial"]);
    }
    Repo {
        original: fs::canonicalize(&original).unwrap(),
        state: dir.path().join("state"),
        _dir: dir,
    }
}

/// Every file under `dir` with its bytes and permissions.
pub fn snapshot(dir: &Path) -> BTreeMap<String, (Vec<u8>, u32)> {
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

/// Whether `python3 -m unittest` passes in `dir` (without writing bytecode).
pub fn tests_pass(dir: &Path) -> bool {
    std::process::Command::new("python3")
        .args(["-m", "unittest", "-q"])
        .current_dir(dir)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .unwrap()
        .status
        .success()
}

/// The check profile of the repository.
pub fn profile() -> CheckProfile {
    CheckProfile::new("python.test", &["python3", "-m", "unittest", "-q"])
        .counts(Counts::Unittest)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .timeout_ms(60_000)
}

/// A canonical chat output.
pub fn out(text: &str, calls: &[(&str, &str, Value)], stop: &str) -> Value {
    let calls: Vec<Value> = calls
        .iter()
        .map(|(id, name, args)| json!({"id": id, "name": name, "args": args}))
        .collect();
    json!({
        "text": text,
        "tool_calls": calls,
        "stop": stop,
        "usage": {"input_tokens": 100, "output_tokens": 20}
    })
}

pub fn call(id: &str, name: &str, args: Value) -> Value {
    out("", &[(id, name, args)], "tool_calls")
}

/// The model's side of the exit scenario: search, read, a wrong patch, end of turn; after the
/// repair message the right patch, then a summary.
pub fn fix_script() -> Vec<Value> {
    vec![
        call(
            "toolu_01",
            "workspace.search",
            json!({"pattern": "def add"}),
        ),
        call("toolu_02", "workspace.read", json!({"path": "calc.py"})),
        call(
            "toolu_03",
            "workspace.apply_patch",
            json!({"patch": WRONG_PATCH}),
        ),
        out("I changed add().", &[], "end"),
        call(
            "toolu_04",
            "workspace.apply_patch",
            json!({"patch": RIGHT_PATCH}),
        ),
        out("Fixed add() to return a + b.", &[], "end"),
    ]
}

/// A scripted provider answering the role `coder` with `outputs`, in order.
pub fn scripted(role: &str, outputs: &[Value]) -> Arc<ScriptedProvider> {
    let mut provider = ScriptedProvider::new();
    for output in outputs {
        provider = provider.respond_value(role, output.clone());
    }
    Arc::new(provider)
}

/// The chat requests a scripted provider received; each must be canonical.
pub fn requests(provider: &ScriptedProvider) -> Vec<Map<String, Value>> {
    provider
        .calls()
        .into_iter()
        .map(|call| {
            let args = Value::Object(call.args.clone());
            if let Err(issues) = Definition::CHAT_REQUEST.validate(&args) {
                panic!("a model request is not a canonical ChatRequest: {issues:?}");
            }
            call.args
        })
        .collect()
}

/// The text of the last message of a chat request.
pub fn last_text(request: &Map<String, Value>) -> String {
    let message = request["messages"].as_array().unwrap().last().unwrap();
    match &message["content"] {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| block["text"].as_str().or(block["content"].as_str()))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Every durable event of a run, as JSON.
pub async fn events(engine: &Engine, run: &RunId) -> Vec<Value> {
    let mut all = Vec::new();
    let mut after = 0;
    loop {
        let page = engine.events(run, after, Some(1000), None).await.unwrap();
        let count = page.events.len();
        for event in page.events {
            let value = serde_json::to_value(&event).unwrap();
            after = value["seq"].as_u64().unwrap_or(after);
            all.push(value);
        }
        if count < 1000 {
            return all;
        }
    }
}

/// `workspace.apply_patch`, counting its executions.
pub struct Counted {
    pub inner: ApplyPatch,
    pub executions: Arc<AtomicUsize>,
}

impl Counted {
    pub fn new(sink: Arc<dyn ArtifactSink>, executions: Arc<AtomicUsize>) -> Self {
        Self {
            inner: ApplyPatch::new(Some(sink)),
            executions,
        }
    }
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
