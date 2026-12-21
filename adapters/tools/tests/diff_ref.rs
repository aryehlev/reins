//! `workspace.apply_patch` with `diff_ref` (revision 1.4, children C11): the diff of a joined
//! child run, applied only when none of its files changed since the child's base revision.
//!
//! The tool is called directly, the way the engine calls it, with a sink that hands out the
//! children's diffs; `tests/exit.rs` runs the same through the engine and `StoreArtifacts`.

use std::fs;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use reins_core::call::{CancelToken, DeltaSink};
use reins_core::error::errors;
use reins_core::store::ArtifactRecord;
use reins_core::tool::{Reconciliation, Tool, ToolCall, ToolOutput};
use reins_core::workspace::{MemoryWorkspace, OpenWorkspace, RevisionSource, Workspace};
use reins_protocol::common::{ArtifactKind, ArtifactRef, DiffRef, EffectClass, WorkspaceKind};
use reins_protocol::ident::{ArtifactId, Id, RevisionId, RunId, WorkspaceId};
use reins_protocol::{CompiledSchema, ErrorCode, ErrorObject};
use reins_tools::tools::ApplyPatch;
use reins_tools::{ArtifactSink, DirWorkspace, DirWorkspaces, JoinedDiff};
use serde_json::{json, Value};
use tempfile::TempDir;

// ----------------------------------------------------------------------------------------
// Fixtures
// ----------------------------------------------------------------------------------------

/// A sink that stores artifacts and hands out the diffs of the children it was given.
#[derive(Default)]
struct Children {
    stored: Mutex<Vec<ArtifactRecord>>,
    diffs: Mutex<Vec<(RunId, JoinedDiff)>>,
}

#[async_trait]
impl ArtifactSink for Children {
    async fn put(
        &self,
        _run: &RunId,
        artifact: ArtifactRecord,
    ) -> Result<ArtifactRef, ErrorObject> {
        let descriptor = artifact.descriptor.clone();
        self.stored.lock().unwrap().push(artifact);
        Ok(descriptor)
    }

    async fn joined_diff(
        &self,
        _run: &RunId,
        child: &RunId,
        reference: &ArtifactId,
    ) -> Result<JoinedDiff, ErrorObject> {
        self.diffs
            .lock()
            .unwrap()
            .iter()
            .find(|(run, joined)| run == child && joined.diff.reference == *reference)
            .map(|(_, joined)| joined.clone())
            .ok_or_else(|| errors::action_refused("/diff_ref/ref", "unknown_diff", "no such diff"))
    }
}

impl Children {
    /// Hand out `text` as the diff of `child` from `base` to `revision`; its arguments.
    fn add(&self, child: &RunId, base: &RevisionId, revision: &RevisionId, text: String) -> Value {
        let artifact = ArtifactRecord::new(
            ArtifactKind::Diff,
            Some("text/x-diff"),
            text.clone().into_bytes(),
        );
        let diff = DiffRef {
            reference: artifact.descriptor.reference.clone(),
            workspace: WorkspaceId::new("ws_1").unwrap(),
            base_revision: base.clone(),
            revision: revision.clone(),
            bytes: Some(artifact.descriptor.bytes),
            digest: artifact.descriptor.digest.clone(),
            files: None,
        };
        let args = json!({"diff_ref": {"run": child, "ref": diff.reference}});
        self.diffs
            .lock()
            .unwrap()
            .push((child.clone(), JoinedDiff::new(diff, text)));
        args
    }

    fn stored(&self) -> usize {
        self.stored.lock().unwrap().len()
    }
}

/// A sink that only stores artifacts: it keeps the default `joined_diff`.
struct PutOnly;

#[async_trait]
impl ArtifactSink for PutOnly {
    async fn put(
        &self,
        _run: &RunId,
        artifact: ArtifactRecord,
    ) -> Result<ArtifactRef, ErrorObject> {
        Ok(artifact.descriptor)
    }
}

const PARENT: &str = "run_1";

struct Fixture {
    _dir: TempDir,
    provider: DirWorkspaces,
    root: std::path::PathBuf,
    workspace: Arc<DirWorkspace>,
    sink: Arc<Children>,
    tool: ApplyPatch,
}

fn spec(root: &std::path::Path) -> reins_protocol::common::WorkspaceSpec {
    DirWorkspaces::spec(
        WorkspaceKind::Disposable,
        root,
        vec![EffectClass::FsRead, EffectClass::FsWrite],
    )
}

/// The parent's workspace over a repository with `a.txt`, `b.txt` and `c.txt`.
async fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    for (path, content) in [("a.txt", "a\n"), ("b.txt", "b\n"), ("c.txt", "c\n")] {
        fs::write(root.join(path), content).unwrap();
    }
    let provider = DirWorkspaces::new(dir.path().join("state")).unwrap();
    let workspace = provider
        .open_dir(OpenWorkspace {
            run: RunId::new(PARENT).unwrap(),
            id: WorkspaceId::new("ws_1").unwrap(),
            spec: spec(&root),
            parent: None,
            reopen: false,
            source: None,
        })
        .await
        .unwrap();
    let sink = Arc::new(Children::default());
    Fixture {
        _dir: dir,
        provider,
        root,
        workspace,
        tool: ApplyPatch::new(Some(sink.clone() as Arc<dyn ArtifactSink>)),
        sink,
    }
}

impl Fixture {
    /// A child run `key` opened from the parent's revision `base`, which makes `writes`; its
    /// diff, handed out by the sink, as `apply_patch` arguments, and its revision.
    async fn child(
        &self,
        key: &str,
        base: &RevisionId,
        writes: &[(&str, Option<&str>)],
    ) -> (Value, RevisionId) {
        let run = RunId::new(format!("{PARENT}/0/{key}")).unwrap();
        let child = self
            .provider
            .open_dir(OpenWorkspace {
                run: run.clone(),
                id: WorkspaceId::new("ws_1").unwrap(),
                spec: spec(&self.root),
                parent: None,
                reopen: false,
                source: Some(RevisionSource::new(
                    RunId::new(PARENT).unwrap(),
                    WorkspaceId::new("ws_1").unwrap(),
                    base.clone(),
                )),
            })
            .await
            .unwrap();
        assert_eq!(child.base_revision(), *base);
        for (path, content) in writes {
            child
                .write(path, content.map(|text| text.as_bytes().to_vec()))
                .await
                .unwrap();
        }
        let diff = child.diff(base).await.unwrap();
        let revision = diff.revision.clone();
        (self.sink.add(&run, base, &revision, diff.text), revision)
    }

    async fn call(&self, args: &Value) -> ToolCall {
        call(&self.tool, self.workspace.clone(), args).await
    }

    async fn apply(&self, args: &Value) -> Result<Value, ErrorObject> {
        let call = self.call(args).await;
        run_call(&self.tool, call).await.map(|output| output.value)
    }

    fn content(&self, path: &str) -> String {
        fs::read_to_string(self.workspace.path().join(path)).unwrap()
    }
}

async fn call(tool: &dyn Tool, workspace: Arc<dyn Workspace>, args: &Value) -> ToolCall {
    let mut call = ToolCall::for_test(tool.spec().name, args.as_object().unwrap().clone());
    call.run = RunId::new(PARENT).unwrap();
    call.effect = Id::new("effect_1").unwrap();
    call.handle = Some(reins_protocol::common::WorkspaceHandle {
        id: workspace.id().clone(),
        kind: workspace.kind(),
        root: None,
        revision: workspace.revision().await.unwrap(),
        grants: tool.spec().effects.clone(),
    });
    call.workspace = Some(workspace);
    call
}

/// Invoke the tool the way the engine does: arguments that pass the input schema, a value
/// checked against the output schema.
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
        assert!(valid_input, "accepted arguments the schema refuses: {args}");
        if let Err(issues) = output_schema.validate(&output.value) {
            panic!("a value the schema refuses: {issues:?}\n{}", output.value);
        }
    }
    result
}

fn sha(text: &str) -> String {
    reins_core::hash::digest(text.as_bytes()).to_string()
}

fn data(error: &ErrorObject) -> &serde_json::Map<String, Value> {
    error.data.as_ref().expect("the error has data")
}

// ----------------------------------------------------------------------------------------
// Applying
// ----------------------------------------------------------------------------------------

#[tokio::test]
async fn a_joined_childs_diff_applies_when_the_files_it_touches_did_not_change() {
    let fixture = fixture().await;
    let r0 = fixture.workspace.revision().await.unwrap();
    let (left, left_revision) = fixture.child("left", &r0, &[("a.txt", Some("A\n"))]).await;
    let (right, _) = fixture.child("right", &r0, &[("b.txt", Some("B\n"))]).await;

    // The engine cannot see what a diff_ref touches before the call executes.
    let object = left.as_object().unwrap();
    assert_eq!(fixture.tool.paths(object), None);
    assert_eq!(fixture.tool.patch(object), None);

    // The parent is still at the child's base revision: the diff applies, and the parent has
    // the child's revision (revisions are content-addressed across runs).
    let output = fixture.apply(&left).await.unwrap();
    assert_eq!(output["base_revision"], json!(r0));
    assert_eq!(output["revision"], json!(left_revision));
    assert_eq!(
        output["files"],
        json!([{"path": "a.txt", "change": "modified", "base": sha("a\n"), "result": sha("A\n")}])
    );
    assert!(output["diff"]["ref"].is_string(), "{output}");
    assert_eq!(fixture.content("a.txt"), "A\n");

    // The parent moved on, but not in b.txt: the right child's diff applies on top.
    let output = fixture.apply(&right).await.unwrap();
    assert_eq!(output["base_revision"], json!(left_revision));
    assert_eq!(
        output["files"],
        json!([{"path": "b.txt", "change": "modified", "base": sha("b\n"), "result": sha("B\n")}])
    );
    assert_eq!(fixture.content("a.txt"), "A\n");
    assert_eq!(fixture.content("b.txt"), "B\n");
    assert_eq!(fixture.sink.stored(), 2);
}

#[tokio::test]
async fn a_joined_diff_that_overlaps_changes_since_its_base_is_a_conflict() {
    let fixture = fixture().await;
    let r0 = fixture.workspace.revision().await.unwrap();
    let (left, _) = fixture
        .child("left", &r0, &[("c.txt", Some("left\n"))])
        .await;
    let (right, _) = fixture
        .child(
            "right",
            &r0,
            &[("a.txt", Some("A\n")), ("c.txt", Some("right\n"))],
        )
        .await;
    let (same, _) = fixture
        .child("same", &r0, &[("c.txt", Some("left\n"))])
        .await;
    let (mover, _) = fixture
        .child("mover", &r0, &[("b.txt", None), ("d.txt", Some("b\n"))])
        .await;

    fixture.apply(&left).await.unwrap();
    let r1 = fixture.workspace.revision().await.unwrap();

    // Both changed c.txt: stale_revision names the overlap, the base and the current
    // revision, and nothing changes (not even a.txt, which only the right child changed).
    let error = fixture.apply(&right).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::StaleRevision, "{error:?}");
    assert_eq!(data(&error)["paths"], json!(["c.txt"]));
    assert_eq!(data(&error)["expected"], json!(r0));
    assert_eq!(data(&error)["actual"], json!(r1));
    assert!(error.message.contains("run_1/0/right"), "{}", error.message);
    assert_eq!(fixture.workspace.revision().await.unwrap(), r1);
    assert_eq!(fixture.content("a.txt"), "a\n");
    assert_eq!(fixture.content("c.txt"), "left\n");

    // The same change on both sides is a conflict too: the controller decides.
    let error = fixture.apply(&same).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::StaleRevision);
    assert_eq!(data(&error)["paths"], json!(["c.txt"]));

    // Both sides of a rename count: the parent changed the file the child moved.
    fixture
        .workspace
        .write("b.txt", Some(b"parent\n".to_vec()))
        .await
        .unwrap();
    let r2 = fixture.workspace.revision().await.unwrap();
    let error = fixture.apply(&mover).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::StaleRevision);
    assert_eq!(data(&error)["paths"], json!(["b.txt"]));
    assert_eq!(data(&error)["actual"], json!(r2));
    assert!(!fixture.workspace.path().join("d.txt").exists());

    // The controller resolves the conflict with a child opened from the current revision.
    let (merge, merged) = fixture
        .child(
            "merge",
            &r2,
            &[("a.txt", Some("A\n")), ("c.txt", Some("left\nright\n"))],
        )
        .await;
    let output = fixture.apply(&merge).await.unwrap();
    assert_eq!(output["revision"], json!(merged));
    assert_eq!(fixture.content("c.txt"), "left\nright\n");
    assert_eq!(fixture.content("b.txt"), "parent\n");
}

#[tokio::test]
async fn the_overlap_check_reads_other_workspaces_at_the_base_revision() {
    // A workspace that is not a directory workspace: the digests at the base revision come
    // from Workspace::read_at, the overlap from Workspace::diff.
    let parent = MemoryWorkspace::new(
        WorkspaceId::new("ws_1").unwrap(),
        &[
            ("a.txt", "a\n"),
            ("c.txt", "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n"),
        ],
        [EffectClass::FsRead, EffectClass::FsWrite]
            .into_iter()
            .collect(),
    );
    let r0 = parent.revision().await.unwrap();
    let sink = Arc::new(Children::default());
    let tool = ApplyPatch::new(Some(sink.clone() as Arc<dyn ArtifactSink>));
    let mut diffs = Vec::new();
    for (key, path, content) in [
        ("left", "a.txt", "A\n"),
        ("right", "c.txt", "1\n2\n3\n4\n5\n6\n7\n8\n9\nten\n"),
    ] {
        let child = parent
            .fork(WorkspaceId::new(format!("ws_{key}")).unwrap())
            .await
            .unwrap();
        child
            .write(path, Some(content.as_bytes().to_vec()))
            .await
            .unwrap();
        let diff = child.diff(&r0).await.unwrap();
        let run = RunId::new(format!("{PARENT}/0/{key}")).unwrap();
        diffs.push(sink.add(&run, &r0, &diff.revision, diff.text));
    }
    // The parent changes the first line of c.txt: the right child's hunk (the last line) would
    // still apply, but the file changed on both sides.
    parent
        .write("c.txt", Some(b"one\n2\n3\n4\n5\n6\n7\n8\n9\n10\n".to_vec()))
        .await
        .unwrap();
    let r1 = parent.revision().await.unwrap();
    let workspace = parent.clone() as Arc<dyn Workspace>;

    let output = run_call(&tool, call(&tool, workspace.clone(), &diffs[0]).await)
        .await
        .unwrap();
    assert_eq!(output.value["base_revision"], json!(r1));
    assert_eq!(parent.files()["a.txt"], b"A\n");
    let r2 = parent.revision().await.unwrap();

    let error = run_call(&tool, call(&tool, workspace, &diffs[1]).await)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::StaleRevision, "{error:?}");
    assert_eq!(data(&error)["paths"], json!(["c.txt"]));
    assert_eq!(data(&error)["expected"], json!(r0));
    assert_eq!(data(&error)["actual"], json!(r2));
    assert_eq!(parent.revision().await.unwrap(), r2);
}

#[tokio::test]
async fn an_interrupted_diff_ref_apply_is_reconciled() {
    let fixture = fixture().await;
    let r0 = fixture.workspace.revision().await.unwrap();
    let (left, _) = fixture.child("left", &r0, &[("a.txt", Some("A\n"))]).await;
    // The parent moved on in another file.
    fixture
        .workspace
        .write("b.txt", Some(b"B\n".to_vec()))
        .await
        .unwrap();

    let call = fixture.call(&left).await;
    assert!(matches!(
        fixture.tool.reconcile(call.clone()).await,
        Reconciliation::NotApplied
    ));
    run_call(&fixture.tool, call.clone()).await.unwrap();
    let revision = fixture.workspace.revision().await.unwrap();
    match fixture.tool.reconcile(call.clone()).await {
        Reconciliation::Applied(output) => {
            assert_eq!(output.value["reconciled"], true);
            assert_eq!(output.value["revision"], json!(revision));
            assert_eq!(
                output.value["files"],
                json!([{"path": "a.txt", "change": "modified", "base": sha("a\n"), "result": sha("A\n")}])
            );
        }
        other => panic!("expected applied, got {other:?}"),
    }
    // Executing it again is refused: the base no longer holds.
    assert_eq!(
        run_call(&fixture.tool, call.clone())
            .await
            .unwrap_err()
            .code,
        ErrorCode::StaleRevision
    );
    // Changed by someone else afterwards: unknown.
    fixture
        .workspace
        .write("a.txt", Some(b"other\n".to_vec()))
        .await
        .unwrap();
    assert!(matches!(
        fixture.tool.reconcile(call).await,
        Reconciliation::Unknown
    ));
    // A diff the sink does not have: unknown.
    let unknown = json!({"diff_ref": {"run": "run_1/0/left", "ref": "art_missing"}});
    let call = fixture.call(&unknown).await;
    assert!(matches!(
        fixture.tool.reconcile(call).await,
        Reconciliation::Unknown
    ));
}

// ----------------------------------------------------------------------------------------
// Refusals
// ----------------------------------------------------------------------------------------

#[tokio::test]
async fn diff_ref_arguments_are_checked() {
    let fixture = fixture().await;
    let r0 = fixture.workspace.revision().await.unwrap();
    let (left, _) = fixture.child("left", &r0, &[("a.txt", Some("A\n"))]).await;
    let schema = CompiledSchema::compile(fixture.tool.spec().input_schema.as_value()).unwrap();
    assert!(schema.is_valid(&left));
    assert!(schema.is_valid(&json!({"patch": "x"})));

    let both = json!({"patch": "--- a/a.txt\n+++ b/a.txt\n", "diff_ref": left["diff_ref"]});
    let extra = json!({"diff_ref": {"run": "run_1/0/left", "ref": "art_x", "more": 1}});
    let empty = json!({"diff_ref": {"run": "", "ref": "art_x"}});
    let missing = json!({"diff_ref": {"run": "run_1/0/left"}});
    for (args, path) in [
        (&both, None),
        (&extra, Some("/diff_ref")),
        (&empty, Some("/diff_ref/run")),
        (&missing, Some("/diff_ref/ref")),
    ] {
        assert!(!schema.is_valid(args), "{args}");
        let error = fixture.apply(args).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::ValidationFailed, "{args}");
        if let Some(path) = path {
            assert_eq!(data(&error)["path"], json!(path), "{args}");
        }
    }
    assert!(!schema.is_valid(&json!({})));
    assert_eq!(fixture.content("a.txt"), "a\n");
}

#[tokio::test]
async fn diff_refs_the_sink_cannot_give_are_refused() {
    let fixture = fixture().await;
    let r0 = fixture.workspace.revision().await.unwrap();
    let (left, _) = fixture.child("left", &r0, &[("a.txt", Some("A\n"))]).await;
    let workspace = fixture.workspace.clone() as Arc<dyn Workspace>;

    // Without a sink, or with one that does not read the diffs of other runs.
    for tool in [
        ApplyPatch::new(None),
        ApplyPatch::new(Some(Arc::new(PutOnly) as Arc<dyn ArtifactSink>)),
    ] {
        let error = run_call(&tool, call(&tool, workspace.clone(), &left).await)
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::ToolFailed, "{error:?}");
    }

    // The sink's refusal passes through.
    let unknown = json!({"diff_ref": {"run": "run_1/0/left", "ref": "art_missing"}});
    let error = fixture.apply(&unknown).await.unwrap_err();
    assert_eq!(data(&error)["reason"], "unknown_diff");

    // Not a diff, or one that reaches outside the workspace.
    let child = RunId::new("run_1/0/odd").unwrap();
    let r1 = RevisionId::new("rev_other").unwrap();
    let garbage = fixture
        .sink
        .add(&child, &r0, &r1, "not a diff at all".to_owned());
    let error = fixture.apply(&garbage).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::ValidationFailed);
    assert_eq!(data(&error)["reason"], "not_a_diff");
    assert_eq!(data(&error)["path"], "/diff_ref/ref");
    let outside = fixture.sink.add(
        &child,
        &r0,
        &r1,
        "--- a/../outside.txt\n+++ b/../outside.txt\n@@ -0,0 +1 @@\n+x\n".to_owned(),
    );
    let error = fixture.apply(&outside).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::ValidationFailed);

    // Larger than a diff may be.
    let limit = reins_tools::artifacts::MAX_JOINED_DIFF_BYTES;
    let huge = fixture.sink.add(&child, &r0, &r1, "x".repeat(limit + 1));
    let error = fixture.apply(&huge).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::ValidationFailed);
    assert_eq!(data(&error)["reason"], "too_large");
    assert_eq!(data(&error)["limit"], json!(limit));
    assert_eq!(data(&error)["size"], json!(limit + 1));

    assert_eq!(fixture.workspace.revision().await.unwrap(), r0);
}
