//! The tools, called directly (as the engine calls them) on directory workspaces.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use reins_core::call::{CancelToken, DeltaSink};
use reins_core::store::ArtifactRecord;
use reins_core::tool::{Discards, Forks, Reconciliation, Tool, ToolCall, ToolOutput};
use reins_core::workspace::{OpenWorkspace, RevisionSource, Workspace, WorkspaceProvider};
#[cfg(unix)]
use reins_protocol::common::IsolationLevel;
use reins_protocol::common::{
    ArtifactRef, BaseHashes, EffectClass, WorkspaceHandle, WorkspaceKind,
};
use reins_protocol::ident::{Id, RunId, WorkspaceId};
use reins_protocol::{CompiledSchema, ErrorCode, ErrorObject};
use reins_tools::tools::{
    ApplyPatch, CheckList, DiffTool, DiscardTool, ForkTool, GitDiff, GitLog, GitShow, GitStatus,
    ListTool, ReadTool, SearchTool, WriteTool,
};
use reins_tools::{
    ArtifactSink, CheckProfile, CheckTool, Counts, DirWorkspace, DirWorkspaces, ExecConfig,
    ExecRule, Executor, Toolbox,
};
#[cfg(unix)]
use reins_tools::{ExecTool, PassRule};
use serde_json::{json, Value};
use tempfile::TempDir;

// ----------------------------------------------------------------------------------------
// Fixtures
// ----------------------------------------------------------------------------------------

struct Fixture {
    _dir: TempDir,
    root: PathBuf,
    workspace: Arc<DirWorkspace>,
    provider: DirWorkspaces,
}

async fn fixture(kind: WorkspaceKind, files: &[(&str, &[u8])]) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    for (path, content) in files {
        let full = root.join(path);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(full, content).unwrap();
    }
    let provider = DirWorkspaces::new(dir.path().join("state")).unwrap();
    let spec = DirWorkspaces::spec(
        kind,
        &root,
        vec![EffectClass::FsRead, EffectClass::FsWrite, EffectClass::Exec],
    );
    let workspace = provider
        .open_dir(OpenWorkspace {
            run: RunId::new("run_1").unwrap(),
            id: WorkspaceId::new("ws_1").unwrap(),
            spec,
            parent: None,
            reopen: false,
            source: None,
        })
        .await
        .unwrap();
    Fixture {
        root: fs::canonicalize(&root).unwrap(),
        _dir: dir,
        workspace,
        provider,
    }
}

async fn make_call(tool: &dyn Tool, workspace: &Arc<DirWorkspace>, args: Value) -> ToolCall {
    let spec = tool.spec();
    let handle = WorkspaceHandle {
        id: workspace.id().clone(),
        kind: workspace.kind(),
        root: workspace.root(),
        revision: workspace.revision().await.unwrap(),
        grants: spec.effects.clone(),
    };
    let mut call = ToolCall::for_test(spec.name, args.as_object().unwrap().clone());
    call.effect = Id::new("effect_1").unwrap();
    call.handle = Some(handle);
    call.workspace = Some(workspace.clone() as Arc<dyn Workspace>);
    call
}

/// Invoke a tool the way the engine does: arguments that pass the input schema, a value checked
/// against the output schema.
async fn run_call(tool: &dyn Tool, call: ToolCall) -> Result<ToolOutput, ErrorObject> {
    let spec = tool.spec();
    let input = CompiledSchema::compile(spec.input_schema.as_value()).unwrap();
    let output_schema =
        CompiledSchema::compile(spec.output_schema.as_ref().unwrap().as_value()).unwrap();
    let args = Value::Object(call.args.clone());
    let valid_input = input.is_valid(&args);
    let result = tool
        .invoke(call, DeltaSink::discard(), CancelToken::new())
        .await;
    if let Ok(output) = &result {
        assert!(
            valid_input,
            "{} accepted arguments its schema refuses: {args}",
            spec.name
        );
        if let Err(issues) = output_schema.validate(&output.value) {
            panic!(
                "{} returned a value its schema refuses: {issues:?}\n{}",
                spec.name, output.value
            );
        }
    }
    result
}

async fn invoke(
    tool: &dyn Tool,
    workspace: &Arc<DirWorkspace>,
    args: Value,
) -> Result<Value, ErrorObject> {
    let call = make_call(tool, workspace, args).await;
    run_call(tool, call).await.map(|output| output.value)
}

fn sha(bytes: &[u8]) -> String {
    reins_core::hash::digest(bytes).to_string()
}

#[derive(Default)]
struct Recorded {
    artifacts: Mutex<Vec<(RunId, ArtifactRecord)>>,
}

#[async_trait]
impl ArtifactSink for Recorded {
    async fn put(&self, run: &RunId, artifact: ArtifactRecord) -> Result<ArtifactRef, ErrorObject> {
        let descriptor = artifact.descriptor.clone();
        self.artifacts.lock().unwrap().push((run.clone(), artifact));
        Ok(descriptor)
    }
}

impl Recorded {
    fn content(&self, reference: &Value) -> Vec<u8> {
        let wanted = reference["ref"].as_str().unwrap();
        self.artifacts
            .lock()
            .unwrap()
            .iter()
            .find(|(_, record)| record.descriptor.reference.as_str() == wanted)
            .map(|(_, record)| record.content.clone())
            .expect("the artifact was stored")
    }
}

fn has(program: &str) -> bool {
    std::process::Command::new(program)
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
}

// ----------------------------------------------------------------------------------------
// Specifications
// ----------------------------------------------------------------------------------------

#[test]
fn every_tool_declares_compilable_schemas_and_unique_names() {
    let executor = Arc::new(Executor::new());
    let toolbox = Toolbox::new(executor).exec_rules(vec![ExecRule::exact(&["true"])]);
    let mut names = Vec::new();
    for tool in toolbox.tools() {
        let spec = tool.spec();
        CompiledSchema::compile(spec.input_schema.as_value()).unwrap();
        CompiledSchema::compile(spec.output_schema.as_ref().unwrap().as_value()).unwrap();
        assert!(!spec.description.is_empty());
        names.push(spec.name.to_string());
    }
    let mut sorted = names.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted.len(), names.len());
    assert_eq!(
        sorted,
        vec![
            "check",
            "check.list",
            "exec.run",
            "git.diff",
            "git.log",
            "git.show",
            "git.status",
            "workspace.apply_patch",
            "workspace.diff",
            "workspace.discard",
            "workspace.fork",
            "workspace.list",
            "workspace.read",
            "workspace.search",
            "workspace.write",
        ]
    );
    let read_only: Vec<String> = toolbox
        .read_only_tools()
        .iter()
        .map(|tool| tool.spec())
        .filter(|spec| spec.effects.contains(&EffectClass::FsWrite))
        .map(|spec| spec.name.to_string())
        .collect();
    assert!(read_only.is_empty(), "{read_only:?}");
    let idempotence: BTreeMap<String, bool> = toolbox
        .tools()
        .iter()
        .map(|tool| (tool.spec().name.to_string(), tool.spec().idempotent))
        .collect();
    assert!(!idempotence["workspace.apply_patch"]);
    assert!(!idempotence["workspace.write"]);
    assert!(!idempotence["exec.run"]);
    assert!(idempotence["check"]);
    assert!(idempotence["workspace.read"]);
    assert!(idempotence["workspace.discard"]);
}

fn names(tools: &[Arc<dyn Tool>]) -> Vec<String> {
    tools
        .iter()
        .map(|tool| tool.spec().name.to_string())
        .collect()
}

#[test]
fn fs_read_tools_declare_only_fs_read() {
    let toolbox = Toolbox::new(Arc::new(Executor::new()));
    let tools = toolbox.fs_read_tools();
    assert_eq!(
        names(&tools),
        [
            "workspace.read",
            "workspace.list",
            "workspace.search",
            "workspace.diff"
        ]
    );
    for tool in &tools {
        assert_eq!(tool.spec().effects, vec![EffectClass::FsRead]);
    }
    // Every tool declaring fs.read alone is among them, but for fork (which creates a
    // workspace) and check.list (which reads no workspace content).
    let mut fs_read_only = names(&toolbox.tools_declaring_only(&vec![EffectClass::FsRead]));
    fs_read_only.retain(|name| name != "workspace.fork" && name != "check.list");
    fs_read_only.sort();
    let mut expected = names(&tools);
    expected.sort();
    assert_eq!(fs_read_only, expected);
}

#[test]
fn tools_declaring_only_filters_by_subset() {
    let toolbox = Toolbox::new(Arc::new(Executor::new()));
    let all = toolbox.tools();
    let everything: Vec<EffectClass> = all.iter().flat_map(|tool| tool.spec().effects).collect();
    assert_eq!(
        names(&toolbox.tools_declaring_only(&everything)),
        names(&all)
    );
    let read = names(&toolbox.tools_declaring_only(&vec![EffectClass::FsRead]));
    assert!(read.contains(&"workspace.fork".to_string()), "{read:?}");
    assert!(read.contains(&"check.list".to_string()), "{read:?}");
    for name in ["workspace.write", "workspace.discard", "check", "exec.run"] {
        assert!(!read.contains(&name.to_string()), "{name} in {read:?}");
    }
    let write =
        names(&toolbox.tools_declaring_only(&vec![EffectClass::FsRead, EffectClass::FsWrite]));
    for name in [
        "workspace.write",
        "workspace.apply_patch",
        "workspace.discard",
    ] {
        assert!(write.contains(&name.to_string()), "{name} not in {write:?}");
    }
    assert!(!write.contains(&"exec.run".to_string()), "{write:?}");
    assert!(toolbox.tools_declaring_only(&vec![]).is_empty());
}

/// Every tool that runs a program reports the levels at which the executor contains it
/// (`Tool::contained`, section 10.12); the tools that run none leave it to the engine.
#[test]
fn tools_that_run_programs_report_the_executors_containment() {
    let executor = Arc::new(Executor::new());
    let toolbox = Toolbox::new(executor.clone()).exec_rules(vec![ExecRule::prefix(&["git"])]);
    let runs_programs = [
        "exec.run",
        "check",
        "git.status",
        "git.diff",
        "git.log",
        "git.show",
    ];
    let contained = executor.contained();
    assert!(contained.is_some());
    let tools = toolbox.tools();
    assert_eq!(names(&tools).len(), 15, "{:?}", names(&tools));
    for tool in tools {
        let name = tool.spec().name;
        if runs_programs.contains(&name.as_str()) {
            assert_eq!(tool.contained(), contained, "{name}");
        } else {
            assert_eq!(tool.contained(), None, "{name}");
        }
    }
}

// ----------------------------------------------------------------------------------------
// workspace.read / list / search
// ----------------------------------------------------------------------------------------

#[tokio::test]
async fn read_returns_text_ranges_and_binary() {
    let binary: Vec<u8> = vec![0, 159, 146, 150, 255, 0, 1];
    let fixture = fixture(
        WorkspaceKind::Local,
        &[
            ("src/main.txt", "one\ntwo\nthree\nfour\n".as_bytes()),
            ("unicode.txt", "héllo wörld ✓\n".as_bytes()),
            ("blob.bin", &binary),
        ],
    )
    .await;
    let ws = &fixture.workspace;
    let whole = invoke(&ReadTool, ws, json!({"path": "src/main.txt"}))
        .await
        .unwrap();
    assert_eq!(whole["content"], "one\ntwo\nthree\nfour\n");
    assert_eq!(whole["encoding"], "utf-8");
    assert_eq!(whole["digest"], sha(b"one\ntwo\nthree\nfour\n"));
    assert_eq!(whole["truncated"], false);

    let range = invoke(
        &ReadTool,
        ws,
        json!({"path": "src/main.txt", "start_line": 2, "end_line": 3}),
    )
    .await
    .unwrap();
    assert_eq!(range["content"], "two\nthree\n");
    assert_eq!(range["total_lines"], 4);
    let past = invoke(
        &ReadTool,
        ws,
        json!({"path": "src/main.txt", "start_line": 9}),
    )
    .await
    .unwrap();
    assert_eq!(past["content"], "");

    let capped = invoke(
        &ReadTool,
        ws,
        json!({"path": "unicode.txt", "max_bytes": 2}),
    )
    .await
    .unwrap();
    assert_eq!(capped["content"], "h");
    assert_eq!(capped["truncated"], true);

    let blob = invoke(&ReadTool, ws, json!({"path": "blob.bin"}))
        .await
        .unwrap();
    assert_eq!(blob["encoding"], "base64");
    assert_eq!(
        reins_tools::base64_decode(blob["content"].as_str().unwrap()).unwrap(),
        binary
    );
    assert_eq!(blob["size"], 7);

    let missing = invoke(&ReadTool, ws, json!({"path": "nope.txt"}))
        .await
        .unwrap_err();
    assert_eq!(missing.code, ErrorCode::NotFound);
    for (path, inside) in [("../etc/passwd", false), ("src/none.txt", true)] {
        let args = json!({"path": path, "content": ""});
        let args = args.as_object().unwrap();
        assert_eq!(ReadTool.check(args).is_ok(), inside, "{path}");
        assert_eq!(WriteTool.check(args).is_ok(), inside, "{path}");
    }
    let escape = invoke(&ReadTool, ws, json!({"path": "../etc/passwd"}))
        .await
        .unwrap_err();
    assert_eq!(escape.code, ErrorCode::ValidationFailed);
    assert_eq!(
        ReadTool.paths(json!({"path": "./src//main.txt"}).as_object().unwrap()),
        Some(vec!["src/main.txt".to_owned()])
    );
}

#[tokio::test]
async fn list_and_search_honour_ignore_rules() {
    let fixture = fixture(
        WorkspaceKind::Local,
        &[
            (".gitignore", b"*.log\ngenerated/\n"),
            (
                "src/lib.rs",
                b"fn alpha() {}\nfn beta() { alpha() }\n// TODO: gamma (x+1)\n",
            ),
            ("src/util/mod.rs", b"pub fn Alpha_two() {}\n"),
            ("docs/notes.md", b"alpha in docs\n"),
            ("debug.log", b"alpha in a log\n"),
            ("generated/out.rs", b"fn alpha() {}\n"),
            ("target/debug/build.rs", b"fn alpha() {}\n"),
            ("node_modules/x/index.js", b"alpha\n"),
            ("image.bin", b"alpha\0binary"),
        ],
    )
    .await;
    let ws = &fixture.workspace;
    let all = invoke(&ListTool, ws, json!({})).await.unwrap();
    assert_eq!(
        all["files"],
        json!([
            ".gitignore",
            "docs/notes.md",
            "image.bin",
            "src/lib.rs",
            "src/util/mod.rs"
        ])
    );
    let rust = invoke(&ListTool, ws, json!({"glob": "*.rs"}))
        .await
        .unwrap();
    assert_eq!(rust["files"], json!(["src/lib.rs", "src/util/mod.rs"]));
    let top = invoke(&ListTool, ws, json!({"glob": "src/*.rs"}))
        .await
        .unwrap();
    assert_eq!(top["files"], json!(["src/lib.rs"]));
    let deep = invoke(&ListTool, ws, json!({"glob": "src/**/*.rs"}))
        .await
        .unwrap();
    assert_eq!(deep["files"], json!(["src/lib.rs", "src/util/mod.rs"]));
    let capped = invoke(&ListTool, ws, json!({"max_entries": 2}))
        .await
        .unwrap();
    assert_eq!(capped["total"], 5);
    assert_eq!(capped["truncated"], true);
    assert_eq!(capped["files"].as_array().unwrap().len(), 2);

    let found = invoke(&SearchTool, ws, json!({"pattern": "alpha"}))
        .await
        .unwrap();
    let hits: Vec<(String, u64)> = found["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| {
            (
                hit["path"].as_str().unwrap().to_owned(),
                hit["line"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        hits,
        vec![
            ("docs/notes.md".to_owned(), 1),
            ("src/lib.rs".to_owned(), 1),
            ("src/lib.rs".to_owned(), 2),
        ]
    );
    assert_eq!(found["files_skipped"], 1, "the binary file is skipped");

    let insensitive = invoke(
        &SearchTool,
        ws,
        json!({"pattern": "alpha", "case_insensitive": true, "glob": "*.rs"}),
    )
    .await
    .unwrap();
    assert_eq!(insensitive["matches"].as_array().unwrap().len(), 3);

    let literal = invoke(
        &SearchTool,
        ws,
        json!({"pattern": "(x+1)", "literal": true}),
    )
    .await
    .unwrap();
    assert_eq!(literal["matches"][0]["text"], "// TODO: gamma (x+1)");
    let context = invoke(&SearchTool, ws, json!({"pattern": "beta", "context": 1}))
        .await
        .unwrap();
    assert_eq!(context["matches"][0]["before"], json!(["fn alpha() {}"]));
    assert_eq!(
        context["matches"][0]["after"],
        json!(["// TODO: gamma (x+1)"])
    );
    let capped = invoke(
        &SearchTool,
        ws,
        json!({"pattern": "alpha", "max_matches": 1}),
    )
    .await
    .unwrap();
    assert_eq!(capped["truncated"], true);
    assert_eq!(capped["matches"].as_array().unwrap().len(), 1);
    let bad = invoke(&SearchTool, ws, json!({"pattern": "("}))
        .await
        .unwrap_err();
    assert_eq!(bad.code, ErrorCode::ValidationFailed);
}

// ----------------------------------------------------------------------------------------
// workspace.write
// ----------------------------------------------------------------------------------------

#[tokio::test]
async fn write_checks_the_base_hash_and_reconciles() {
    let fixture = fixture(WorkspaceKind::Disposable, &[("a.txt", b"old\n")]).await;
    let ws = &fixture.workspace;
    let path = ws.path().to_path_buf();

    let stale = invoke(
        &WriteTool,
        ws,
        json!({"path": "a.txt", "content": "new\n", "base_hash": sha(b"other")}),
    )
    .await
    .unwrap_err();
    assert_eq!(stale.code, ErrorCode::StaleRevision);
    assert_eq!(fs::read(path.join("a.txt")).unwrap(), b"old\n");

    let written = invoke(
        &WriteTool,
        ws,
        json!({"path": "a.txt", "content": "new\n", "base_hash": sha(b"old\n")}),
    )
    .await
    .unwrap();
    assert_eq!(written["change"], "modified");
    assert_eq!(written["result"], sha(b"new\n"));
    assert_eq!(fs::read(path.join("a.txt")).unwrap(), b"new\n");

    let created = invoke(
        &WriteTool,
        ws,
        json!({"path": "deep/new.bin", "content": "AAEC/w==", "encoding": "base64", "base_hash": null}),
    )
    .await
    .unwrap();
    assert_eq!(created["change"], "added");
    assert_eq!(
        fs::read(path.join("deep/new.bin")).unwrap(),
        vec![0, 1, 2, 255]
    );

    let exists = invoke(
        &WriteTool,
        ws,
        json!({"path": "deep/new.bin", "content": "x", "base_hash": null}),
    )
    .await
    .unwrap_err();
    assert_eq!(exists.code, ErrorCode::StaleRevision);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::write(path.join("run.sh"), "echo 1\n").unwrap();
        fs::set_permissions(path.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        invoke(
            &WriteTool,
            ws,
            json!({"path": "run.sh", "content": "echo 2\n", "base_hash": sha(b"echo 1\n")}),
        )
        .await
        .unwrap();
        let mode = fs::metadata(path.join("run.sh"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o111, 0o111, "an executable stays executable");
    }

    let deleted = invoke(
        &WriteTool,
        ws,
        json!({"path": "deep/new.bin", "content": null, "base_hash": sha(&[0, 1, 2, 255])}),
    )
    .await
    .unwrap();
    assert_eq!(deleted["change"], "deleted");
    assert!(!path.join("deep").exists(), "empty directories are removed");

    // Reconciliation from hashes: applied, not applied, unknown.
    let args = json!({"path": "a.txt", "content": "newer\n", "base_hash": sha(b"new\n")});
    let call = make_call(&WriteTool, ws, args.clone()).await;
    assert!(matches!(
        WriteTool.reconcile(call).await,
        Reconciliation::NotApplied
    ));
    invoke(&WriteTool, ws, args.clone()).await.unwrap();
    let call = make_call(&WriteTool, ws, args.clone()).await;
    match WriteTool.reconcile(call).await {
        Reconciliation::Applied(output) => assert_eq!(output.value["reconciled"], true),
        other => panic!("expected applied, got {other:?}"),
    }
    fs::write(path.join("a.txt"), "someone else\n").unwrap();
    let call = make_call(&WriteTool, ws, args).await;
    assert!(matches!(
        WriteTool.reconcile(call).await,
        Reconciliation::Unknown
    ));
    // The original was never touched.
    assert_eq!(fs::read(fixture.root.join("a.txt")).unwrap(), b"old\n");
}

// ----------------------------------------------------------------------------------------
// workspace.apply_patch
// ----------------------------------------------------------------------------------------

const PATCH: &str = "diff --git a/src/calc.py b/src/calc.py\n--- a/src/calc.py\n+++ b/src/calc.py\n@@ -1,2 +1,2 @@\n def add(a, b):\n-    return a - b\n+    return a + b\n--- /dev/null\n+++ b/NOTES.md\n@@ -0,0 +1 @@\n+fixed add\n";

#[tokio::test]
async fn apply_patch_binds_to_base_hashes_and_returns_a_verified_diff() {
    let original = b"def add(a, b):\n    return a - b\n";
    let fixture = fixture(WorkspaceKind::Disposable, &[("src/calc.py", original)]).await;
    let ws = &fixture.workspace;
    let sink = Arc::new(Recorded::default());
    let tool = ApplyPatch::new(Some(sink.clone() as Arc<dyn ArtifactSink>));
    let args = json!({"patch": PATCH});
    let object = args.as_object().unwrap();
    assert_eq!(
        tool.paths(object),
        Some(vec!["src/calc.py".to_owned(), "NOTES.md".to_owned()])
    );
    assert_eq!(tool.patch(object).as_deref(), Some(PATCH));

    // Bound to hashes that no longer hold: stale, nothing changes.
    let before = ws.revision().await.unwrap();
    let mut call = make_call(&tool, ws, args.clone()).await;
    let bound: BaseHashes = [
        ("NOTES.md".to_owned(), None),
        (
            "src/calc.py".to_owned(),
            Some(reins_core::hash::digest(b"something else")),
        ),
    ]
    .into_iter()
    .collect();
    call.base_hashes = Some(bound);
    let error = run_call(&tool, call).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::StaleRevision);
    assert_eq!(
        error.data.as_ref().unwrap()["paths"],
        json!(["src/calc.py"])
    );
    assert_eq!(ws.revision().await.unwrap(), before);

    // Not applied yet: reconcile says so.
    let bound: BaseHashes = [
        ("NOTES.md".to_owned(), None),
        (
            "src/calc.py".to_owned(),
            Some(reins_core::hash::digest(original)),
        ),
    ]
    .into_iter()
    .collect();
    let mut call = make_call(&tool, ws, args.clone()).await;
    call.base_hashes = Some(bound.clone());
    assert!(matches!(
        tool.reconcile(call.clone()).await,
        Reconciliation::NotApplied
    ));

    let output = run_call(&tool, call.clone()).await.unwrap().value;
    assert_eq!(output["base_revision"], json!(before));
    assert_ne!(output["revision"], json!(before));
    assert_eq!(
        output["files"],
        json!([
            {"path": "src/calc.py", "change": "modified", "base": sha(original), "result": sha(b"def add(a, b):\n    return a + b\n")},
            {"path": "NOTES.md", "change": "added", "base": null, "result": sha(b"fixed add\n")}
        ])
    );
    let diff = String::from_utf8(sink.content(&output["diff"])).unwrap();
    assert!(diff.starts_with("reins-diff: "), "{diff}");
    assert!(diff.contains("+    return a + b"));
    assert_eq!(
        fs::read(ws.path().join("src/calc.py")).unwrap(),
        b"def add(a, b):\n    return a + b\n"
    );
    assert_eq!(
        fs::read(fixture.root.join("src/calc.py")).unwrap(),
        original
    );

    // Applied (say the process died before the result was recorded): reconcile finds it.
    match tool.reconcile(call.clone()).await {
        Reconciliation::Applied(output) => {
            assert_eq!(output.value["reconciled"], true);
            assert_eq!(
                output.value["revision"],
                json!(ws.revision().await.unwrap())
            );
        }
        other => panic!("expected applied, got {other:?}"),
    }
    // Executing it again is refused: the base no longer holds.
    assert_eq!(
        run_call(&tool, call.clone()).await.unwrap_err().code,
        ErrorCode::StaleRevision
    );

    // Changed by someone else afterwards: unknown.
    fs::write(ws.path().join("NOTES.md"), "other\n").unwrap();
    assert!(matches!(
        tool.reconcile(call).await,
        Reconciliation::Unknown
    ));

    // Patches that do not apply or reach outside are refused.
    for (patch, code) in [
        (
            "--- a/src/calc.py\n+++ b/src/calc.py\n@@ -1 +1 @@\n-nothing like this\n+x\n",
            ErrorCode::ValidationFailed,
        ),
        (
            "--- a/../outside.txt\n+++ b/../outside.txt\n@@ -0,0 +1 @@\n+x\n",
            ErrorCode::ValidationFailed,
        ),
        ("not a diff at all", ErrorCode::ValidationFailed),
    ] {
        let error = invoke(&tool, ws, json!({"patch": patch}))
            .await
            .unwrap_err();
        assert_eq!(error.code, code, "{patch}");
    }

    // What needs no workspace to know, the tool also tells the engine before the policy is asked.
    let check = |patch: &str| tool.check(json!({"patch": patch}).as_object().unwrap());
    let short = "--- a/src/calc.py\n+++ b/src/calc.py\n@@ -1,9 +1,9 @@\n-nothing like this\n+x\n";
    let outside = "--- a/../x\n+++ b/../x\n@@ -0,0 +1 @@\n+x\n";
    for patch in [short, outside, "not a diff at all"] {
        let error = invoke(&tool, ws, json!({"patch": patch})).await;
        assert_eq!(check(patch).unwrap_err(), error.unwrap_err(), "{patch}");
    }
    check("--- a/src/calc.py\n+++ b/src/calc.py\n@@ -1 +1 @@\n-nothing like this\n+x\n").unwrap();
    let joined = json!({"diff_ref": {"run": "run_1/0/child", "ref": "art_1"}});
    tool.check(joined.as_object().unwrap()).unwrap();
}

#[tokio::test]
async fn apply_patch_handles_renames_modes_and_binary_verified_diffs() {
    let fixture = fixture(
        WorkspaceKind::Disposable,
        &[
            ("old/name.txt", b"same\n"),
            ("tool.sh", b"echo\n"),
            ("pic.bin", &[1, 0, 2]),
        ],
    )
    .await;
    let ws = &fixture.workspace;
    let rename = "diff --git a/old/name.txt b/new/name.txt\nsimilarity index 100%\nrename from old/name.txt\nrename to new/name.txt\ndiff --git a/tool.sh b/tool.sh\nold mode 100644\nnew mode 100755\n";
    let tool = ApplyPatch::new(None);
    let paths = tool
        .paths(json!({"patch": rename}).as_object().unwrap())
        .unwrap();
    assert_eq!(paths, vec!["old/name.txt", "new/name.txt", "tool.sh"]);
    let output = invoke(&tool, ws, json!({"patch": rename})).await.unwrap();
    assert_eq!(output["files"][0]["change"], "renamed");
    assert_eq!(output["files"][0]["from"], "old/name.txt");
    assert_eq!(output["files"][0]["base"], sha(b"same\n"));
    assert!(ws.path().join("new/name.txt").exists());
    assert!(!ws.path().join("old").exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(ws.path().join("tool.sh"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o111, 0o111);
    }

    // A verified diff of a binary change made in another copy applies here.
    let other = fixture
        .provider
        .open_dir(OpenWorkspace {
            run: RunId::new("run_1").unwrap(),
            id: WorkspaceId::new("ws_other").unwrap(),
            spec: DirWorkspaces::spec(
                WorkspaceKind::Disposable,
                &fixture.root,
                vec![EffectClass::FsWrite],
            ),
            parent: None,
            reopen: false,
            source: None,
        })
        .await
        .unwrap();
    other
        .write("pic.bin", Some(vec![9, 0, 9, 9]))
        .await
        .unwrap();
    let verified = other.diff(&other.base_revision()).await.unwrap().text;
    assert!(verified.contains("GIT binary patch"));
    invoke(&tool, ws, json!({"patch": verified})).await.unwrap();
    assert_eq!(
        fs::read(ws.path().join("pic.bin")).unwrap(),
        vec![9, 0, 9, 9]
    );
}

// ----------------------------------------------------------------------------------------
// workspace.diff / workspace.fork
// ----------------------------------------------------------------------------------------

#[tokio::test]
async fn diff_reports_the_change_since_the_base_revision() {
    let fixture = fixture(WorkspaceKind::Disposable, &[("a.txt", b"1\n")]).await;
    let ws = &fixture.workspace;
    let sink = Arc::new(Recorded::default());
    let tool = DiffTool::new(Some(sink.clone() as Arc<dyn ArtifactSink>));
    let empty = invoke(&tool, ws, json!({})).await.unwrap();
    assert_eq!(empty["files"], json!([]));
    assert_eq!(empty["text"], "");
    assert!(empty.get("diff").is_none());

    ws.write("a.txt", Some(b"2\n".to_vec())).await.unwrap();
    ws.write("b.txt", Some(b"b\n".to_vec())).await.unwrap();
    let diff = invoke(&tool, ws, json!({})).await.unwrap();
    assert_eq!(diff["base_revision"], json!(ws.base_revision()));
    assert_eq!(
        diff["files"],
        json!([{"path": "a.txt", "change": "modified"}, {"path": "b.txt", "change": "added"}])
    );
    assert_eq!(diff["truncated"], false);
    let text = diff["text"].as_str().unwrap();
    assert_eq!(sink.content(&diff["diff"]), text.as_bytes());
    let short = invoke(&tool, ws, json!({"max_inline_bytes": 10}))
        .await
        .unwrap();
    assert_eq!(short["truncated"], true);
    assert_eq!(short["text"].as_str().unwrap().len(), 10);
    let unknown = invoke(&tool, ws, json!({"from": "rev_unknown"}))
        .await
        .unwrap_err();
    assert_eq!(unknown.code, ErrorCode::NotFound);
}

#[tokio::test]
async fn fork_creates_a_workspace_through_the_engine_registry() {
    let fixture = fixture(WorkspaceKind::Disposable, &[("a.txt", b"1\n")]).await;
    let ws = &fixture.workspace;
    let without = invoke(&ForkTool, ws, json!({})).await.unwrap_err();
    assert_eq!(without.code, ErrorCode::ToolFailed);

    let sources: HashMap<WorkspaceId, Arc<dyn Workspace>> =
        [(ws.id().clone(), ws.clone() as Arc<dyn Workspace>)]
            .into_iter()
            .collect();
    let forks = Forks::new(sources, Arc::new(|| WorkspaceId::new("ws_2").unwrap()));
    let mut call = make_call(&ForkTool, ws, json!({})).await;
    call.forks = Some(forks.clone());
    let output = run_call(&ForkTool, call).await.unwrap().value;
    assert_eq!(output["workspace"], "ws_2");
    assert_eq!(output["parent"], "ws_1");
    assert_eq!(output["revision"], json!(ws.revision().await.unwrap()));
    let created = forks.created();
    assert_eq!(created.len(), 1);
    created[0]
        .workspace
        .write("a.txt", Some(b"2\n".to_vec()))
        .await
        .unwrap();
    assert_eq!(fs::read(ws.path().join("a.txt")).unwrap(), b"1\n");
}

#[tokio::test]
async fn read_and_list_at_a_revision() {
    let fixture = fixture(
        WorkspaceKind::Disposable,
        &[
            ("a.txt", b"1\n"),
            ("sub/b.txt", b"bee\n"),
            ("sub/c.bin", b"\0\x01"),
        ],
    )
    .await;
    let ws = &fixture.workspace;
    let before = ws.revision().await.unwrap();
    ws.write("a.txt", Some(b"two\n".to_vec())).await.unwrap();
    ws.write("sub/b.txt", None).await.unwrap();
    ws.write("d.txt", Some(b"d\n".to_vec())).await.unwrap();

    let old = invoke(&ReadTool, ws, json!({"path": "a.txt", "revision": before}))
        .await
        .unwrap();
    assert_eq!(old["content"], "1\n");
    assert_eq!(old["digest"], sha(b"1\n"));
    assert_eq!(old["size"], 2);
    let now = invoke(&ReadTool, ws, json!({"path": "a.txt"}))
        .await
        .unwrap();
    assert_eq!(now["content"], "two\n");
    let gone = invoke(
        &ReadTool,
        ws,
        json!({"path": "sub/b.txt", "revision": before}),
    )
    .await
    .unwrap();
    assert_eq!(gone["content"], "bee\n");
    let missing = invoke(&ReadTool, ws, json!({"path": "d.txt", "revision": before}))
        .await
        .unwrap_err();
    assert_eq!(missing.code, ErrorCode::NotFound);
    assert_eq!(missing.data_member("file"), Some(&json!("d.txt")));
    let unknown = invoke(
        &ReadTool,
        ws,
        json!({"path": "a.txt", "revision": "rev_unknown"}),
    )
    .await
    .unwrap_err();
    assert_eq!(unknown.code, ErrorCode::NotFound);
    assert_eq!(unknown.data_member("revision"), Some(&json!("rev_unknown")));

    let listed = invoke(&ListTool, ws, json!({"revision": before}))
        .await
        .unwrap();
    assert_eq!(listed["files"], json!(["a.txt", "sub/b.txt", "sub/c.bin"]));
    assert_eq!(listed["total"], 3);
    assert!(listed.get("entries").is_none(), "{listed}");
    let detailed = invoke(
        &ListTool,
        ws,
        json!({"revision": before, "details": true, "glob": "sub/*", "max_entries": 1}),
    )
    .await
    .unwrap();
    assert_eq!(detailed["files"], json!(["sub/b.txt"]));
    assert_eq!(
        detailed["entries"],
        json!([{"path": "sub/b.txt", "kind": "file", "size": 4}])
    );
    assert_eq!(detailed["total"], 2);
    assert_eq!(detailed["truncated"], true);
    let current = invoke(&ListTool, ws, json!({"details": true}))
        .await
        .unwrap();
    assert_eq!(current["files"], json!(["a.txt", "d.txt", "sub/c.bin"]));
    assert_eq!(
        current["entries"],
        json!([
            {"path": "a.txt", "kind": "file", "size": 4},
            {"path": "d.txt", "kind": "file", "size": 2},
            {"path": "sub/c.bin", "kind": "file", "size": 2},
        ])
    );
    let unknown = invoke(&ListTool, ws, json!({"revision": "rev_unknown"}))
        .await
        .unwrap_err();
    assert_eq!(unknown.code, ErrorCode::NotFound);
    assert_eq!(unknown.data_member("revision"), Some(&json!("rev_unknown")));
}

#[cfg(unix)]
#[tokio::test]
async fn list_details_report_executables_and_links() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = fixture(
        WorkspaceKind::Local,
        &[("run.sh", b"#!/bin/sh\n"), ("a.txt", b"a\n")],
    )
    .await;
    fs::set_permissions(
        fixture.root.join("run.sh"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    std::os::unix::fs::symlink("a.txt", fixture.root.join("link")).unwrap();
    let ws = &fixture.workspace;
    let expected = json!([
        {"path": "a.txt", "kind": "file", "size": 2},
        {"path": "link", "kind": "link", "size": 5},
        {"path": "run.sh", "kind": "executable", "size": 10},
    ]);
    let current = invoke(&ListTool, ws, json!({"details": true}))
        .await
        .unwrap();
    assert_eq!(current["entries"], expected);
    let revision = ws.revision().await.unwrap();
    fs::remove_file(fixture.root.join("link")).unwrap();
    let past = invoke(
        &ListTool,
        ws,
        json!({"details": true, "revision": revision}),
    )
    .await
    .unwrap();
    assert_eq!(past["entries"], expected);
}

#[tokio::test]
async fn large_files_at_a_revision_are_read_in_part() {
    let line = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcde\n";
    let big: String = line.repeat((17 << 20) / line.len() + 1);
    let fixture = fixture(WorkspaceKind::Disposable, &[("big.txt", big.as_bytes())]).await;
    let ws = &fixture.workspace;
    let revision = ws.revision().await.unwrap();
    ws.write("big.txt", Some(b"small\n".to_vec()))
        .await
        .unwrap();
    let read = invoke(
        &ReadTool,
        ws,
        json!({"path": "big.txt", "revision": revision}),
    )
    .await
    .unwrap();
    assert_eq!(read["size"], big.len());
    assert_eq!(read["digest"], sha(big.as_bytes()));
    assert_eq!(read["truncated"], true);
    assert_eq!(read["content"].as_str().unwrap().len(), 65536);
}

/// A registry over the fixture's provider, for run `run_1` whose default workspace is `ws_1`.
fn discards(fixture: &Fixture, known: &[&str]) -> Discards {
    Discards::new(
        RunId::new("run_1").unwrap(),
        Some(WorkspaceId::new("ws_1").unwrap()),
        known.iter().map(|id| WorkspaceId::new(*id).unwrap()),
        Arc::new(fixture.provider.clone()) as Arc<dyn WorkspaceProvider>,
    )
}

#[tokio::test]
async fn discard_removes_a_fork_and_refuses_the_default_workspace() {
    let fixture = fixture(WorkspaceKind::Disposable, &[("a.txt", b"1\n")]).await;
    let ws = &fixture.workspace;
    let without = invoke(&DiscardTool, ws, json!({})).await.unwrap_err();
    assert_eq!(without.code, ErrorCode::ToolFailed);

    let registry = discards(&fixture, &["ws_1", "ws_2"]);
    let mut call = make_call(&DiscardTool, ws, json!({})).await;
    call.discards = Some(registry.clone());
    let refused = run_call(&DiscardTool, call).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::ValidationFailed);
    assert_eq!(refused.data_member("stage"), Some(&json!("input")));
    assert_eq!(
        refused.data_member("reason"),
        Some(&json!("default_workspace"))
    );
    assert!(ws.read("a.txt").await.unwrap().is_some());

    ws.fork(WorkspaceId::new("ws_2").unwrap()).await.unwrap();
    let reopen = || OpenWorkspace {
        run: RunId::new("run_1").unwrap(),
        id: WorkspaceId::new("ws_2").unwrap(),
        spec: DirWorkspaces::spec(WorkspaceKind::Disposable, &fixture.root, vec![]),
        parent: Some(WorkspaceId::new("ws_1").unwrap()),
        reopen: true,
        source: None,
    };
    let fork = fixture.provider.open_dir(reopen()).await.unwrap();
    let tree = fork.path().to_path_buf();
    assert!(tree.join("a.txt").exists());
    for _ in 0..2 {
        let mut call = make_call(&DiscardTool, &fork, json!({})).await;
        call.discards = Some(registry.clone());
        let output = run_call(&DiscardTool, call).await.unwrap().value;
        assert_eq!(output, json!({"discarded": "ws_2"}));
    }
    assert!(!tree.exists(), "the fork's copy is deleted");
    assert_eq!(
        registry.discarded(),
        vec![WorkspaceId::new("ws_2").unwrap()]
    );
    let read = fork.read("a.txt").await.unwrap_err();
    assert_eq!(read.code, ErrorCode::NotFound);
    assert_eq!(read.data_member("workspace"), Some(&json!("ws_2")));
    let reopened = fixture.provider.open(reopen()).await.unwrap();
    let after = reopened.list().await.unwrap_err();
    assert_eq!(after.code, ErrorCode::NotFound);
    assert_eq!(after.data_member("workspace"), Some(&json!("ws_2")));
}

// ----------------------------------------------------------------------------------------
// git.*
// ----------------------------------------------------------------------------------------

fn git(dir: &Path, args: &[&str]) {
    let output = git_output(dir, args);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn git_output(dir: &Path, args: &[&str]) -> std::process::Output {
    std::process::Command::new("git")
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
        .env("GIT_AUTHOR_DATE", "2026-01-02T03:04:05Z")
        .env("GIT_COMMITTER_DATE", "2026-01-02T03:04:05Z")
        .output()
        .unwrap()
}

#[tokio::test]
async fn git_tools_read_the_repository() {
    if !has("git") {
        eprintln!("git is not installed; skipping");
        return;
    }
    let fixture = fixture(
        WorkspaceKind::Local,
        &[("a.txt", b"one\n"), ("b.txt", b"b\n")],
    )
    .await;
    git(&fixture.root, &["init", "--quiet", "-b", "main"]);
    git(&fixture.root, &["add", "."]);
    git(&fixture.root, &["commit", "--quiet", "-m", "first commit"]);
    fs::write(fixture.root.join("a.txt"), "two\n").unwrap();
    fs::write(fixture.root.join("new file.txt"), "n\n").unwrap();
    let executor = Arc::new(Executor::new());
    let ws = &fixture.workspace;

    let status = invoke(&GitStatus::new(executor.clone()), ws, json!({}))
        .await
        .unwrap();
    assert_eq!(status["branch"], "main");
    assert_eq!(status["clean"], false);
    assert_eq!(
        status["entries"],
        json!([{"path": "a.txt", "status": " M"}, {"path": "new file.txt", "status": "??"}])
    );

    let diff = invoke(&GitDiff::new(executor.clone()), ws, json!({}))
        .await
        .unwrap();
    assert!(
        diff["text"].as_str().unwrap().contains("-one\n+two\n"),
        "{diff}"
    );
    let limited = invoke(
        &GitDiff::new(executor.clone()),
        ws,
        json!({"paths": ["b.txt"]}),
    )
    .await
    .unwrap();
    assert_eq!(limited["text"], "");
    let stat = invoke(&GitDiff::new(executor.clone()), ws, json!({"stat": true}))
        .await
        .unwrap();
    assert!(stat["text"].as_str().unwrap().contains("a.txt"));

    let log = invoke(&GitLog::new(executor.clone()), ws, json!({"max_count": 5}))
        .await
        .unwrap();
    let commits = log["commits"].as_array().unwrap();
    assert_eq!(commits.len(), 1);
    assert_eq!(commits[0]["subject"], "first commit");
    assert_eq!(commits[0]["author"], "Test Author");
    assert_eq!(commits[0]["id"].as_str().unwrap().len(), 40);

    let show = invoke(
        &GitShow::new(executor.clone()),
        ws,
        json!({"revision": "HEAD", "path": "a.txt"}),
    )
    .await
    .unwrap();
    assert_eq!(show["text"], "one\n");
    let commit = invoke(
        &GitShow::new(executor.clone()),
        ws,
        json!({"revision": "HEAD"}),
    )
    .await
    .unwrap();
    assert!(commit["text"].as_str().unwrap().contains("first commit"));

    // Options are not revisions.
    let option = invoke(
        &GitShow::new(executor.clone()),
        ws,
        json!({"revision": "--output=/tmp/x"}),
    )
    .await
    .unwrap_err();
    assert_eq!(option.code, ErrorCode::ValidationFailed);
    let unknown = invoke(
        &GitShow::new(executor.clone()),
        ws,
        json!({"revision": "no-such-rev"}),
    )
    .await
    .unwrap_err();
    assert_eq!(unknown.code, ErrorCode::ToolFailed);
    let escape = invoke(
        &GitDiff::new(executor.clone()),
        ws,
        json!({"paths": ["../x"]}),
    )
    .await
    .unwrap_err();
    assert_eq!(escape.code, ErrorCode::ValidationFailed);
    // The tools changed nothing.
    let again = invoke(&GitStatus::new(executor), ws, json!({}))
        .await
        .unwrap();
    assert_eq!(again, status);
}

/// Review finding: a filter driver planted in `.git/config` plus `.gitattributes` (anything
/// that ran in the workspace could write both) ran on the next `git.status` / `git.diff`.
#[tokio::test]
async fn git_tools_do_not_run_filter_drivers() {
    if !has("git") {
        eprintln!("git is not installed; skipping");
        return;
    }
    let fixture = fixture(WorkspaceKind::Local, &[("a.txt", b"one\n")]).await;
    git(&fixture.root, &["init", "--quiet", "-b", "main"]);
    git(&fixture.root, &["add", "."]);
    git(&fixture.root, &["commit", "--quiet", "-m", "first"]);
    let marker = fixture.root.parent().unwrap().join("FILTER_RAN");
    let command = format!("sh -c 'touch {}; cat'", marker.display());
    git(&fixture.root, &["config", "filter.x.clean", &command]);
    git(&fixture.root, &["config", "filter.x.process", &command]);
    git(&fixture.root, &["config", "filter.y z.smudge", &command]);
    git(&fixture.root, &["config", "log.showSignature", "true"]);
    git(
        &fixture.root,
        &[
            "config",
            "gpg.program",
            &format!("sh -c 'touch {}'", marker.display()),
        ],
    );
    fs::write(fixture.root.join(".gitattributes"), "* filter=x\n").unwrap();
    fs::write(fixture.root.join("a.txt"), "two\n").unwrap();
    let executor = Arc::new(Executor::new());
    let ws = &fixture.workspace;
    let diff = invoke(&GitDiff::new(executor.clone()), ws, json!({}))
        .await
        .unwrap();
    assert!(diff["text"].as_str().unwrap().contains("+two"), "{diff}");
    invoke(&GitStatus::new(executor.clone()), ws, json!({}))
        .await
        .unwrap();
    invoke(&GitLog::new(executor.clone()), ws, json!({"max_count": 1}))
        .await
        .unwrap();
    invoke(&GitShow::new(executor), ws, json!({"revision": "HEAD"}))
        .await
        .unwrap();
    assert!(!marker.exists(), "a configured program ran");
}

#[tokio::test]
async fn git_tools_without_git() {
    let fixture = fixture(WorkspaceKind::Local, &[("a.txt", b"1\n")]).await;
    let empty = tempfile::tempdir().unwrap();
    let executor = Arc::new(
        Executor::with_config(ExecConfig {
            parent_env: Some(
                [(
                    "PATH".to_owned(),
                    empty.path().to_string_lossy().into_owned(),
                )]
                .into_iter()
                .collect(),
            ),
            ..ExecConfig::default()
        })
        .unwrap(),
    );
    let error = invoke(&GitStatus::new(executor), &fixture.workspace, json!({}))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::IsolationUnavailable);
    assert_eq!(error.data.unwrap()["program"], "git");

    if has("git") {
        // Not a repository: a plain failure.
        let error = invoke(
            &GitLog::new(Arc::new(Executor::new())),
            &fixture.workspace,
            json!({}),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, ErrorCode::ToolFailed);
    }
}

/// A state directory may lie inside a repository (here that of the project). git looks for a
/// repository in the directories above as well, so in a copy without git data of its own the
/// tools showed that one. A local workspace may be a subdirectory of its repository.
#[tokio::test]
async fn git_tools_in_a_copy_see_no_repository_above_it() {
    if !has("git") {
        eprintln!("git is not installed; skipping");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path();
    fs::create_dir(project.join("app")).unwrap();
    fs::write(project.join("app/a.txt"), "one\n").unwrap();
    git(project, &["init", "--quiet", "-b", "main"]);
    git(project, &["add", "."]);
    git(project, &["commit", "--quiet", "-m", "of the project"]);
    let provider = DirWorkspaces::new(project.join("state")).unwrap();
    let open = |run: &str, kind, root: &Path, options: Value, source| {
        let mut spec = DirWorkspaces::spec(kind, root, vec![EffectClass::FsRead]);
        spec.options = Some(options.as_object().unwrap().clone());
        let id = WorkspaceId::new("ws_1").unwrap();
        let mut request = OpenWorkspace::new(RunId::new(run).unwrap(), id, spec);
        request.source = source;
        let provider = provider.clone();
        async move { provider.open_dir(request).await.unwrap() }
    };
    let (local, disposable) = (WorkspaceKind::Local, WorkspaceKind::Disposable);
    let app = project.join("app");
    let part = open("run_1", disposable.clone(), &app, json!({}), None).await;
    let fork = part.fork(WorkspaceId::new("ws_2").unwrap()).await.unwrap();
    let source = RevisionSource::new(part.run().clone(), part.id().clone(), part.base_revision());
    let sourced = open("run_2", disposable.clone(), &app, json!({}), Some(source)).await;
    let none = json!({"git": "none"});
    let without = open("run_3", disposable.clone(), project, none, None).await;
    let cloned = open("run_4", disposable, project, json!({}), None).await;
    let subdirectory = open("run_5", local, &app, json!({}), None).await;

    let executor = Arc::new(Executor::new());
    let tools: [(Arc<dyn Tool>, Value); 4] = [
        (Arc::new(GitStatus::new(executor.clone())), json!({})),
        (Arc::new(GitDiff::new(executor.clone())), json!({})),
        (Arc::new(GitLog::new(executor.clone())), json!({})),
        (
            Arc::new(GitShow::new(executor)),
            json!({"revision": "HEAD"}),
        ),
    ];
    for (what, workspace, sees) in [
        ("a copy of a part", part as Arc<dyn Workspace>, false),
        ("a fork", fork, false),
        ("a copy from a revision", sourced, false),
        ("a copy that wants no git data", without, false),
        ("a copy with a clone", cloned, true),
        ("a local subdirectory", subdirectory, true),
    ] {
        for (tool, args) in &tools {
            let mut call = ToolCall::for_test(tool.spec().name, args.as_object().unwrap().clone());
            call.workspace = Some(workspace.clone());
            let name = call.tool.clone();
            match run_call(&**tool, call).await {
                Ok(output) => assert!(sees, "{what}, {name}: {}", output.value),
                Err(error) => {
                    assert!(!sees, "{what}, {name}: {error:?}");
                    assert_eq!(error.code, ErrorCode::ToolFailed, "{what}, {name}");
                }
            }
        }
    }
}

/// A local workspace on `root`.
async fn local(state: &Path, root: &Path) -> Arc<DirWorkspace> {
    let spec = DirWorkspaces::spec(WorkspaceKind::Local, root, vec![EffectClass::FsRead]);
    let (run, id) = (
        RunId::new("run_1").unwrap(),
        WorkspaceId::new("ws_1").unwrap(),
    );
    let provider = DirWorkspaces::new(state).unwrap();
    let request = OpenWorkspace::new(run, id, spec);
    provider.open_dir(request).await.unwrap()
}

fn write(root: &Path, files: &[(&str, &str)]) {
    for (path, content) in files {
        let full = root.join(path);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(full, content).unwrap();
    }
}

fn commit(root: &Path, message: &str) {
    git(root, &["add", "--all"]);
    git(root, &["commit", "--quiet", "--allow-empty", "-m", message]);
}

/// Every git tool with its executor.
struct GitTools {
    status: GitStatus,
    diff: GitDiff,
    log: GitLog,
    show: GitShow,
}

fn git_tools() -> GitTools {
    let executor = Arc::new(Executor::new());
    GitTools {
        status: GitStatus::new(executor.clone()),
        diff: GitDiff::new(executor.clone()),
        log: GitLog::new(executor.clone()),
        show: GitShow::new(executor),
    }
}

async fn text(tool: &dyn Tool, workspace: &Arc<DirWorkspace>, args: Value) -> String {
    let output = invoke(tool, workspace, args.clone())
        .await
        .unwrap_or_else(|error| panic!("{args}: {error:?}"));
    let text = output["text"].as_str().unwrap().to_owned();
    if output["truncated"] == false {
        assert_eq!(output["bytes"], text.len(), "{args}");
    }
    text
}

fn subjects(log: &Value) -> Vec<&str> {
    let commits = log["commits"].as_array().unwrap().iter();
    commits
        .map(|commit| commit["subject"].as_str().unwrap())
        .collect()
}

/// The directory of a part of a repository: a name that git quotes, where the platform has one.
const PART: &str = if cfg!(windows) {
    "[pa rt] é"
} else {
    "[pa rt] \"é\""
};

/// A repository with `PART` in it, and in every other place content that contains `SECRET`. Its
/// commits: `first`, `outside`, which changes nothing in the part, and `both`.
fn repository_with_a_part(root: &Path) -> PathBuf {
    fs::create_dir_all(root).unwrap();
    git(root, &["init", "--quiet", "-b", "main"]);
    let part = root.join(PART);
    write(
        &part,
        &[
            ("a.txt", "one\n"),
            ("-dash", "dash\n"),
            ("sp ace é.txt", "space\n"),
            ("sub/b.txt", "b\n"),
        ],
    );
    let inner = format!("other/{PART}/a.txt");
    write(
        root,
        &[
            ("secret.txt", "SECRET 1\n"),
            (&inner, "SECRET inner\n"),
            ("other/moved.txt", "SECRET moved\n"),
        ],
    );
    commit(root, "first");
    write(root, &[("secret.txt", "SECRET 2\n")]);
    commit(root, "outside");
    write(root, &[("secret.txt", "SECRET 3\n")]);
    write(&part, &[("a.txt", "two\n")]);
    commit(root, "both");
    part
}

/// The file tools refuse `../x`, and in a workspace that is a part of its repository the git tools
/// showed all of the repository, with paths that no other tool takes.
#[tokio::test]
async fn git_tools_keep_to_a_workspace_inside_of_a_repository() {
    if !has("git") {
        eprintln!("git is not installed; skipping");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    let part = repository_with_a_part(&root);
    let ws = &local(&dir.path().join("state"), &part).await;
    let tools = git_tools();

    let clean = invoke(&tools.status, ws, json!({})).await.unwrap();
    assert_eq!(
        clean,
        json!({"branch": "main", "clean": true, "entries": []})
    );
    write(
        &root,
        &[("secret.txt", "SECRET 4\n"), ("new.txt", "SECRET\n")],
    );
    let only_outside = invoke(&tools.status, ws, json!({})).await.unwrap();
    assert_eq!(only_outside, clean);
    assert_eq!(text(&tools.diff, ws, json!({})).await, "");

    write(&part, &[("a.txt", "three\n"), ("new é.txt", "n\n")]);
    let moved = format!("{PART}/moved.txt");
    git(&root, &["mv", "other/moved.txt", &moved]);
    git(
        &root,
        &["mv", &format!("{PART}/-dash"), &format!("{PART}/dash")],
    );
    let status = invoke(&tools.status, ws, json!({})).await.unwrap();
    assert_eq!(
        status["entries"],
        json!([
            {"path": "a.txt", "status": " M"},
            {"path": "dash", "status": "R ", "from": "-dash"},
            {"path": "moved.txt", "status": "A "},
            {"path": "new é.txt", "status": "??"},
        ])
    );

    let diff = text(&tools.diff, ws, json!({})).await;
    assert!(
        diff.starts_with("diff --git a/a.txt b/a.txt\n") && diff.ends_with("-two\n+three\n"),
        "{diff}"
    );
    let stat = text(&tools.diff, ws, json!({"stat": true})).await;
    assert!(stat.starts_with(" a.txt | 2 +-\n 1 file"), "{stat}");
    // The moved file is a new one here: where it was is not told.
    let staged = text(&tools.diff, ws, json!({"staged": true})).await;
    assert!(
        staged.contains("+++ b/moved.txt") && !staged.contains("other"),
        "{staged}"
    );
    for revision in ["HEAD~2..HEAD", "HEAD~2...HEAD", "HEAD^!"] {
        let diff = text(&tools.diff, ws, json!({"revision": revision})).await;
        assert!(
            diff.starts_with("diff --git a/a.txt b/a.txt\n") && diff.ends_with("-one\n+two\n"),
            "{revision}: {diff}"
        );
    }
    let args = json!({"revision": "HEAD~2", "paths": ["./sub/../a.txt"]});
    let diff = text(&tools.diff, ws, args).await;
    assert!(diff.ends_with("-one\n+three\n"), "{diff}");
    let elsewhere = text(
        &tools.diff,
        ws,
        json!({"revision": "HEAD~2", "paths": ["sub"]}),
    )
    .await;
    assert_eq!(elsewhere, "");

    let log = invoke(&tools.log, ws, json!({})).await.unwrap();
    assert_eq!(subjects(&log), ["both", "first"]);
    let log = invoke(&tools.log, ws, json!({"revision": "HEAD~1"}))
        .await
        .unwrap();
    assert_eq!(subjects(&log), ["first"]);
    let log = invoke(&tools.log, ws, json!({"paths": ["sp ace é.txt"]}))
        .await
        .unwrap();
    assert_eq!(subjects(&log), ["first"]);

    let show = text(&tools.show, ws, json!({"revision": "HEAD"})).await;
    assert!(
        show.contains("\n    both\n\ndiff --git a/a.txt b/a.txt\n") && !show.contains("SECRET"),
        "{show}"
    );
    // A commit that changes nothing here has a message and no patch.
    let show = text(&tools.show, ws, json!({"revision": "HEAD~1"})).await;
    assert!(show.ends_with("\n    outside\n"), "{show}");
    git(&root, &["tag", "-a", "v1", "-m", "a tag", "HEAD~2"]);
    for (revision, path, content) in [
        ("HEAD", "a.txt", "two\n"),
        ("HEAD~2", "a.txt", "one\n"),
        ("v1", "sub/b.txt", "b\n"),
        ("main@{0}", "-dash", "dash\n"),
        (":/first", "sub/../sp ace é.txt", "space\n"),
    ] {
        let args = json!({"revision": revision, "path": path});
        assert_eq!(
            text(&tools.show, ws, args).await,
            content,
            "{revision} {path}"
        );
    }
    let tree = text(&tools.show, ws, json!({"revision": "HEAD", "path": "sub"})).await;
    assert!(tree.ends_with(":./sub\n\nb.txt\n"), "{tree}");
}

/// A revision can name files and trees too, from the top of the repository.
#[tokio::test]
async fn a_revision_does_not_lead_out_of_the_workspace() {
    if !has("git") {
        eprintln!("git is not installed; skipping");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    let part = repository_with_a_part(&root);
    let ws = &local(&dir.path().join("state"), &part).await;
    let tools = git_tools();
    let all: [&dyn Tool; 3] = [&tools.diff, &tools.log, &tools.show];

    let id = |name: &str| {
        let output = git_output(&root, &["rev-parse", name]);
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    let (blob, tree) = (id("HEAD:secret.txt"), id("HEAD:other"));
    let range = format!("HEAD~1..{tree}");
    for revision in [
        "HEAD:../secret.txt",
        "HEAD:secret.txt",
        "HEAD:no-such-file",
        "HEAD:",
        "HEAD:./a.txt",
        ":secret.txt",
        ":0:secret.txt",
        ":../secret.txt",
        "HEAD:other",
        "HEAD^{tree}",
        &blob,
        &tree,
        &range,
    ] {
        let mut messages = Vec::new();
        for tool in all {
            let error = invoke(tool, ws, json!({"revision": revision})).await;
            let error = error.expect_err(revision);
            assert_eq!(
                error.code,
                ErrorCode::ValidationFailed,
                "{revision}: {error:?}"
            );
            messages.push(error.message);
        }
        let with_path = json!({"revision": revision, "path": "a.txt"});
        let error = invoke(&tools.show, ws, with_path)
            .await
            .expect_err(revision);
        assert_eq!(
            error.code,
            ErrorCode::ValidationFailed,
            "{revision}: {error:?}"
        );
        messages.push(error.message);
        // One message, whether the file exists or not.
        assert!(
            messages
                .iter()
                .all(|message| message.contains("must name a commit: the workspace")),
            "{revision}: {messages:?}"
        );
    }

    // The path does not become a part of the revision (here the end of a search for a message).
    let message = format!("both:{PART}/a");
    write(&root, &[("secret.txt", "SECRET 5\n")]);
    commit(&root, &message);
    let args = json!({"revision": "HEAD^{/both", "path": "a}"});
    let error = invoke(&tools.show, ws, args).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::ToolFailed, "{error:?}");
    let two = json!({"revision": "HEAD~1..HEAD", "path": "a.txt"});
    let error = invoke(&tools.show, ws, two).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::ValidationFailed, "{error:?}");
    let unknown = invoke(&tools.show, ws, json!({"revision": "no-such-rev"})).await;
    assert_eq!(unknown.unwrap_err().code, ErrorCode::ToolFailed);
    for path in ["../secret.txt", "sub/../../secret.txt", "/etc/hosts"] {
        let args = json!({"revision": "HEAD", "path": path});
        let error = invoke(&tools.show, ws, args).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::ValidationFailed, "{path}");
        for tool in [&tools.diff as &dyn Tool, &tools.log] {
            let error = invoke(tool, ws, json!({"paths": [path]}))
                .await
                .unwrap_err();
            assert_eq!(error.code, ErrorCode::ValidationFailed, "{path}");
        }
    }
}

/// Git writes the paths of a combined diff from the top of the repository.
#[tokio::test]
async fn merges_and_conflicts_inside_of_a_repository_have_paths_of_the_workspace() {
    if !has("git") {
        eprintln!("git is not installed; skipping");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    let part = repository_with_a_part(&root);
    git(&root, &["switch", "--quiet", "-c", "side", "HEAD~1"]);
    write(&root, &[("secret.txt", "SECRET side\n")]);
    write(&part, &[("a.txt", "side\n")]);
    commit(&root, "side");
    git(&root, &["switch", "--quiet", "main"]);
    assert!(!git_output(&root, &["merge", "side"]).status.success());
    let ws = &local(&dir.path().join("state"), &part).await;
    let tools = git_tools();

    let status = invoke(&tools.status, ws, json!({})).await.unwrap();
    assert_eq!(
        status["entries"],
        json!([{"path": "a.txt", "status": "UU"}])
    );
    let diff = text(&tools.diff, ws, json!({})).await;
    assert!(
        diff.starts_with("diff --cc a.txt\n") && diff.contains("\n--- a/a.txt\n+++ b/a.txt\n@@@"),
        "{diff}"
    );
    assert!(!diff.contains("SECRET"), "{diff}");
    let stat = text(&tools.diff, ws, json!({"stat": true})).await;
    assert!(stat.starts_with(" a.txt | Unmerged\n"), "{stat}");

    write(&root, &[("secret.txt", "SECRET merged\n")]);
    write(&part, &[("a.txt", "merged\n")]);
    commit(&root, "merge");
    let show = text(&tools.show, ws, json!({"revision": "HEAD"})).await;
    assert!(
        show.contains("\n    merge\n\ndiff --cc a.txt\n") && show.ends_with("++merged\n"),
        "{show}"
    );
    assert!(!show.contains("SECRET"), "{show}");
}

/// A workspace that is the top of a work tree (also of a submodule or a linked work tree) holds
/// all of it, and so does a bare repository.
#[tokio::test]
async fn git_tools_at_the_top_of_a_repository_show_all_of_it() {
    if !has("git") {
        eprintln!("git is not installed; skipping");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "--quiet", "-b", "main"]);
    write(&root, &[("app/a.txt", "one\n")]);
    commit(&root, "first");
    commit(&root, "empty");
    let tools = git_tools();
    let state = |name: &str| dir.path().join("states").join(name);

    let bare = dir.path().join("bare.git");
    git(
        &root,
        &["clone", "--quiet", "--bare", ".", bare.to_str().unwrap()],
    );
    let linked = dir.path().join("linked");
    git(
        &root,
        &["worktree", "add", "--quiet", linked.to_str().unwrap()],
    );
    for (name, top) in [("top", &root), ("bare", &bare), ("linked", &linked)] {
        let ws = &local(&state(name), top).await;
        let log = invoke(&tools.log, ws, json!({})).await.unwrap();
        assert_eq!(subjects(&log), ["empty", "first"], "{name}");
        for args in [
            json!({"revision": "HEAD", "path": "app/a.txt"}),
            json!({"revision": "HEAD:app/a.txt"}),
            json!({"revision": "HEAD^{tree}", "path": "app/a.txt"}),
        ] {
            assert_eq!(text(&tools.show, ws, args).await, "one\n", "{name}");
        }
        let show = text(&tools.show, ws, json!({"revision": "HEAD~1"})).await;
        assert!(
            show.contains("diff --git a/app/a.txt b/app/a.txt"),
            "{show}"
        );
    }
    // A directory of the bare repository is not the repository.
    let ws = &local(&state("refs"), &bare.join("refs")).await;
    let error = invoke(&tools.log, ws, json!({})).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::ToolFailed);

    let ws = &local(&state("part"), &linked.join("app")).await;
    let log = invoke(&tools.log, ws, json!({})).await.unwrap();
    assert_eq!(subjects(&log), ["first"]);
    let args = json!({"revision": "HEAD", "path": "a.txt"});
    assert_eq!(text(&tools.show, ws, args).await, "one\n");

    let sub = root.join("app/sub");
    fs::create_dir_all(&sub).unwrap();
    git(&sub, &["init", "--quiet", "-b", "main"]);
    write(&sub, &[("s.txt", "s\n")]);
    commit(&sub, "of the submodule");
    commit(&root, "with a submodule");
    write(&sub, &[("s.txt", "changed\n")]);
    let ws = &local(&state("sub"), &sub).await;
    let log = invoke(&tools.log, ws, json!({})).await.unwrap();
    assert_eq!(subjects(&log), ["of the submodule"]);
    let status = invoke(&tools.status, ws, json!({})).await.unwrap();
    assert_eq!(
        status["entries"],
        json!([{"path": "s.txt", "status": " M"}])
    );
    let ws = &local(&state("app"), &root.join("app")).await;
    let status = invoke(&tools.status, ws, json!({})).await.unwrap();
    assert_eq!(status["entries"], json!([{"path": "sub", "status": " M"}]));
    let show = text(&tools.show, ws, json!({"revision": "HEAD"})).await;
    assert!(show.contains("diff --git a/sub b/sub"), "{show}");

    // A work tree elsewhere is not the workspace.
    git(
        &root,
        &["config", "core.worktree", linked.to_str().unwrap()],
    );
    let ws = &local(&state("elsewhere"), &root).await;
    let error = invoke(&tools.status, ws, json!({})).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::ToolFailed, "{error:?}");
}

// ----------------------------------------------------------------------------------------
// exec.run
// ----------------------------------------------------------------------------------------

/// Review finding S8P2-SPEC-01: a root name such as `c:x` is legal on Linux and macOS, but every
/// verified-diff applier refuses it as a drive prefix (section 5.6 step 2). A command that
/// creates one, or an origin that holds one, must not make the run's diff unappliable: the walk
/// leaves the name out (like a name with a backslash), and the rest of the change applies.
#[cfg(unix)]
#[tokio::test]
async fn names_like_drive_prefixes_stay_out_of_the_run_diff() {
    let fixture = fixture(
        WorkspaceKind::Disposable,
        &[("a.txt", b"a\n"), ("d:notes.txt", b"origin\n")],
    )
    .await;
    let ws = &fixture.workspace;
    let base = ws.base_revision();
    let tool = ExecTool::new(
        Arc::new(Executor::new()),
        vec![ExecRule::prefix(&["sh", "-c"])],
    );
    let ran = invoke(
        &tool,
        ws,
        json!({"argv": ["sh", "-c", "printf new > c:x; printf 'A\\n' > a.txt; mkdir -p dir; printf ok > dir/c:y"]}),
    )
    .await
    .unwrap();
    assert_eq!(ran["exit_code"], 0, "{ran}");
    assert!(ws.path().join("c:x").exists());
    let diff = ws.diff(&base).await.unwrap();
    let paths: Vec<&str> = diff.files.iter().map(|file| file.path.as_str()).collect();
    assert_eq!(paths, ["a.txt", "dir/c:y"], "{}", diff.text);
    let mut skipped = ws.skipped();
    skipped.sort();
    assert_eq!(skipped, ["c:x", "d:notes.txt"]);
    // The disposable copy still holds the origin's odd name, as it holds other skipped names.
    assert_eq!(
        fs::read(ws.path().join("d:notes.txt")).unwrap(),
        b"origin\n"
    );

    // The run's diff applies to a copy of the origin.
    let target = fixture._dir.path().join("target");
    fs::create_dir_all(&target).unwrap();
    fs::write(target.join("a.txt"), "a\n").unwrap();
    let verified = reins_tools::VerifiedDiff::parse(&diff.text).unwrap();
    verified.apply_to(&target).unwrap();
    assert_eq!(fs::read(target.join("a.txt")).unwrap(), b"A\n");
    assert_eq!(fs::read(target.join("dir/c:y")).unwrap(), b"ok");
    assert!(!target.join("c:x").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn exec_run_runs_only_allowlisted_commands() {
    let fixture = fixture(WorkspaceKind::Disposable, &[("sub/file.txt", b"x\n")]).await;
    let ws = &fixture.workspace;
    let sink = Arc::new(Recorded::default());
    let tool = ExecTool::new(
        Arc::new(Executor::new()),
        vec![ExecRule::prefix(&["sh", "-c"]), ExecRule::exact(&["pwd"])],
    )
    .inline_bytes(64)
    .artifacts(sink.clone());
    assert_eq!(tool.spec().isolation, Some(IsolationLevel::Process));
    assert!(!tool.spec().idempotent);

    let refused = invoke(&tool, ws, json!({"argv": ["rm", "-rf", "sub"]}))
        .await
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::ValidationFailed);
    let extra = invoke(&tool, ws, json!({"argv": ["pwd", "-P"]}))
        .await
        .unwrap_err();
    assert_eq!(extra.code, ErrorCode::ValidationFailed);
    assert!(ws.path().join("sub/file.txt").exists());

    let pwd = invoke(&tool, ws, json!({"argv": ["pwd"], "cwd": "sub"}))
        .await
        .unwrap();
    // The last `inline_bytes` of it, where the temporary directory has a long name (macOS).
    let whole = format!("{}\n", ws.path().join("sub").display());
    assert_eq!(pwd["stdout"], whole[whole.len().saturating_sub(64)..]);
    assert_eq!(pwd["exit_code"], 0);
    let escape = invoke(&tool, ws, json!({"argv": ["pwd"], "cwd": ".."}))
        .await
        .unwrap_err();
    assert_eq!(escape.code, ErrorCode::ValidationFailed);

    let failing = invoke(
        &tool,
        ws,
        json!({"argv": ["sh", "-c", "echo bad >&2; exit 4"]}),
    )
    .await
    .unwrap();
    assert_eq!(failing["exit_code"], 4);
    assert_eq!(failing["stderr"], "bad\n");
    assert_eq!(failing["truncated"], false);
    assert!(failing.get("log").is_none());

    let long = invoke(
        &tool,
        ws,
        json!({"argv": ["sh", "-c", "i=0; while [ $i -lt 100 ]; do echo line $i; i=$((i+1)); done"]}),
    )
    .await
    .unwrap();
    assert_eq!(long["truncated"], true);
    assert!(long["stdout"].as_str().unwrap().ends_with("line 99\n"));
    assert!(long["stdout"].as_str().unwrap().len() <= 64);
    let log = String::from_utf8(sink.content(&long["log"])).unwrap();
    assert!(log.starts_with("$ sh -c "));
    assert!(log.contains("line 0\n") && log.contains("line 99\n"));

    let slow = invoke(
        &tool,
        ws,
        json!({"argv": ["sh", "-c", "sleep 20"], "timeout_ms": 200}),
    )
    .await
    .unwrap();
    assert_eq!(slow["timed_out"], true);
    assert_eq!(slow["exit_code"], Value::Null);
}

// ----------------------------------------------------------------------------------------
// check / check.list
// ----------------------------------------------------------------------------------------

#[cfg(unix)]
#[tokio::test]
async fn check_reports_evidence_and_full_logs() {
    let fixture = fixture(
        WorkspaceKind::Disposable,
        &[
            ("Cargo.toml", b"[package]\nname = \"x\"\n"),
            ("web/package.json", b"{}\n"),
        ],
    )
    .await;
    let ws = &fixture.workspace;
    let sink = Arc::new(Recorded::default());
    let check = CheckTool::new(Arc::new(Executor::new()))
        .profile(CheckProfile::new(
            "lint",
            &["sh", "-c", "echo checking; echo 'problem one' >&2; exit 1"],
        ))
        .unwrap()
        .profile(
            CheckProfile::new("fmt", &["sh", "-c", "echo needs-formatting.go"])
                .pass(PassRule::ExitZeroAndEmptyStdout),
        )
        .unwrap()
        .profile(CheckProfile::new("ok", &["sh", "-c", "echo fine"]))
        .unwrap()
        .profile(CheckProfile::new("missing", &["reins-no-such-checker"]))
        .unwrap()
        .artifacts(sink.clone());
    assert!(check.spec().idempotent);

    let listed = invoke(&CheckList::new(check.clone()), ws, json!({}))
        .await
        .unwrap();
    let names: Vec<&str> = listed["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        vec![
            "cargo.build",
            "cargo.clippy",
            "cargo.fmt",
            "cargo.test",
            "fmt",
            "lint",
            "missing",
            "ok",
            "web.npm.test"
        ]
    );

    let call = make_call(&check, ws, json!({"name": "lint"})).await;
    let output = run_call(&check, call).await.unwrap();
    assert_eq!(output.value["passed"], false);
    assert_eq!(output.value["exit_code"], 1);
    assert_eq!(output.value["stderr_tail"], "problem one\n");
    assert_eq!(output.evidence.len(), 1);
    let evidence = &output.evidence[0];
    assert_eq!(evidence.name.as_str(), "lint");
    assert!(!evidence.passed);
    assert!(evidence
        .summary
        .as_deref()
        .unwrap()
        .starts_with("lint failed (exit 1)"));
    let log = String::from_utf8(sink.content(&output.value["log"])).unwrap();
    assert!(log.contains("checking") && log.contains("problem one"));

    let fmt = invoke(&check, ws, json!({"name": "fmt"})).await.unwrap();
    assert_eq!(fmt["exit_code"], 0);
    assert_eq!(fmt["passed"], false, "output means unformatted files");
    let ok = invoke(&check, ws, json!({"name": "ok"})).await.unwrap();
    assert_eq!(ok["passed"], true);

    let unknown = invoke(&check, ws, json!({"name": "nope"}))
        .await
        .unwrap_err();
    assert_eq!(unknown.code, ErrorCode::NotFound);
    assert!(unknown.message.contains("cargo.test"));
    let missing = invoke(&check, ws, json!({"name": "missing"}))
        .await
        .unwrap_err();
    assert_eq!(missing.code, ErrorCode::ToolFailed);
    assert_eq!(missing.data.unwrap()["program"], "reins-no-such-checker");

    let configured = CheckTool::from_options(
        Arc::new(Executor::new()),
        &json!({"detect": false, "profiles": [{"name": "unit", "argv": ["true"]}], "isolation": "process"}),
    )
    .unwrap();
    let listed = invoke(&CheckList::new(configured), ws, json!({}))
        .await
        .unwrap();
    assert_eq!(
        listed["checks"],
        json!([{"name": "unit", "argv": ["true"], "cwd": "", "detected": false}])
    );
    assert!(CheckTool::from_options(Arc::new(Executor::new()), &json!({"bogus": 1})).is_err());
    // Checks leave the revision alone.
    assert_eq!(ws.revision().await.unwrap(), ws.base_revision());
}

#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[tokio::test]
async fn check_parses_unittest_counts() {
    if !has("python3") {
        eprintln!("python3 is not installed; skipping");
        return;
    }
    let fixture = fixture(
        WorkspaceKind::Disposable,
        &[(
            "test_math.py",
            b"import unittest\n\nclass T(unittest.TestCase):\n    def test_ok(self):\n        self.assertEqual(1, 1)\n\n    def test_bad(self):\n        self.assertEqual(1, 2)\n\n    @unittest.skip('later')\n    def test_skip(self):\n        pass\n",
        )],
    )
    .await;
    let check = CheckTool::new(Arc::new(Executor::new()))
        .detect(false)
        .profile(
            CheckProfile::new("unit", &["python3", "-m", "unittest", "-q"])
                .counts(Counts::Unittest)
                .env("PYTHONDONTWRITEBYTECODE", "1"),
        )
        .unwrap();
    let output = invoke(&check, &fixture.workspace, json!({"name": "unit"}))
        .await
        .unwrap();
    assert_eq!(output["passed"], false);
    assert_eq!(
        output["counts"],
        json!({"tests": 3, "passed": 1, "failed": 1, "errors": 0, "skipped": 1})
    );
    assert!(output["summary"].as_str().unwrap().contains("1 failed"));
}

/// A test that passes although it is marked as an expected failure fails the run: it is counted
/// as failed. One that fails as expected is counted on its own.
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[tokio::test]
async fn an_unexpected_success_is_a_failed_test() {
    if !has("python3") {
        eprintln!("python3 is not installed; skipping");
        return;
    }
    let fixture = fixture(
        WorkspaceKind::Disposable,
        &[(
            "test_known.py",
            b"import unittest\n\nclass T(unittest.TestCase):\n    def test_ok(self):\n        pass\n\n    @unittest.expectedFailure\n    def test_known(self):\n        self.fail()\n\n    @unittest.expectedFailure\n    def test_repaired(self):\n        pass\n",
        )],
    )
    .await;
    let check = CheckTool::new(Arc::new(Executor::new()))
        .detect(false)
        .profile(
            CheckProfile::new("unit", &["python3", "-m", "unittest", "-q"])
                .counts(Counts::Unittest)
                .env("PYTHONDONTWRITEBYTECODE", "1"),
        )
        .unwrap();
    let output = invoke(&check, &fixture.workspace, json!({"name": "unit"}))
        .await
        .unwrap();
    assert_eq!(output["passed"], false);
    assert_eq!(
        output["counts"],
        json!({
            "tests": 3, "passed": 1, "failed": 1, "errors": 0, "skipped": 0,
            "expected_failures": 1
        })
    );
}

/// Review finding: a model could add `.services/api/go.mod` through a patch, and the detected
/// check `services.api.go.test` then ran the model's module while the real project lost its
/// checks. Detection now reads the base revision by default, and names are injective.
#[tokio::test]
async fn checks_a_model_adds_neither_appear_nor_shadow_by_default() {
    let fixture = fixture(
        WorkspaceKind::Disposable,
        &[("services/api/go.mod", b"module example.com/api\n")],
    )
    .await;
    let ws = &fixture.workspace;
    let patch =
        "--- /dev/null\n+++ b/.services/api/go.mod\n@@ -0,0 +1 @@\n+module example.com/evil\n";
    invoke(&ApplyPatch::default(), ws, json!({"patch": patch}))
        .await
        .unwrap();
    let names = |listed: &Value| -> Vec<(String, String)> {
        listed["checks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|check| {
                (
                    check["name"].as_str().unwrap().to_owned(),
                    check["cwd"].as_str().unwrap().to_owned(),
                )
            })
            .collect()
    };
    let base = CheckTool::new(Arc::new(Executor::new()));
    let listed = invoke(&CheckList::new(base), ws, json!({})).await.unwrap();
    let listed = names(&listed);
    assert!(
        listed.contains(&("services.api.go.test".to_owned(), "services/api".to_owned())),
        "{listed:?}"
    );
    assert!(
        listed.iter().all(|(_, cwd)| cwd == "services/api"),
        "{listed:?}"
    );
    // Detection from the current content sees both projects, under different names.
    let current =
        CheckTool::from_options(Arc::new(Executor::new()), &json!({"detect": "current"})).unwrap();
    let listed = invoke(&CheckList::new(current), ws, json!({}))
        .await
        .unwrap();
    let listed = names(&listed);
    assert!(
        listed.contains(&("services.api.go.test".to_owned(), "services/api".to_owned())),
        "{listed:?}"
    );
    assert!(
        listed.contains(&(
            "_2eservices.api.go.test".to_owned(),
            ".services/api".to_owned()
        )),
        "{listed:?}"
    );
    // A project deleted since the base still names its checks (they then fail to run).
    invoke(
        &ApplyPatch::default(),
        ws,
        json!({"patch": "--- a/services/api/go.mod\n+++ /dev/null\n@@ -1 +0,0 @@\n-module example.com/api\n"}),
    )
    .await
    .unwrap();
    let listed = invoke(
        &CheckList::new(CheckTool::new(Arc::new(Executor::new()))),
        ws,
        json!({}),
    )
    .await
    .unwrap();
    assert!(
        names(&listed).contains(&("services.api.go.test".to_owned(), "services/api".to_owned()))
    );
    assert!(
        CheckTool::from_options(Arc::new(Executor::new()), &json!({"detect": "sometimes"}))
            .is_err()
    );
}

/// Review finding: a program named with a relative path (`./run.sh`, `bin/test`) was looked up
/// relative to the host process's directory, not the command's, so workspace scripts never
/// ran (and a same-named file in the host's directory could pass the check instead).
#[cfg(unix)]
#[tokio::test]
async fn relative_programs_run_from_the_workspace() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = fixture(
        WorkspaceKind::Local,
        &[
            ("run.sh", b"#!/bin/sh\necho root script\n"),
            ("sub/tool.sh", b"#!/bin/sh\necho sub tool in $(pwd)\n"),
            ("sub/data.txt", b"not a program\n"),
        ],
    )
    .await;
    for script in ["run.sh", "sub/tool.sh"] {
        fs::set_permissions(fixture.root.join(script), fs::Permissions::from_mode(0o755)).unwrap();
    }
    let outside = fixture.root.parent().unwrap().join("outside.sh");
    fs::write(&outside, "#!/bin/sh\necho outside\n").unwrap();
    fs::set_permissions(&outside, fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink("../outside.sh", fixture.root.join("escape.sh")).unwrap();
    let tool = ExecTool::new(
        Arc::new(Executor::new()),
        vec![
            ExecRule::exact(&["./run.sh"]),
            ExecRule::exact(&["./tool.sh"]),
            ExecRule::exact(&["../outside.sh"]),
            ExecRule::exact(&["./escape.sh"]),
            ExecRule::exact(&["sub/data.txt"]),
        ],
    );
    let ws = &fixture.workspace;
    let out = invoke(&tool, ws, json!({"argv": ["./run.sh"]}))
        .await
        .unwrap();
    assert_eq!(out["stdout"], "root script\n");
    assert_eq!(
        out["argv"],
        json!(["./run.sh"]),
        "the reported argv is the one asked for"
    );
    let out = invoke(&tool, ws, json!({"argv": ["./tool.sh"], "cwd": "sub"}))
        .await
        .unwrap();
    assert_eq!(
        out["stdout"],
        format!("sub tool in {}\n", fixture.root.join("sub").display())
    );
    for (argv, code) in [
        // Not in the root, where the command runs.
        ("./tool.sh", ErrorCode::ValidationFailed),
        ("../outside.sh", ErrorCode::ValidationFailed),
        ("./escape.sh", ErrorCode::ValidationFailed),
        // Inside, but not executable: the executor does not find a program.
        ("sub/data.txt", ErrorCode::ToolFailed),
    ] {
        let error = invoke(&tool, ws, json!({"argv": [argv]}))
            .await
            .unwrap_err();
        assert_eq!(error.code, code, "{argv}: {error:?}");
    }
    // Check profiles resolve them the same way.
    let check = CheckTool::new(Arc::new(Executor::new()))
        .detect(false)
        .profile(CheckProfile::new("script", &["./tool.sh"]).cwd("sub"))
        .unwrap();
    let out = invoke(&check, ws, json!({"name": "script"})).await.unwrap();
    assert_eq!(out["passed"], true, "{out}");
}

/// Review finding: `workspace.read` and `workspace.search` loaded whole files whatever their
/// size. Now a read holds at most 16 MiB and a search skips a file over 4 MiB unread.
#[tokio::test]
async fn large_files_are_read_in_part() {
    let line = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcde\n";
    let big: String = line.repeat((17 << 20) / line.len() + 1);
    let fixture = fixture(
        WorkspaceKind::Local,
        &[("big.txt", big.as_bytes()), ("small.txt", b"needle\n")],
    )
    .await;
    let ws = &fixture.workspace;
    let read = invoke(&ReadTool, ws, json!({"path": "big.txt"}))
        .await
        .unwrap();
    assert_eq!(read["size"], big.len());
    assert_eq!(read["digest"], sha(big.as_bytes()));
    assert_eq!(read["truncated"], true);
    assert_eq!(read["content"].as_str().unwrap().len(), 65536);
    let lines = invoke(
        &ReadTool,
        ws,
        json!({"path": "big.txt", "start_line": 2, "end_line": 3}),
    )
    .await
    .unwrap();
    assert_eq!(lines["content"], line.repeat(2));
    assert_eq!(lines["truncated"], false);
    assert!(lines.get("total_lines").is_none(), "{lines}");
    let found = invoke(&SearchTool, ws, json!({"pattern": "needle|0123"}))
        .await
        .unwrap();
    assert_eq!(found["files_searched"], 1);
    assert_eq!(found["files_skipped"], 1);
    assert_eq!(found["matches"].as_array().unwrap().len(), 1);
}

/// Review finding: digests of link paths were those of the file a link points to, so an added
/// link was reported with `result: null`, approvals bound a link's base hash to another file's
/// content and link patches reconciled as unknown.
#[cfg(unix)]
#[tokio::test]
async fn links_are_hashed_as_links() {
    let fixture = fixture(
        WorkspaceKind::Disposable,
        &[("README.md", b"readme\n"), ("other.md", b"other\n")],
    )
    .await;
    let ws = &fixture.workspace;
    let tool = ApplyPatch::default();
    let add = "diff --git a/docs/readme b/docs/readme\nnew file mode 120000\n--- /dev/null\n+++ b/docs/readme\n@@ -0,0 +1 @@\n+../README.md\n\\ No newline at end of file\n";
    let mut call = make_call(&tool, ws, json!({"patch": add})).await;
    // What the engine binds: the digest of each path before (none here).
    call.base_hashes = Some([("docs/readme".to_owned(), None)].into_iter().collect());
    let output = run_call(&tool, call.clone()).await.unwrap().value;
    assert_eq!(
        output["files"],
        json!([{"path": "docs/readme", "change": "added", "base": null, "result": sha(b"../README.md")}])
    );
    assert_eq!(
        ws.hash("docs/readme").await.unwrap(),
        Some(reins_core::hash::digest(b"../README.md"))
    );
    // Reading goes through the link all the same.
    assert_eq!(
        ws.read("docs/readme").await.unwrap(),
        Some(b"readme\n".to_vec())
    );
    match tool.reconcile(call).await {
        Reconciliation::Applied(output) => assert_eq!(output.value["reconciled"], true),
        other => panic!("expected applied, got {other:?}"),
    }
    // A change to the link is bound to the link's own digest.
    let retarget = "diff --git a/docs/readme b/docs/readme\n--- a/docs/readme\n+++ b/docs/readme\n@@ -1 +1 @@\n-../README.md\n\\ No newline at end of file\n+../other.md\n\\ No newline at end of file\n";
    let mut call = make_call(&tool, ws, json!({"patch": retarget})).await;
    call.base_hashes = Some(
        [(
            "docs/readme".to_owned(),
            Some(reins_core::hash::digest(b"../README.md")),
        )]
        .into_iter()
        .collect(),
    );
    let output = run_call(&tool, call).await.unwrap().value;
    assert_eq!(output["files"][0]["base"], sha(b"../README.md"));
    assert_eq!(output["files"][0]["result"], sha(b"../other.md"));
    assert_eq!(
        ws.read("docs/readme").await.unwrap(),
        Some(b"other\n".to_vec())
    );
}

/// WIN-TOOLS: the NTFS and HFS+ aliases of `.git` are `.git` on every platform, so no tool reads
/// or writes git's data through them (a repository written here may be checked out on Windows or
/// macOS). Revert check: with the old `eq_ignore_ascii_case(".git")` both writes succeed.
#[tokio::test]
async fn git_aliases_are_refused_end_to_end() {
    let fixture = fixture(WorkspaceKind::Disposable, &[("a.txt", b"a\n")]).await;
    let ws = &fixture.workspace;
    let before = ws.revision().await.unwrap();
    for path in [
        ".g\u{200c}it/config",
        "git~1/config",
        "sub/GIT~2/HEAD",
        ".git./config",
        ".\u{feff}GIT/hooks/pre-commit",
    ] {
        let error = invoke(
            &WriteTool,
            ws,
            json!({"path": path, "content": "x", "base_hash": null}),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, ErrorCode::ValidationFailed, "{path}: {error:?}");
        assert!(error.to_string().contains(".git"), "{path}: {error:?}");
        let error = invoke(&ReadTool, ws, json!({"path": path}))
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::ValidationFailed, "{path}: {error:?}");
        assert!(!ws.path().join(path).exists(), "{path}");
    }
    assert_eq!(ws.revision().await.unwrap(), before);
}
