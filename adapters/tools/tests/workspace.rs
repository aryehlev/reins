//! Directory workspaces: confinement, revisions, base hashes, disposable copies, forks.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use reins_core::workspace::{OpenWorkspace, Workspace, WorkspaceProvider};
use reins_protocol::common::{EffectClass, WorkspaceKind};
use reins_protocol::ident::{RunId, WorkspaceId};
use reins_protocol::ErrorCode;
use reins_tools::workspace::PlatformRules;
use reins_tools::{DirWorkspace, DirWorkspaces};
use serde_json::{json, Value};
use tempfile::TempDir;

fn grants() -> Vec<EffectClass> {
    vec![EffectClass::FsRead, EffectClass::FsWrite, EffectClass::Exec]
}

struct Fixture {
    _dir: TempDir,
    root: PathBuf,
    state: PathBuf,
    provider: DirWorkspaces,
}

fn make(files: &[(&str, &str)]) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    for (path, content) in files {
        let full = root.join(path);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(full, content).unwrap();
    }
    let state = dir.path().join("state");
    let provider = DirWorkspaces::new(&state).unwrap();
    Fixture {
        root: fs::canonicalize(&root).unwrap(),
        state,
        provider,
        _dir: dir,
    }
}

fn request(kind: WorkspaceKind, root: &Path, options: Option<Value>) -> OpenWorkspace {
    let mut spec = DirWorkspaces::spec(kind, root, grants());
    spec.options = options.map(|value| value.as_object().unwrap().clone());
    OpenWorkspace {
        run: RunId::new("run_1").unwrap(),
        id: WorkspaceId::new("ws_1").unwrap(),
        spec,
        parent: None,
        reopen: false,
        source: None,
    }
}

async fn open(fixture: &Fixture, kind: WorkspaceKind) -> Arc<DirWorkspace> {
    fixture
        .provider
        .open_dir(request(kind, &fixture.root, None))
        .await
        .unwrap()
}

/// Every file under `dir` (except `.git`) with its bytes.
fn snapshot(dir: &Path) -> BTreeMap<String, Vec<u8>> {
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
                .replace(std::path::MAIN_SEPARATOR, "/");
            let kind = entry.file_type().unwrap();
            if rel == ".git" {
                continue;
            }
            if kind.is_symlink() {
                let target = fs::read_link(&path).unwrap();
                files.insert(rel, format!("-> {}", target.display()).into_bytes());
            } else if kind.is_dir() {
                stack.push(path);
            } else {
                files.insert(rel, fs::read(&path).unwrap());
            }
        }
    }
    files
}

fn sha(bytes: &[u8]) -> String {
    reins_core::hash::digest(bytes).to_string()
}

fn expect(
    pairs: &[(&str, Option<&[u8]>)],
) -> BTreeMap<String, Option<reins_protocol::ident::Digest>> {
    pairs
        .iter()
        .map(|(path, content)| ((*path).to_owned(), content.map(reins_core::hash::digest)))
        .collect()
}

const PATCH: &str = "--- a/src/lib.txt\n+++ b/src/lib.txt\n@@ -1,2 +1,2 @@\n one\n-two\n+TWO\n";

#[tokio::test]
async fn paths_are_confined() {
    let fixture = make(&[("a.txt", "a\n")]);
    let outside = fixture.root.parent().unwrap().join("secret.txt");
    fs::write(&outside, "secret\n").unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside, fixture.root.join("escape")).unwrap();
        std::os::unix::fs::symlink(fixture.root.parent().unwrap(), fixture.root.join("updir"))
            .unwrap();
        std::os::unix::fs::symlink("a.txt", fixture.root.join("inside")).unwrap();
    }
    let workspace = open(&fixture, WorkspaceKind::Local).await;
    for bad in [
        "../secret.txt",
        "a/../../secret.txt",
        "/etc/passwd",
        "",
        ".",
        "a\\b",
        "a\0b",
        ".git/config",
        "C:/x",
    ] {
        let error = workspace.read(bad).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::ValidationFailed, "{bad:?}");
        let error = workspace.write(bad, Some(b"x".to_vec())).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::ValidationFailed, "{bad:?}");
    }
    // `..` that stays inside is fine.
    assert_eq!(
        workspace.read("sub/../a.txt").await.unwrap(),
        Some(b"a\n".to_vec())
    );
    #[cfg(unix)]
    {
        for bad in ["escape", "updir/secret.txt"] {
            let error = workspace.read(bad).await.unwrap_err();
            assert_eq!(error.code, ErrorCode::ValidationFailed, "{bad}");
            assert!(
                error.to_string().contains("leaves the workspace"),
                "{error:?}"
            );
            let error = workspace
                .write(bad, Some(b"pwned".to_vec()))
                .await
                .unwrap_err();
            assert_eq!(error.code, ErrorCode::ValidationFailed, "{bad}");
        }
        // A link inside the root is read through, but never written through.
        assert_eq!(
            workspace.read("inside").await.unwrap(),
            Some(b"a\n".to_vec())
        );
        let error = workspace
            .write("inside", Some(b"b\n".to_vec()))
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::ValidationFailed);
        // A patch cannot reach out either.
        let patch =
            "--- a/updir/secret.txt\n+++ b/updir/secret.txt\n@@ -1 +1 @@\n-secret\n+pwned\n";
        let error = workspace
            .apply_diff(patch, &BTreeMap::new())
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::ValidationFailed);
    }
    assert_eq!(fs::read(&outside).unwrap(), b"secret\n");
    assert_eq!(fs::read(fixture.root.join("a.txt")).unwrap(), b"a\n");
}

#[tokio::test]
async fn revisions_name_content_and_are_incremental() {
    let fixture = make(&[("a.txt", "a\n"), ("src/lib.txt", "one\ntwo\n")]);
    let workspace = open(&fixture, WorkspaceKind::Local).await;
    let first = workspace.revision().await.unwrap();
    assert_eq!(first, workspace.base_revision());
    assert!(first.as_str().starts_with("rev_"));
    assert_eq!(workspace.revision().await.unwrap(), first);

    // Same content elsewhere: same revision.
    let other = make(&[("a.txt", "a\n"), ("src/lib.txt", "one\ntwo\n")]);
    let twin = open(&other, WorkspaceKind::Local).await;
    assert_eq!(twin.revision().await.unwrap(), first);

    // A change outside the workspace API is seen, even with the same size and an mtime in the
    // same tick.
    fs::write(fixture.root.join("a.txt"), "b\n").unwrap();
    let second = workspace.revision().await.unwrap();
    assert_ne!(second, first);
    fs::write(fixture.root.join("a.txt"), "a\n").unwrap();
    assert_eq!(workspace.revision().await.unwrap(), first);

    // Mode is content too.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = fixture.root.join("a.txt");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        let exec = workspace.revision().await.unwrap();
        assert_ne!(exec, first);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(workspace.revision().await.unwrap(), first);
    }

    // Ignored files and default ignores do not count.
    fs::write(fixture.root.join(".gitignore"), "*.log\n").unwrap();
    let with_ignore = workspace.revision().await.unwrap();
    for (path, content) in [
        ("debug.log", "x"),
        ("target/debug/out", "x"),
        ("node_modules/m/index.js", "x"),
        ("pkg/__pycache__/m.pyc", "x"),
        (".venv/bin/python", "x"),
        (".git/HEAD", "ref: refs/heads/main\n"),
    ] {
        let full = fixture.root.join(path);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(full, content).unwrap();
    }
    assert_eq!(workspace.revision().await.unwrap(), with_ignore);
    let listed = workspace.list().await.unwrap();
    assert_eq!(listed, vec![".gitignore", "a.txt", "src/lib.txt"]);
}

#[tokio::test]
async fn changes_check_base_hashes_and_change_nothing_when_stale() {
    let fixture = make(&[("src/lib.txt", "one\ntwo\n")]);
    let workspace = open(&fixture, WorkspaceKind::Local).await;
    let base = workspace.revision().await.unwrap();

    let stale = expect(&[("src/lib.txt", Some(b"one\nzwei\n"))]);
    let error = workspace.apply_diff(PATCH, &stale).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::StaleRevision);
    let data = error.data.as_ref().unwrap();
    assert_eq!(data["paths"], json!(["src/lib.txt"]));
    assert_eq!(data["actual"], json!(base.as_str()));
    assert_eq!(
        fs::read(fixture.root.join("src/lib.txt")).unwrap(),
        b"one\ntwo\n"
    );

    let good = expect(&[("src/lib.txt", Some(b"one\ntwo\n"))]);
    let after = workspace.apply_diff(PATCH, &good).await.unwrap();
    assert_ne!(after, base);
    assert_eq!(
        fs::read(fixture.root.join("src/lib.txt")).unwrap(),
        b"one\nTWO\n"
    );

    // Applying again: the base hash no longer matches.
    let error = workspace.apply_diff(PATCH, &good).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::StaleRevision);

    // The diff from the base names the change and reverts it.
    let diff = workspace.diff(&base).await.unwrap();
    assert_eq!(diff.base_revision, base);
    assert_eq!(diff.revision, after);
    assert_eq!(diff.files.len(), 1);
    assert!(diff.text.contains("-two\n+TWO\n"), "{}", diff.text);
    let reverted = workspace
        .revert(&diff.text, &expect(&[("src/lib.txt", Some(b"one\nTWO\n"))]))
        .await
        .unwrap();
    assert_eq!(reverted, base);

    // A verified diff states its own base hashes; a stale one is refused without `expected`.
    let error = workspace
        .revert(&diff.text, &BTreeMap::new())
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::StaleRevision);
    assert_eq!(workspace.revision().await.unwrap(), base);

    // A creation expects absence.
    let create = "--- /dev/null\n+++ b/new.txt\n@@ -0,0 +1 @@\n+new\n";
    let present = expect(&[("new.txt", Some(b"other"))]);
    assert_eq!(
        workspace
            .apply_diff(create, &present)
            .await
            .unwrap_err()
            .code,
        ErrorCode::StaleRevision
    );
    workspace
        .apply_diff(create, &expect(&[("new.txt", None)]))
        .await
        .unwrap();
    assert_eq!(fs::read(fixture.root.join("new.txt")).unwrap(), b"new\n");

    // A patch that does not apply changes nothing.
    let wrong = "--- a/src/lib.txt\n+++ b/src/lib.txt\n@@ -1,2 +1,2 @@\n one\n-three\n+3\n";
    let before = workspace.revision().await.unwrap();
    let error = workspace
        .apply_diff(wrong, &BTreeMap::new())
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ValidationFailed);
    assert_eq!(workspace.revision().await.unwrap(), before);

    // A multi-file patch whose second file does not apply writes neither.
    let half = "--- a/new.txt\n+++ b/new.txt\n@@ -1 +1 @@\n-new\n+newer\n--- a/src/lib.txt\n+++ b/src/lib.txt\n@@ -1 +1 @@\n-nope\n+x\n";
    assert!(workspace.apply_diff(half, &BTreeMap::new()).await.is_err());
    assert_eq!(fs::read(fixture.root.join("new.txt")).unwrap(), b"new\n");
    // No temporary files are left behind.
    assert!(snapshot(&fixture.root)
        .keys()
        .all(|path| !path.contains(".reins-tmp")));
}

#[tokio::test]
async fn disposable_workspaces_never_touch_the_original() {
    let fixture = make(&[
        ("src/lib.txt", "one\ntwo\n"),
        ("keep.txt", "keep\n"),
        (".gitignore", "build/\n"),
        ("build/out.bin", "cache"),
    ]);
    let before = snapshot(&fixture.root);
    let workspace = open(&fixture, WorkspaceKind::Disposable).await;
    assert_ne!(workspace.path(), fixture.root.as_path());
    assert!(workspace
        .path()
        .starts_with(fs::canonicalize(&fixture.state).unwrap()));
    assert_eq!(workspace.origin(), Some(fixture.root.as_path()));
    // Ignored files are not copied by default.
    assert!(!workspace.path().join("build/out.bin").exists());

    let base = workspace.revision().await.unwrap();
    let local = fixture
        .provider
        .open_dir(OpenWorkspace {
            id: WorkspaceId::new("ws_local").unwrap(),
            ..request(WorkspaceKind::Local, &fixture.root, None)
        })
        .await
        .unwrap();
    assert_eq!(local.revision().await.unwrap(), base);

    workspace.apply_diff(PATCH, &BTreeMap::new()).await.unwrap();
    workspace.write("keep.txt", None).await.unwrap();
    workspace
        .write("added/deep/file.txt", Some(b"x".to_vec()))
        .await
        .unwrap();
    assert_eq!(snapshot(&fixture.root), before);
    assert_eq!(local.revision().await.unwrap(), base);
    assert_ne!(workspace.revision().await.unwrap(), base);

    // copy_ignored brings build output along.
    let copied = fixture
        .provider
        .open_dir(OpenWorkspace {
            id: WorkspaceId::new("ws_2").unwrap(),
            ..request(
                WorkspaceKind::Disposable,
                &fixture.root,
                Some(json!({"copy_ignored": true})),
            )
        })
        .await
        .unwrap();
    assert_eq!(
        fs::read(copied.path().join("build/out.bin")).unwrap(),
        b"cache"
    );
    assert_eq!(copied.revision().await.unwrap(), base);

    // Unknown options are configuration errors.
    let error = fixture
        .provider
        .open_dir(OpenWorkspace {
            id: WorkspaceId::new("ws_3").unwrap(),
            ..request(
                WorkspaceKind::Disposable,
                &fixture.root,
                Some(json!({"nope": 1})),
            )
        })
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ValidationFailed);
}

#[cfg(unix)]
#[tokio::test]
async fn disposable_copies_retarget_links_into_the_copy() {
    let fixture = make(&[("data/real.txt", "real\n")]);
    std::os::unix::fs::symlink("data/real.txt", fixture.root.join("relative")).unwrap();
    std::os::unix::fs::symlink(
        fixture.root.join("data/real.txt"),
        fixture.root.join("absolute"),
    )
    .unwrap();
    let workspace = open(&fixture, WorkspaceKind::Disposable).await;
    let copy = workspace.path();
    assert_eq!(
        fs::read_link(copy.join("relative")).unwrap(),
        Path::new("data/real.txt")
    );
    let absolute = fs::read_link(copy.join("absolute")).unwrap();
    assert!(!absolute.starts_with(&fixture.root), "{absolute:?}");
    assert_eq!(fs::read(copy.join("absolute")).unwrap(), b"real\n");
    // Writing through the copy's link target leaves the original alone.
    workspace
        .write("data/real.txt", Some(b"changed\n".to_vec()))
        .await
        .unwrap();
    assert_eq!(
        fs::read(fixture.root.join("data/real.txt")).unwrap(),
        b"real\n"
    );
    assert_eq!(fs::read(copy.join("absolute")).unwrap(), b"changed\n");
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .args([
            // Newer versions of git start maintenance in the background after a commit.
            "-c",
            "maintenance.auto=false",
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
        ])
        .args(args)
        .current_dir(reins_tools::path::for_programs(dir))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", dir)
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn has_git() -> bool {
    std::process::Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
}

#[tokio::test]
async fn disposable_copies_of_repositories_get_their_own_clone() {
    if !has_git() {
        eprintln!("git is not installed; skipping");
        return;
    }
    let fixture = make(&[("src/lib.txt", "one\ntwo\n"), ("README", "r\n")]);
    git(&fixture.root, &["init", "--quiet", "-b", "main"]);
    git(&fixture.root, &["add", "."]);
    git(&fixture.root, &["commit", "--quiet", "-m", "first"]);
    // An uncommitted change travels with the copy.
    fs::write(fixture.root.join("README"), "changed\n").unwrap();
    let before = snapshot(&fixture.root);
    let head = git(&fixture.root, &["rev-parse", "HEAD"]);

    let workspace = open(&fixture, WorkspaceKind::Disposable).await;
    assert!(workspace.has_git());
    let copy = workspace.path().to_path_buf();
    assert_eq!(git(&copy, &["rev-parse", "HEAD"]), head);
    assert_eq!(git(&copy, &["status", "--porcelain"]), " M README\n");
    assert_eq!(git(&copy, &["remote"]), "");
    workspace.apply_diff(PATCH, &BTreeMap::new()).await.unwrap();
    assert_eq!(
        git(&copy, &["status", "--porcelain"]),
        " M README\n M src/lib.txt\n"
    );
    // The original repository is untouched, its git data included.
    assert_eq!(snapshot(&fixture.root), before);
    assert_eq!(
        git(&fixture.root, &["status", "--porcelain"]),
        " M README\n"
    );

    // git: none
    let plain = fixture
        .provider
        .open_dir(OpenWorkspace {
            id: WorkspaceId::new("ws_plain").unwrap(),
            ..request(
                WorkspaceKind::Disposable,
                &fixture.root,
                Some(json!({"git": "none"})),
            )
        })
        .await
        .unwrap();
    assert!(!plain.has_git());
    assert!(!plain.path().join(".git").exists());
    assert_eq!(plain.revision().await.unwrap(), workspace.base_revision());
}

#[tokio::test]
async fn forks_are_disposable_copies_of_the_current_content() {
    let fixture = make(&[("src/lib.txt", "one\ntwo\n")]);
    let workspace = open(&fixture, WorkspaceKind::Disposable).await;
    workspace
        .write("extra.txt", Some(b"e\n".to_vec()))
        .await
        .unwrap();
    let current = workspace.revision().await.unwrap();
    let fork = workspace
        .fork(WorkspaceId::new("ws_2").unwrap())
        .await
        .unwrap();
    assert_eq!(fork.kind(), WorkspaceKind::Disposable);
    assert_eq!(fork.base_revision(), current);
    assert_eq!(fork.revision().await.unwrap(), current);
    fork.apply_diff(PATCH, &BTreeMap::new()).await.unwrap();
    assert_ne!(fork.revision().await.unwrap(), current);
    assert_eq!(workspace.revision().await.unwrap(), current);
    // The fork can diff from its parent's revisions (same run, same object store).
    let diff = fork.diff(&workspace.base_revision()).await.unwrap();
    let paths: Vec<_> = diff.files.iter().map(|file| file.path.clone()).collect();
    assert_eq!(paths, vec!["extra.txt", "src/lib.txt"]);

    // Reopening (as the engine does on recovery, with the root's spec and a parent) finds it.
    let provider = DirWorkspaces::new(&fixture.state).unwrap();
    let reopened = provider
        .open(OpenWorkspace {
            id: WorkspaceId::new("ws_2").unwrap(),
            parent: Some(WorkspaceId::new("ws_1").unwrap()),
            reopen: true,
            ..request(WorkspaceKind::Disposable, &fixture.root, None)
        })
        .await
        .unwrap();
    assert_eq!(
        reopened.revision().await.unwrap(),
        fork.revision().await.unwrap()
    );
    assert_eq!(reopened.base_revision(), current);
}

#[tokio::test]
async fn workspaces_reopen_after_a_restart() {
    let fixture = make(&[("a.txt", "a\n")]);
    let workspace = open(&fixture, WorkspaceKind::Disposable).await;
    let base = workspace.base_revision();
    workspace
        .write("a.txt", Some(b"b\n".to_vec()))
        .await
        .unwrap();
    let changed = workspace.revision().await.unwrap();
    drop(workspace);

    let provider = DirWorkspaces::new(&fixture.state).unwrap();
    let reopened = provider
        .open(OpenWorkspace {
            reopen: true,
            ..request(WorkspaceKind::Disposable, &fixture.root, None)
        })
        .await
        .unwrap();
    assert_eq!(reopened.base_revision(), base);
    assert_eq!(reopened.revision().await.unwrap(), changed);
    let diff = reopened.diff(&base).await.unwrap();
    assert!(diff.text.contains("-a\n+b\n"), "{}", diff.text);

    // A workspace that was never opened cannot be reopened.
    let error = provider
        .open(OpenWorkspace {
            id: WorkspaceId::new("ws_9").unwrap(),
            reopen: true,
            ..request(WorkspaceKind::Disposable, &fixture.root, None)
        })
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ValidationFailed);

    // Unknown revisions are not found.
    let error = reopened
        .diff(&reins_protocol::ident::RevisionId::new("rev_nope").unwrap())
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::NotFound);

    provider.remove_run(&RunId::new("run_1").unwrap()).unwrap();
    assert!(!fixture.state.join("runs").join("run_1").exists());
}

/// C21: a run identifier whose encoding exceeds a file name (200 dots encode to 600 bytes)
/// gets the long form, so its workspaces open, change, reopen and are released. Revert check:
/// without the long form the open fails with a name that is too long.
#[tokio::test]
async fn a_run_id_of_200_dots_opens_a_workspace() {
    let fixture = make(&[("a.txt", "a\n")]);
    let run = RunId::new(".".repeat(200)).unwrap();
    let id = WorkspaceId::new("/".repeat(200)).unwrap();
    let opened = fixture
        .provider
        .open_dir(OpenWorkspace {
            run: run.clone(),
            id: id.clone(),
            ..request(WorkspaceKind::Disposable, &fixture.root, None)
        })
        .await
        .unwrap();
    let changed = opened.write("a.txt", Some(b"b\n".to_vec())).await.unwrap();
    let names: Vec<String> = fs::read_dir(fixture.state.join("runs"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names.len(), 1);
    assert!(
        names[0].starts_with("%%") && names[0].len() == 66,
        "{names:?}"
    );
    drop(opened);
    let provider = DirWorkspaces::new(&fixture.state).unwrap();
    let reopened = provider
        .open(OpenWorkspace {
            run: run.clone(),
            id,
            reopen: true,
            ..request(WorkspaceKind::Disposable, &fixture.root, None)
        })
        .await
        .unwrap();
    assert_eq!(reopened.revision().await.unwrap(), changed);
    provider.remove_run(&run).unwrap();
    assert_eq!(fs::read_dir(fixture.state.join("runs")).unwrap().count(), 0);
}

/// C21: the long form `%%<sha256>` never equals a short form (`%` is always encoded), so the
/// runs `%%<hex>` and the long run whose digest is `<hex>` keep apart.
#[tokio::test]
async fn long_and_short_encodings_never_collide() {
    let fixture = make(&[("a.txt", "a\n")]);
    let long = ".".repeat(200);
    let digest = {
        use sha2::Digest as _;
        let bytes = sha2::Sha256::digest(long.as_bytes());
        bytes
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    };
    let lookalike = format!("%%{digest}");
    let mut revisions = Vec::new();
    for (run, content) in [(&long, "long\n"), (&lookalike, "short\n")] {
        let workspace = fixture
            .provider
            .open_dir(OpenWorkspace {
                run: RunId::new(run.as_str()).unwrap(),
                ..request(WorkspaceKind::Disposable, &fixture.root, None)
            })
            .await
            .unwrap();
        revisions.push(
            workspace
                .write("a.txt", Some(content.as_bytes().to_vec()))
                .await
                .unwrap(),
        );
    }
    let mut names: Vec<String> = fs::read_dir(fixture.state.join("runs"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, [format!("%%{digest}"), format!("%25%25{digest}")]);
    for (run, revision, content) in [
        (&long, &revisions[0], "long\n"),
        (&lookalike, &revisions[1], "short\n"),
    ] {
        let reopened = DirWorkspaces::new(&fixture.state)
            .unwrap()
            .open(OpenWorkspace {
                run: RunId::new(run.as_str()).unwrap(),
                reopen: true,
                ..request(WorkspaceKind::Disposable, &fixture.root, None)
            })
            .await
            .unwrap();
        assert_eq!(reopened.revision().await.unwrap(), *revision);
        assert_eq!(
            reopened.read("a.txt").await.unwrap().unwrap(),
            content.as_bytes()
        );
    }
}

#[tokio::test]
async fn other_kinds_and_bad_specs_are_refused() {
    let fixture = make(&[("a.txt", "a\n")]);
    let error = fixture
        .provider
        .open(request(
            WorkspaceKind::Other("x_memory".to_owned()),
            &fixture.root,
            None,
        ))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::IsolationUnavailable);
    assert_eq!(error.data.as_ref().unwrap()["reason"], "workspace");
    for root in [Path::new("relative"), Path::new("/definitely/not/here")] {
        let error = fixture
            .provider
            .open(request(WorkspaceKind::Local, root, None))
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::ValidationFailed, "{root:?}");
    }
    let with_fallback = DirWorkspaces::builder(fixture.state.join("other"))
        .fallback(Arc::new(reins_core::workspace::MemoryWorkspaces::new()))
        .build()
        .unwrap();
    let mut memory = request(
        WorkspaceKind::Other("x_memory".to_owned()),
        &fixture.root,
        None,
    );
    memory.spec = reins_core::workspace::MemoryWorkspaces::spec(&[("m.txt", "m")], grants());
    let opened = with_fallback.open(memory).await.unwrap();
    assert_eq!(opened.read("m.txt").await.unwrap(), Some(b"m".to_vec()));
}

#[tokio::test]
async fn unicode_binary_and_large_files() {
    let fixture = make(&[("naïve/日本.txt", "héllo\n")]);
    let workspace = open(&fixture, WorkspaceKind::Disposable).await;
    let base = workspace.revision().await.unwrap();
    assert_eq!(workspace.list().await.unwrap(), vec!["naïve/日本.txt"]);
    assert_eq!(
        workspace.read("naïve/日本.txt").await.unwrap(),
        Some("héllo\n".as_bytes().to_vec())
    );
    let binary: Vec<u8> = (0..=255u8).cycle().take(5000).collect();
    let invalid_utf8 = b"caf\xe9\nline\n".to_vec();
    let large: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
    workspace
        .write("bin/blob.bin", Some(binary.clone()))
        .await
        .unwrap();
    workspace
        .write("latin1.txt", Some(invalid_utf8.clone()))
        .await
        .unwrap();
    workspace
        .write("large.bin", Some(large.clone()))
        .await
        .unwrap();
    assert_eq!(
        workspace.read("bin/blob.bin").await.unwrap(),
        Some(binary.clone())
    );
    assert_eq!(
        workspace.read("latin1.txt").await.unwrap(),
        Some(invalid_utf8.clone())
    );
    assert_eq!(
        workspace.read("large.bin").await.unwrap(),
        Some(large.clone())
    );
    assert_eq!(
        workspace
            .hash("large.bin")
            .await
            .unwrap()
            .unwrap()
            .to_string(),
        sha(&large)
    );

    // The diff carries binary content exactly and reverts it.
    let diff = workspace.diff(&base).await.unwrap();
    assert!(
        diff.text.contains("GIT binary patch"),
        "binary patch expected"
    );
    let changed = workspace.revision().await.unwrap();
    let fresh = fixture
        .provider
        .open_dir(OpenWorkspace {
            id: WorkspaceId::new("ws_2").unwrap(),
            ..request(WorkspaceKind::Disposable, &fixture.root, None)
        })
        .await
        .unwrap();
    let applied = fresh
        .apply_diff(&diff.text, &BTreeMap::new())
        .await
        .unwrap();
    assert_eq!(applied, changed);
    assert_eq!(fresh.read("latin1.txt").await.unwrap(), Some(invalid_utf8));
    let reverted = workspace
        .revert(&diff.text, &BTreeMap::new())
        .await
        .unwrap();
    assert_eq!(reverted, base);
    assert_eq!(snapshot(&fixture.root).len(), 1);
}

/// A section that creates the symbolic link `path` with `target`.
#[cfg(unix)]
fn link_section(path: &str, target: &str) -> String {
    format!(
        "diff --git a/{path} b/{path}\nnew file mode 120000\n--- /dev/null\n+++ b/{path}\n@@ -0,0 +1 @@\n+{target}\n\\ No newline at end of file\n"
    )
}

/// Review finding: links a change creates were checked lexically (`s/..` taken as the
/// directory holding `s`), and a dangling link was accepted in the middle of a path, so a
/// model could create links that lead out of the root and then write through them.
#[cfg(unix)]
#[tokio::test]
async fn links_created_by_a_change_cannot_lead_out_of_the_workspace() {
    for kind in [WorkspaceKind::Local, WorkspaceKind::Disposable] {
        let fixture = make(&[("a/b/c/x.txt", "x\n"), ("README.md", "readme\n")]);
        let workspace = open(&fixture, kind.clone()).await;
        let root = workspace.path().to_path_buf();
        let revision = workspace.revision().await.unwrap();
        let before = snapshot(&root);
        let outside_before = snapshot(fixture.root.parent().unwrap());

        // All three links in one change: each looks inside on its own, together they lead
        // out (`e` is two levels above the root for the operating system).
        let mut patch = link_section("d1/d2/s", "../..");
        patch.push_str(&link_section("e", "d1/d2/s/.."));
        patch.push_str(&link_section("x", "e/escaped"));
        let error = workspace
            .apply_diff(&patch, &BTreeMap::new())
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::ValidationFailed, "{kind}: {error:?}");
        assert!(
            error.to_string().contains("leaves the workspace"),
            "{kind}: {error:?}"
        );
        assert_eq!(snapshot(&root), before, "{kind}");
        assert_eq!(workspace.revision().await.unwrap(), revision);

        // One at a time: the first link stays inside and is accepted, the second is refused.
        workspace
            .apply_diff(&link_section("d1/d2/s", "../.."), &BTreeMap::new())
            .await
            .unwrap();
        let error = workspace
            .apply_diff(&link_section("e", "d1/d2/s/.."), &BTreeMap::new())
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::ValidationFailed, "{kind}: {error:?}");
        // A link resolved through `s` stays inside when it really does.
        workspace
            .apply_diff(&link_section("up", "d1/d2/s/a/b"), &BTreeMap::new())
            .await
            .unwrap();
        assert_eq!(
            workspace.read("up/c/x.txt").await.unwrap(),
            Some(b"x\n".to_vec())
        );
        // Absolute targets are refused even when they point inside.
        let absolute = root.join("README.md");
        let error = workspace
            .apply_diff(
                &link_section("abs", &absolute.to_string_lossy()),
                &BTreeMap::new(),
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::ValidationFailed, "{kind}: {error:?}");
        // A relative link that stays inside is fine and is read through.
        workspace
            .apply_diff(
                &link_section("docs/readme", "../README.md"),
                &BTreeMap::new(),
            )
            .await
            .unwrap();
        assert_eq!(
            workspace.read("docs/readme").await.unwrap(),
            Some(b"readme\n".to_vec())
        );
        assert_eq!(
            snapshot(fixture.root.parent().unwrap())
                .into_iter()
                .filter(|(path, _)| !path.starts_with("state/") && !path.starts_with("repo/"))
                .collect::<BTreeMap<_, _>>(),
            outside_before
                .into_iter()
                .filter(|(path, _)| !path.starts_with("state/") && !path.starts_with("repo/"))
                .collect::<BTreeMap<_, _>>(),
            "{kind}"
        );
    }
}

/// Review finding: links already on disk (as a repository may contain them) that lead out
/// through `..` after another link, or dangle in the middle of a path, must not be written or
/// read through.
#[cfg(unix)]
#[tokio::test]
async fn existing_links_are_resolved_the_way_the_system_resolves_them() {
    let fixture = make(&[("keep.txt", "keep\n")]);
    let root = fixture.root.clone();
    let parent = root.parent().unwrap().to_path_buf();
    fs::write(parent.join("secret.txt"), "secret\n").unwrap();
    fs::create_dir_all(root.join("d1/d2")).unwrap();
    std::os::unix::fs::symlink("../..", root.join("d1/d2/s")).unwrap();
    std::os::unix::fs::symlink("d1/d2/s/..", root.join("e")).unwrap();
    std::os::unix::fs::symlink("e/escaped", root.join("x")).unwrap();
    std::os::unix::fs::symlink("not-yet", root.join("later")).unwrap();
    let workspace = open(&fixture, WorkspaceKind::Local).await;

    let error = workspace.read("e/secret.txt").await.unwrap_err();
    assert_eq!(error.code, ErrorCode::ValidationFailed, "{error:?}");
    for path in ["x/hello.txt", "e/escaped/hello.txt", "e/secret.txt"] {
        let error = workspace
            .write(path, Some(b"pwned\n".to_vec()))
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::ValidationFailed, "{path}: {error:?}");
        let create = format!("--- /dev/null\n+++ b/{path}\n@@ -0,0 +1 @@\n+pwned\n");
        let error = workspace
            .apply_diff(&create, &BTreeMap::new())
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::ValidationFailed, "{path}: {error:?}");
    }
    assert!(!parent.join("escaped").exists());
    assert_eq!(fs::read(parent.join("secret.txt")).unwrap(), b"secret\n");
    // Even a link that stays inside is not written through: a change writes exactly the
    // paths it names (policy and approvals see those paths), so the target is named instead.
    let error = workspace
        .write("later/file.txt", Some(b"later\n".to_vec()))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ValidationFailed, "{error:?}");
    assert!(error.to_string().contains("symbolic link"), "{error:?}");
    assert!(!root.join("not-yet").exists());
    workspace
        .write("not-yet/file.txt", Some(b"later\n".to_vec()))
        .await
        .unwrap();
    assert_eq!(
        workspace.read("later/file.txt").await.unwrap(),
        Some(b"later\n".to_vec())
    );
}

/// Review finding: a sibling link of the repository (`shared -> ../shared`, common in
/// monorepos and kept by disposable copies) combined with links a change creates, alone or
/// together, must not lead out.
#[cfg(unix)]
#[tokio::test]
async fn links_cannot_combine_with_existing_links_that_leave() {
    let fixture = make(&[("a.txt", "a\n")]);
    let shared = fixture.root.parent().unwrap().join("shared");
    fs::create_dir_all(&shared).unwrap();
    std::os::unix::fs::symlink("../shared", fixture.root.join("shared")).unwrap();
    for kind in [WorkspaceKind::Local, WorkspaceKind::Disposable] {
        let workspace = open(&fixture, kind.clone()).await;
        let error = workspace
            .apply_diff(&link_section("x", "shared/newdir"), &BTreeMap::new())
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::ValidationFailed, "{kind}: {error:?}");
        // `y` alone stays inside; `x` through the planned `y` reaches `shared`.
        let mut patch = link_section("y", ".");
        patch.push_str(&link_section("x", "y/shared/newdir"));
        let error = workspace
            .apply_diff(&patch, &BTreeMap::new())
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::ValidationFailed, "{kind}: {error:?}");
        assert!(!workspace.path().join("y").exists(), "{kind}");
        let error = workspace
            .write("shared/newdir/evil.txt", Some(b"evil\n".to_vec()))
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::ValidationFailed, "{kind}: {error:?}");
    }
    assert!(fs::read_dir(&shared).unwrap().next().is_none());
}

/// Review finding: the host's `apply_to` must not create a link that leads out of the checkout
/// either, even when the diff carries valid verification lines.
#[cfg(unix)]
#[tokio::test]
async fn host_apply_refuses_links_that_lead_out() {
    use reins_tools::objects::Kind;
    use reins_tools::vdiff::{produce, Node};
    let dir = tempfile::tempdir().unwrap();
    let host = fs::canonicalize(dir.path()).unwrap().join("host/checkout");
    fs::create_dir_all(&host).unwrap();
    fs::write(host.join("a.txt"), "a\n").unwrap();
    let link = |target: &str| Node {
        kind: Kind::Link,
        content: target.as_bytes().to_vec(),
    };
    let old = BTreeMap::new();
    let mut new = BTreeMap::new();
    new.insert("d1/d2/s".to_owned(), link("../.."));
    new.insert("up".to_owned(), link("d1/d2/s/.."));
    // A verified diff names the revisions it goes between (section 5.6, format rule 2).
    let (text, _) = produce(&old, &new, Some("rev_a"), Some("rev_b")).unwrap();
    let verified = reins_tools::VerifiedDiff::parse(&text).unwrap();
    let before = snapshot(&host);
    let error = verified.apply_to(&host).unwrap_err();
    assert_eq!(error.code, ErrorCode::ValidationFailed, "{error:?}");
    assert_eq!(
        error.data_member("reason").unwrap(),
        "bad_path",
        "{error:?}"
    );
    assert_eq!(error.data_member("file").unwrap(), "up", "{error:?}");
    assert_eq!(snapshot(&host), before);
    // The same links without the way out apply.
    new.remove("up");
    new.insert("up".to_owned(), link("d1/d2/s/a.txt"));
    let (text, _) = produce(&old, &new, Some("rev_a"), Some("rev_c")).unwrap();
    let verified = reins_tools::VerifiedDiff::parse(&text).unwrap();
    verified.apply_to(&host).unwrap();
    assert_eq!(fs::read(host.join("up")).unwrap(), b"a\n");
}

/// Review finding: writes to ignored paths, and `.gitignore` edits that exclude existing
/// files, changed what commands see without changing the revision or the diff (a model could
/// make tests pass with content the host never receives).
#[tokio::test]
async fn changes_cannot_hide_files_from_the_content() {
    let fixture = make(&[
        ("calc.py", "def add(a, b):\n    return a - b\n"),
        ("secret.cfg", "token = abc\n"),
        ("node_modules/dep/index.js", "module.exports = () => 1;\n"),
        (".gitignore", "build/\n"),
        ("build/out.txt", "built\n"),
    ]);
    let workspace = open(&fixture, WorkspaceKind::Disposable).await;
    let root = workspace.path().to_path_buf();
    let revision = workspace.revision().await.unwrap();
    // The copy does not contain ignored files; give it some, as a build would.
    fs::create_dir_all(root.join("node_modules/dep")).unwrap();
    fs::write(
        root.join("node_modules/dep/index.js"),
        "module.exports = () => 1;\n",
    )
    .unwrap();
    fs::create_dir_all(root.join("build")).unwrap();
    fs::write(root.join("build/out.txt"), "built\n").unwrap();
    let before = snapshot(&root);

    let refused = |error: reins_protocol::ErrorObject, file: &str| {
        assert_eq!(error.code, ErrorCode::ValidationFailed, "{error:?}");
        let files = error.data.as_ref().unwrap()["files"].clone();
        assert!(
            files.as_array().unwrap().iter().any(|f| f == file),
            "{error:?}"
        );
    };
    // An ignored path, by write and by patch.
    let error = workspace
        .write(
            "node_modules/dep/index.js",
            Some(b"module.exports = () => 2;\n".to_vec()),
        )
        .await
        .unwrap_err();
    refused(error, "node_modules/dep/index.js");
    let error = workspace
        .apply_diff(
            "--- /dev/null\n+++ b/build/new.txt\n@@ -0,0 +1 @@\n+new\n",
            &BTreeMap::new(),
        )
        .await
        .unwrap_err();
    refused(error, "build/new.txt");
    // A `.gitignore` that shadows calc.py with an ignored package.
    let shadow = "--- a/.gitignore\n+++ b/.gitignore\n@@ -1 +1,2 @@\n build/\n+calc/\n--- /dev/null\n+++ b/calc/__init__.py\n@@ -0,0 +1,2 @@\n+def add(a, b):\n+    return a + b\n";
    let error = workspace
        .apply_diff(shadow, &BTreeMap::new())
        .await
        .unwrap_err();
    refused(error, "calc/__init__.py");
    // A `.gitignore` that would make the diff delete a file that stays on disk.
    let error = workspace
        .write(".gitignore", Some(b"build/\nsecret.cfg\n".to_vec()))
        .await
        .unwrap_err();
    refused(error, "secret.cfg");
    assert_eq!(snapshot(&root), before, "every refused change was undone");
    assert_eq!(workspace.revision().await.unwrap(), revision);

    // Edits that hide nothing are fine: a pattern that matches nothing yet, and un-ignoring
    // files (they then count, and the diff shows them).
    workspace
        .write(".gitignore", Some(b"build/\n*.tmp\n".to_vec()))
        .await
        .unwrap();
    workspace
        .write(".gitignore", Some(b"*.tmp\n".to_vec()))
        .await
        .unwrap();
    let diff = workspace.diff(&revision).await.unwrap();
    let paths: Vec<&str> = diff.files.iter().map(|file| file.path.as_str()).collect();
    assert_eq!(paths, vec![".gitignore", "build/out.txt"]);
}

/// Review finding: a disposable copy held what the ignore-filtered walk admits, not what git
/// tracks, so a committed `dist/` or force-added fixtures were missing from the copy (git
/// status showed them deleted) and names a diff cannot carry were dropped without a word.
#[cfg(unix)]
#[tokio::test]
async fn disposable_copies_keep_tracked_files_and_odd_names() {
    use std::os::unix::ffi::OsStrExt;
    if !has_git() {
        eprintln!("git is not installed; skipping");
        return;
    }
    let fixture = make(&[
        (".gitignore", "dist/\n*.log\n"),
        ("a.txt", "a\n"),
        ("dist/index.js", "built\n"),
        ("fixture.log", "expected log\n"),
        ("fixtures/ok.txt", "ok\n"),
    ]);
    git(&fixture.root, &["init", "--quiet", "-b", "main"]);
    git(&fixture.root, &["add", "."]);
    git(
        &fixture.root,
        &["add", "-f", "dist/index.js", "fixture.log"],
    );
    git(&fixture.root, &["commit", "--quiet", "-m", "first"]);
    // Untracked and ignored: stays out.
    fs::write(fixture.root.join("debug.log"), "noise\n").unwrap();
    let odd = std::ffi::OsStr::from_bytes(b"caf\xe9.txt");
    // APFS refuses names that are not UTF-8.
    let refused = fs::write(fixture.root.join("fixtures").join(odd), "latin-1\n").is_err();
    assert!(!refused || cfg!(target_os = "macos"));
    fs::write(fixture.root.join("fixtures/trailing "), "space\n").unwrap();

    for kind in [WorkspaceKind::Local, WorkspaceKind::Disposable] {
        let workspace = fixture
            .provider
            .open_dir(OpenWorkspace {
                id: WorkspaceId::new(format!("ws_{kind}")).unwrap(),
                ..request(kind.clone(), &fixture.root, None)
            })
            .await
            .unwrap();
        let files = workspace.list().await.unwrap();
        assert_eq!(
            files,
            vec![
                ".gitignore",
                "a.txt",
                "dist/index.js",
                "fixture.log",
                "fixtures/ok.txt"
            ],
            "{kind}"
        );
        let mut skipped = workspace.skipped();
        skipped.sort();
        let mut names = vec!["fixtures/caf\u{fffd}.txt", "fixtures/trailing "];
        if refused {
            names.remove(0);
        }
        assert_eq!(skipped, names, "{kind}");
        let copy = workspace.path().to_path_buf();
        assert_eq!(fs::read(copy.join("dist/index.js")).unwrap(), b"built\n");
        if !refused {
            assert_eq!(
                fs::read(copy.join("fixtures").join(odd)).unwrap(),
                b"latin-1\n"
            );
        }
        assert_eq!(
            fs::read(copy.join("fixtures/trailing ")).unwrap(),
            b"space\n"
        );
        // The copy's git sees what the original's does: no tracked file is missing.
        assert_eq!(
            git(&copy, &["status", "--porcelain"]),
            git(&fixture.root, &["status", "--porcelain"]),
            "{kind}"
        );
        // A tracked file counts, so it can be changed; a new file next to it is ignored.
        workspace
            .write("dist/index.js", Some(b"rebuilt\n".to_vec()))
            .await
            .unwrap();
        let error = workspace
            .write("dist/chunk.js", Some(b"new\n".to_vec()))
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::ValidationFailed, "{kind}: {error:?}");
        let diff = workspace.diff(&workspace.base_revision()).await.unwrap();
        assert_eq!(diff.files.len(), 1, "{kind}");
        assert_eq!(diff.files[0].path, "dist/index.js");
        if kind == WorkspaceKind::Local {
            workspace
                .write("dist/index.js", Some(b"built\n".to_vec()))
                .await
                .unwrap();
        } else {
            assert!(git(&copy, &["status", "--porcelain"]).starts_with(" M dist/index.js\n"));
        }
    }
    assert_eq!(
        fs::read(fixture.root.join("dist/index.js")).unwrap(),
        b"built\n"
    );
}

// ----------------------------------------------------------------------------------------
// WIN-TOOLS: the Windows rules and name folding, run here through the platform seam
// ----------------------------------------------------------------------------------------

/// A provider over `fixture`'s state directory with the platform rules `rules`.
fn with_rules(fixture: &Fixture, rules: PlatformRules) -> DirWorkspaces {
    DirWorkspaces::builder(&fixture.state)
        .platform(rules)
        .build()
        .unwrap()
}

async fn open_with(
    provider: &DirWorkspaces,
    fixture: &Fixture,
    kind: WorkspaceKind,
) -> Arc<DirWorkspace> {
    provider
        .open_dir(request(kind, &fixture.root, None))
        .await
        .unwrap()
}

fn reason(error: &reins_protocol::ErrorObject) -> Option<&str> {
    error.data_member("reason").and_then(Value::as_str)
}

/// Folding on, nothing else: the rules of a case-insensitive volume (APFS, NTFS).
fn folding() -> PlatformRules {
    PlatformRules {
        name_folding: Some(true),
        ..PlatformRules::native()
    }
}

/// On a file system that folds names, writing `A.txt` where `a.txt` exists would write into
/// `a.txt` while the manifest recorded a new `A.txt`. Revert check: without the spelling check
/// the write succeeds.
#[tokio::test]
async fn a_case_collision_is_refused_when_folding() {
    let fixture = make(&[("a.txt", "a\n"), ("Docs/readme.md", "r\n")]);
    let provider = with_rules(&fixture, folding());
    let workspace = open_with(&provider, &fixture, WorkspaceKind::Disposable).await;
    assert!(workspace.name_folding());
    let revision = workspace.revision().await.unwrap();
    let error = workspace
        .write("A.txt", Some(b"b\n".to_vec()))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ValidationFailed, "{error:?}");
    assert_eq!(reason(&error), Some("name_collision"), "{error:?}");
    assert_eq!(error.data_member("existing"), Some(&json!("a.txt")));
    assert_eq!(error.data_member("file"), Some(&json!("A.txt")));
    // A directory spelled differently collides too, and through a diff as well.
    let error = workspace
        .write("docs/new.md", Some(b"n\n".to_vec()))
        .await
        .unwrap_err();
    assert_eq!(reason(&error), Some("name_collision"), "{error:?}");
    assert_eq!(error.data_member("existing"), Some(&json!("Docs")));
    let patch = "--- /dev/null\n+++ b/A.txt\n@@ -0,0 +1 @@\n+new\n";
    let error = workspace
        .apply_diff(patch, &BTreeMap::new())
        .await
        .unwrap_err();
    assert_eq!(reason(&error), Some("name_collision"), "{error:?}");
    // Reads of another spelling find nothing, as the manifest has nothing there.
    assert_eq!(workspace.read("A.txt").await.unwrap(), None);
    assert_eq!(workspace.hash("A.txt").await.unwrap(), None);
    assert_eq!(
        workspace.read("a.txt").await.unwrap(),
        Some(b"a\n".to_vec())
    );
    assert_eq!(workspace.revision().await.unwrap(), revision);
    // The exact spelling and new names are fine.
    workspace
        .write("Docs/readme.md", Some(b"R\n".to_vec()))
        .await
        .unwrap();
    workspace
        .write("b.txt", Some(b"b\n".to_vec()))
        .await
        .unwrap();
    assert_eq!(
        snapshot(workspace.path())
            .keys()
            .cloned()
            .collect::<Vec<_>>(),
        ["Docs/readme.md", "a.txt", "b.txt"]
    );
    // This platform's file system: the two names are two files, unless it folds them (APFS, NTFS).
    let folds = fixture.root.join("A.TXT").exists();
    let native = open(&fixture, WorkspaceKind::Disposable).await;
    assert_eq!(native.name_folding(), folds);
    let written = native.write("A.txt", Some(b"b\n".to_vec())).await;
    assert_eq!(written.is_err(), folds, "{written:?}");
}

/// APFS and HFS+ also ignore the difference between composed and decomposed characters.
#[tokio::test]
async fn nfd_and_nfc_collide_when_folding() {
    let fixture = make(&[("caf\u{e9}.txt", "nfc\n")]);
    let provider = with_rules(&fixture, folding());
    let workspace = open_with(&provider, &fixture, WorkspaceKind::Disposable).await;
    let error = workspace
        .write("cafe\u{301}.txt", Some(b"nfd\n".to_vec()))
        .await
        .unwrap_err();
    assert_eq!(reason(&error), Some("name_collision"), "{error:?}");
    assert_eq!(error.data_member("existing"), Some(&json!("caf\u{e9}.txt")));
    let error = workspace
        .write("CAF\u{c9}.TXT", Some(b"upper\n".to_vec()))
        .await
        .unwrap_err();
    assert_eq!(reason(&error), Some("name_collision"), "{error:?}");
    assert_eq!(
        fs::read(workspace.path().join("caf\u{e9}.txt")).unwrap(),
        b"nfc\n"
    );
}

/// Names Windows cannot hold are refused with the Windows rules (`windows_name`), and only
/// with them: `aux.c` is a legal name elsewhere.
#[tokio::test]
async fn windows_names_are_refused_with_the_windows_rules() {
    let fixture = make(&[("a.txt", "a\n")]);
    let provider = with_rules(&fixture, PlatformRules::windows());
    let workspace = open_with(&provider, &fixture, WorkspaceKind::Disposable).await;
    for path in [
        "src/aux.c",
        "CON",
        "nul.txt",
        "lpt1/x",
        "dir/file.txt:stream",
        "name.",
        "x?y",
    ] {
        let error = workspace
            .write(path, Some(b"x\n".to_vec()))
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::ValidationFailed, "{path}: {error:?}");
        assert_eq!(reason(&error), Some("windows_name"), "{path}: {error:?}");
        assert_eq!(error.data_member("file"), Some(&json!(path)), "{path}");
        assert!(workspace.read(path).await.is_err(), "{path}");
    }
    let native = open(&fixture, WorkspaceKind::Disposable).await;
    if !cfg!(windows) {
        native
            .write("src/aux.c", Some(b"int x;\n".to_vec()))
            .await
            .unwrap();
    }
}

/// Where workspaces do not create symbolic links (Windows), a change that would create one is
/// refused before anything is written, with the reason the appliers use.
#[tokio::test]
async fn link_creation_is_refused_without_links() {
    let fixture = make(&[("a.txt", "a\n")]);
    let provider = with_rules(&fixture, PlatformRules::windows());
    let workspace = open_with(&provider, &fixture, WorkspaceKind::Disposable).await;
    let before = snapshot(workspace.path());
    let patch = "diff --git a/b.txt b/b.txt\nnew file mode 100644\n--- /dev/null\n+++ b/b.txt\n@@ -0,0 +1 @@\n+b\ndiff --git a/link b/link\nnew file mode 120000\n--- /dev/null\n+++ b/link\n@@ -0,0 +1 @@\n+a.txt\n\\ No newline at end of file\n";
    let error = workspace
        .apply_diff(patch, &BTreeMap::new())
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ValidationFailed, "{error:?}");
    assert_eq!(reason(&error), Some("links_unsupported"), "{error:?}");
    assert_eq!(error.data_member("file"), Some(&json!("link")));
    assert_eq!(snapshot(workspace.path()), before);
}

/// Where the file system has no mode bits (Windows), a file's mode comes from the manifests: it
/// keeps the kind it last had in the workspace (through writes, forks and a reopen after a
/// restart), and a new file is not executable. Revert check: without the kept modes the
/// reopened workspace computes another revision (the file lost `+x`).
#[tokio::test]
async fn modes_come_from_the_manifest_without_mode_bits() {
    let fixture = make(&[("tool.sh", "echo\n"), ("plain.txt", "p\n")]);
    let rules = PlatformRules {
        manifest_modes: true,
        ..PlatformRules::native()
    };
    let provider = with_rules(&fixture, rules);
    let workspace = open_with(&provider, &fixture, WorkspaceKind::Disposable).await;
    let kinds = |manifest: &BTreeMap<String, (reins_tools::objects::Kind, _)>| {
        manifest
            .iter()
            .map(|(path, (kind, _))| (path.clone(), *kind))
            .collect::<BTreeMap<_, _>>()
    };
    use reins_tools::objects::Kind;
    let (_, manifest) = workspace.manifest().await.unwrap();
    assert_eq!(kinds(&manifest)["tool.sh"], Kind::File);
    let chmod = "diff --git a/tool.sh b/tool.sh\nold mode 100644\nnew mode 100755\n";
    workspace.apply_diff(chmod, &BTreeMap::new()).await.unwrap();
    let (_, manifest) = workspace.manifest().await.unwrap();
    assert_eq!(kinds(&manifest)["tool.sh"], Kind::Exec);
    // A write keeps the kind, a new file is a plain file.
    workspace
        .write("tool.sh", Some(b"echo 2\n".to_vec()))
        .await
        .unwrap();
    workspace
        .write("new.sh", Some(b"echo\n".to_vec()))
        .await
        .unwrap();
    let (changed, manifest) = workspace.manifest().await.unwrap();
    assert_eq!(kinds(&manifest)["tool.sh"], Kind::Exec);
    assert_eq!(kinds(&manifest)["new.sh"], Kind::File);
    let diff = workspace.diff(&workspace.base_revision()).await.unwrap();
    assert!(diff.text.contains("new mode 100755"), "{}", diff.text);
    // A fork starts from the parent's kinds.
    let fork = workspace
        .fork(WorkspaceId::new("ws_fork").unwrap())
        .await
        .unwrap();
    assert_eq!(fork.revision().await.unwrap(), changed);
    drop((fork, workspace, provider));
    // After a restart the kinds are those the workspace had, not those of its base.
    let provider = with_rules(&fixture, rules);
    let reopened = provider
        .open(OpenWorkspace {
            reopen: true,
            ..request(WorkspaceKind::Disposable, &fixture.root, None)
        })
        .await
        .unwrap();
    assert_eq!(reopened.revision().await.unwrap(), changed);
    // Turning a file back into a plain one is kept too.
    let unchmod = "diff --git a/tool.sh b/tool.sh\nold mode 100755\nnew mode 100644\n";
    reopened
        .apply_diff(unchmod, &BTreeMap::new())
        .await
        .unwrap();
    let plain = reopened.revision().await.unwrap();
    drop((reopened, provider));
    let provider = with_rules(&fixture, rules);
    let reopened = provider
        .open(OpenWorkspace {
            reopen: true,
            ..request(WorkspaceKind::Disposable, &fixture.root, None)
        })
        .await
        .unwrap();
    assert_eq!(reopened.revision().await.unwrap(), plain);
}

/// Windows twins: compiled everywhere, run on a Windows host (the native rules there).
#[cfg(windows)]
#[tokio::test]
async fn a_case_collision_is_refused_on_ntfs() {
    let fixture = make(&[("a.txt", "a\n")]);
    let workspace = open(&fixture, WorkspaceKind::Disposable).await;
    assert!(workspace.name_folding());
    let error = workspace
        .write("A.txt", Some(b"b\n".to_vec()))
        .await
        .unwrap_err();
    assert_eq!(reason(&error), Some("name_collision"), "{error:?}");
}

#[cfg(windows)]
#[tokio::test]
async fn link_creation_is_refused() {
    let fixture = make(&[("a.txt", "a\n")]);
    let workspace = open(&fixture, WorkspaceKind::Disposable).await;
    let patch = "diff --git a/link b/link\nnew file mode 120000\n--- /dev/null\n+++ b/link\n@@ -0,0 +1 @@\n+a.txt\n\\ No newline at end of file\n";
    let error = workspace
        .apply_diff(patch, &BTreeMap::new())
        .await
        .unwrap_err();
    assert_eq!(reason(&error), Some("links_unsupported"), "{error:?}");
}
