//! Named pipes (and other special files) in a workspace never block a read.
//!
//! Opening a named pipe for reading waits until a writer opens it, so every path of the crate that
//! opens a file checks first that it is a regular file and opens it without blocking. Each
//! operation below runs on a thread of its own; when it does not finish in time, the test opens
//! the pipe for writing (which lets a blocked reader's open return) and fails, so that a regression
//! fails these tests instead of hanging the test run.

#![cfg(unix)]

use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use reins_core::call::{CancelToken, DeltaSink};
use reins_core::tool::{Tool, ToolCall};
use reins_core::workspace::{OpenWorkspace, Workspace};
use reins_protocol::common::{BaseHashes, EffectClass, WorkspaceHandle, WorkspaceKind};
use reins_protocol::ident::{Id, RunId, WorkspaceId};
use reins_protocol::{ErrorCode, ErrorObject};
use reins_tools::tools::{ApplyPatch, DiffTool, ReadTool, SearchTool, WriteTool};
use reins_tools::{DirWorkspace, DirWorkspaces, VerifiedDiff};
use serde_json::{json, Value};

/// How long one operation may take. Generous: a correct read of a pipe returns at once.
const PROMPT: Duration = Duration::from_secs(20);

fn mkfifo(path: &Path) {
    let status = Command::new("mkfifo")
        .arg(path)
        .status()
        .expect("mkfifo runs");
    assert!(status.success(), "mkfifo {} failed", path.display());
}

/// Run `operation` on a thread with its own runtime and return its result. When it does not
/// finish within [`PROMPT`], release whatever blocks on `pipes` and fail.
fn promptly<T: Send + 'static>(
    pipes: &[PathBuf],
    what: &str,
    operation: impl Future<Output = T> + Send + 'static,
) -> T {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("a runtime");
        let _ = sender.send(runtime.block_on(operation));
    });
    match receiver.recv_timeout(PROMPT) {
        Ok(value) => value,
        Err(_) => {
            for pipe in pipes {
                let pipe = pipe.clone();
                // Each open for writing lets one reader blocked in its open go on (it then reads
                // the end of the file). The thread stays blocked once nobody reads any more; it
                // ends with the test process.
                std::thread::spawn(move || {
                    for _ in 0..64 {
                        if fs::OpenOptions::new().write(true).open(&pipe).is_err() {
                            break;
                        }
                    }
                });
            }
            panic!("{what} blocked on a named pipe");
        }
    }
}

/// `validation_failed` naming `file`, with the reason `not a regular file`.
fn assert_not_regular(error: &ErrorObject, file: &str) {
    assert_eq!(error.code, ErrorCode::ValidationFailed, "{error:?}");
    assert_eq!(
        error.data_member("reason"),
        Some(&json!("not a regular file")),
        "{error:?}"
    );
    assert_eq!(error.data_member("file"), Some(&json!(file)), "{error:?}");
    assert_eq!(
        error.data_member("stage"),
        Some(&json!("input")),
        "{error:?}"
    );
    assert!(error.message.contains(file), "{error:?}");
}

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    state: PathBuf,
    /// The pipes of the fixture, released when an operation blocks.
    pipes: Vec<PathBuf>,
}

/// A repository with `notes.txt`, a named pipe `pipe`, a link `pipe-link` to it, and a pipe
/// `docs/AGENTS.md`.
fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    fs::create_dir_all(root.join("docs")).unwrap();
    fs::write(root.join("notes.txt"), "first line\nneedle here\n").unwrap();
    mkfifo(&root.join("pipe"));
    mkfifo(&root.join("docs/AGENTS.md"));
    std::os::unix::fs::symlink("pipe", root.join("pipe-link")).unwrap();
    let root = fs::canonicalize(&root).unwrap();
    Fixture {
        pipes: vec![root.join("pipe"), root.join("docs/AGENTS.md")],
        root,
        state: dir.path().join("state"),
        _dir: dir,
    }
}

impl Fixture {
    fn open(&self, kind: WorkspaceKind, id: &str) -> Arc<DirWorkspace> {
        let provider = DirWorkspaces::new(&self.state).unwrap();
        let spec = DirWorkspaces::spec(
            kind,
            &self.root,
            vec![EffectClass::FsRead, EffectClass::FsWrite, EffectClass::Exec],
        );
        let request = OpenWorkspace {
            run: RunId::new("run_1").unwrap(),
            id: WorkspaceId::new(id).unwrap(),
            spec,
            parent: None,
            reopen: false,
            source: None,
        };
        promptly(&self.pipes, "opening the workspace", async move {
            provider.open_dir(request).await
        })
        .unwrap()
    }

    /// Run a workspace operation promptly.
    fn on<T: Send + 'static, F: Future<Output = T> + Send + 'static>(
        &self,
        workspace: &Arc<DirWorkspace>,
        what: &str,
        operation: impl FnOnce(Arc<DirWorkspace>) -> F,
    ) -> T {
        promptly(&self.pipes, what, operation(workspace.clone()))
    }

    /// Invoke a tool promptly on the workspace.
    fn tool(
        &self,
        tool: Arc<dyn Tool>,
        workspace: &Arc<DirWorkspace>,
        args: Value,
    ) -> Result<Value, ErrorObject> {
        let name = tool.spec().name.to_string();
        let workspace = workspace.clone();
        promptly(&self.pipes, &name, async move {
            let handle = WorkspaceHandle {
                id: workspace.id().clone(),
                kind: workspace.kind(),
                root: workspace.root(),
                revision: workspace.revision().await.unwrap(),
                grants: tool.spec().effects.clone(),
            };
            let mut call = ToolCall::for_test(tool.spec().name, args.as_object().unwrap().clone());
            call.effect = Id::new("effect_1").unwrap();
            call.handle = Some(handle);
            call.workspace = Some(workspace as Arc<dyn Workspace>);
            tool.invoke(call, DeltaSink::discard(), CancelToken::new())
                .await
                .map(|output| output.value)
        })
    }
}

#[test]
fn reads_of_a_named_pipe_fail_at_once_with_not_a_regular_file() {
    let fixture = fixture();
    let workspace = fixture.open(WorkspaceKind::Local, "ws_1");
    // Directly, and through a link that leads to the pipe.
    for path in ["pipe", "pipe-link", "docs/AGENTS.md"] {
        let owned = path.to_owned();
        let error = fixture
            .on(&workspace, "Workspace::read", move |ws| async move {
                ws.read(&owned).await
            })
            .unwrap_err();
        assert_not_regular(&error, path);
        let owned = path.to_owned();
        let error = fixture
            .on(
                &workspace,
                "Workspace::read_limited",
                move |ws| async move { ws.read_limited(&owned, 0).await },
            )
            .unwrap_err();
        assert_not_regular(&error, path);
    }
    // The digest of the pipe itself; a link is hashed as a link, without opening its target.
    let error = fixture
        .on(&workspace, "Workspace::hash", |ws| async move {
            ws.hash("pipe").await
        })
        .unwrap_err();
    assert_not_regular(&error, "pipe");
    let link = fixture
        .on(&workspace, "Workspace::hash of a link", |ws| async move {
            ws.hash("pipe-link").await
        })
        .unwrap();
    assert_eq!(link, Some(reins_core::hash::digest(b"pipe")));
    let error = fixture
        .on(&workspace, "DirWorkspace::entry", |ws| async move {
            ws.entry("pipe").await
        })
        .unwrap_err();
    assert_not_regular(&error, "pipe");
    // Regular files still read.
    let notes = fixture
        .on(&workspace, "Workspace::read of a file", |ws| async move {
            ws.read("notes.txt").await
        })
        .unwrap();
    assert_eq!(notes.as_deref(), Some(&b"first line\nneedle here\n"[..]));
}

#[test]
fn listings_revisions_and_diffs_skip_named_pipes() {
    let fixture = fixture();
    let workspace = fixture.open(WorkspaceKind::Local, "ws_1");
    let base = workspace.base_revision();
    let listed = fixture
        .on(&workspace, "Workspace::list", |ws| async move {
            ws.list().await
        })
        .unwrap();
    assert_eq!(listed, ["notes.txt", "pipe-link"]);
    let revision = fixture
        .on(&workspace, "Workspace::revision", |ws| async move {
            ws.revision().await
        })
        .unwrap();
    assert_eq!(revision, base);
    let mut skipped = workspace.skipped();
    skipped.sort();
    assert_eq!(skipped, ["docs/AGENTS.md", "pipe"]);
    fs::write(fixture.root.join("notes.txt"), "changed\n").unwrap();
    let from = base.clone();
    let diff = fixture
        .on(&workspace, "Workspace::diff", move |ws| async move {
            ws.diff(&from).await
        })
        .unwrap();
    assert_eq!(diff.files.len(), 1, "{}", diff.text);
    assert_eq!(diff.files[0].path, "notes.txt");
    let manifest = fixture
        .on(&workspace, "DirWorkspace::manifest", |ws| async move {
            ws.manifest().await
        })
        .unwrap();
    assert!(!manifest.1.contains_key("pipe"));
}

#[test]
fn changes_that_touch_a_named_pipe_are_refused_at_once() {
    let fixture = fixture();
    let workspace = fixture.open(WorkspaceKind::Local, "ws_1");
    let error = fixture
        .on(&workspace, "Workspace::write", |ws| async move {
            ws.write("pipe", Some(b"data\n".to_vec())).await
        })
        .unwrap_err();
    assert_not_regular(&error, "pipe");
    let patch = "--- a/pipe\n+++ b/pipe\n@@ -1 +1 @@\n-a\n+b\n";
    let error = fixture
        .on(&workspace, "Workspace::apply_diff", move |ws| async move {
            ws.apply_diff(patch, &BaseHashes::new()).await
        })
        .unwrap_err();
    assert_not_regular(&error, "pipe");
    // Expected base hashes are checked without opening the pipe either.
    let expected: BaseHashes = [("pipe".to_owned(), None)].into_iter().collect();
    let error = fixture
        .on(
            &workspace,
            "Workspace::apply_diff (bound)",
            move |ws| async move {
                ws.apply_diff(
                    "--- a/notes.txt\n+++ b/notes.txt\n@@ -1 +1 @@\n-first line\n+line one\n",
                    &expected,
                )
                .await
            },
        )
        .unwrap_err();
    assert_not_regular(&error, "pipe");
    assert!(fixture.root.join("pipe").exists());
    assert_eq!(
        fs::read_to_string(fixture.root.join("notes.txt")).unwrap(),
        "first line\nneedle here\n"
    );
}

#[test]
fn the_file_tools_never_block_on_a_named_pipe() {
    let fixture = fixture();
    let workspace = fixture.open(WorkspaceKind::Local, "ws_1");
    // A direct read names the argument and the file.
    for path in ["pipe", "pipe-link"] {
        let error = fixture
            .tool(Arc::new(ReadTool), &workspace, json!({"path": path}))
            .unwrap_err();
        assert_not_regular(&error, path);
        assert_eq!(error.data_member("path"), Some(&json!("/path")));
    }
    // A search skips what it cannot read as a file.
    let found = fixture
        .tool(
            Arc::new(SearchTool),
            &workspace,
            json!({"pattern": "needle"}),
        )
        .unwrap();
    assert_eq!(found["matches"].as_array().unwrap().len(), 1, "{found}");
    assert_eq!(found["matches"][0]["path"], "notes.txt");
    assert_eq!(found["files_searched"], 1);
    assert_eq!(found["files_skipped"], 1);
    // The diff of the run leaves pipes out.
    let diff = fixture
        .tool(Arc::new(DiffTool::new(None)), &workspace, json!({}))
        .unwrap();
    assert_eq!(diff["files"], json!([]));
    // A write and a patch of the pipe are refused.
    let error = fixture
        .tool(
            Arc::new(WriteTool),
            &workspace,
            json!({"path": "pipe", "content": "data\n", "base_hash": null}),
        )
        .unwrap_err();
    assert_not_regular(&error, "pipe");
    assert_eq!(error.data_member("path"), Some(&json!("/path")));
    let error = fixture
        .tool(
            Arc::new(ApplyPatch::new(None)),
            &workspace,
            json!({"patch": "--- a/pipe\n+++ b/pipe\n@@ -1 +1 @@\n-a\n+b\n"}),
        )
        .unwrap_err();
    assert_not_regular(&error, "pipe");
}

#[test]
fn disposable_copies_and_forks_leave_named_pipes_out() {
    let fixture = fixture();
    let workspace = fixture.open(WorkspaceKind::Disposable, "ws_copy");
    assert!(workspace.path().join("notes.txt").is_file());
    assert!(!workspace.path().join("pipe").exists());
    assert!(fs::symlink_metadata(workspace.path().join("docs/AGENTS.md")).is_err());
    let listed = fixture
        .on(&workspace, "Workspace::list of the copy", |ws| async move {
            ws.list().await
        })
        .unwrap();
    assert_eq!(listed, ["notes.txt", "pipe-link"]);
    // The link was copied; it leads nowhere in the copy, so a read finds no file.
    let read = fixture
        .on(
            &workspace,
            "Workspace::read of the copied link",
            |ws| async move { ws.read("pipe-link").await },
        )
        .unwrap();
    assert_eq!(read, None);
}

#[test]
fn a_host_checkout_with_a_named_pipe_is_refused_at_once() {
    let fixture = fixture();
    let workspace = fixture.open(WorkspaceKind::Disposable, "ws_copy");
    let base = workspace.base_revision();
    let diff = fixture
        .on(&workspace, "writing in the copy", move |ws| async move {
            ws.write("notes.txt", Some(b"changed\n".to_vec())).await?;
            ws.diff(&base).await
        })
        .unwrap();
    let verified = VerifiedDiff::parse(&diff.text).unwrap();
    // The host's checkout has a pipe where the diff changes a file.
    let checkout = tempfile::tempdir().unwrap();
    let pipe = checkout.path().join("notes.txt");
    mkfifo(&pipe);
    let pipes = vec![pipe.clone()];
    let dir = checkout.path().to_path_buf();
    let (check, apply) = promptly(&pipes, "VerifiedDiff::apply_to", async move {
        (verified.check(&dir), verified.apply_to(&dir))
    });
    // Section 5.6, step 4: `data.reason` `not_regular` and `data.file`.
    for error in [check.unwrap_err(), apply.unwrap_err()] {
        assert_eq!(error.code, ErrorCode::ValidationFailed, "{error:?}");
        assert_eq!(
            error.data_member("reason"),
            Some(&json!("not_regular")),
            "{error:?}"
        );
        assert_eq!(
            error.data_member("file"),
            Some(&json!("notes.txt")),
            "{error:?}"
        );
        assert_eq!(
            error.data_member("stage"),
            Some(&json!("input")),
            "{error:?}"
        );
    }
    let kind = fs::symlink_metadata(&pipe).unwrap().file_type();
    assert!(std::os::unix::fs::FileTypeExt::is_fifo(&kind));
}

/// Review finding: the `ignore` crate opened every `.gitignore` it met whatever it was, so a
/// named pipe called `.gitignore` (or a link to one) blocked opening the workspace, listings,
/// searches and copies until a writer came. Such a file is now never opened: a pipe is skipped
/// like any other, a link is content but its target is not read as rules (as in git), and the
/// `.gitignore` files that are regular files still apply.
#[test]
fn a_named_pipe_called_gitignore_never_blocks_a_walk() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    for sub in ["src", "docs", "lib"] {
        fs::create_dir_all(root.join(sub)).unwrap();
    }
    fs::write(root.join("notes.txt"), "needle\n").unwrap();
    fs::write(root.join("src/.gitignore"), "*.log\n").unwrap();
    fs::write(root.join("src/main.rs"), "// needle\n").unwrap();
    fs::write(root.join("src/debug.log"), "needle\n").unwrap();
    fs::write(root.join("docs/guide.md"), "needle\n").unwrap();
    fs::write(root.join("lib/util.txt"), "needle\n").unwrap();
    // At the root, in a directory, and a link in a third directory that leads to the first.
    mkfifo(&root.join(".gitignore"));
    mkfifo(&root.join("docs/.gitignore"));
    std::os::unix::fs::symlink("../.gitignore", root.join("lib/.gitignore")).unwrap();
    let root = fs::canonicalize(&root).unwrap();
    let fixture = Fixture {
        pipes: vec![root.join(".gitignore"), root.join("docs/.gitignore")],
        root,
        state: dir.path().join("state"),
        _dir: dir,
    };
    let workspace = fixture.open(WorkspaceKind::Local, "ws_1");
    let content = [
        "docs/guide.md",
        "lib/.gitignore",
        "lib/util.txt",
        "notes.txt",
        "src/.gitignore",
        "src/main.rs",
    ];
    let listed = fixture
        .on(&workspace, "Workspace::list", |ws| async move {
            ws.list().await
        })
        .unwrap();
    assert_eq!(listed, content);
    let mut skipped = workspace.skipped();
    skipped.sort();
    assert_eq!(skipped, [".gitignore", "docs/.gitignore"]);
    let base = workspace.base_revision();
    let revision = fixture
        .on(&workspace, "Workspace::revision", |ws| async move {
            ws.revision().await
        })
        .unwrap();
    assert_eq!(revision, base);
    let found = fixture
        .tool(
            Arc::new(SearchTool),
            &workspace,
            json!({"pattern": "needle"}),
        )
        .unwrap();
    let mut matched: Vec<&str> = found["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|found| found["path"].as_str().unwrap())
        .collect();
    matched.sort_unstable();
    assert_eq!(
        matched,
        ["docs/guide.md", "lib/util.txt", "notes.txt", "src/main.rs"],
        "{found}"
    );
    // A disposable copy walks the tree too; it leaves the pipes and the ignored file out.
    let copy = fixture.open(WorkspaceKind::Disposable, "ws_copy");
    assert!(copy.path().join("src/main.rs").is_file());
    assert!(!copy.path().join("src/debug.log").exists());
    assert!(fs::symlink_metadata(copy.path().join(".gitignore")).is_err());
    assert!(fs::symlink_metadata(copy.path().join("docs/.gitignore")).is_err());
    let listed = fixture
        .on(&copy, "Workspace::list of the copy", |ws| async move {
            ws.list().await
        })
        .unwrap();
    assert_eq!(listed, content);
}
