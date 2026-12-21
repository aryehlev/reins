//! Verified diffs: compatibility with `git apply` and `git diff`, and the host helper.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use reins_core::workspace::{OpenWorkspace, Workspace};
use reins_protocol::common::{ChangeKind, EffectClass, WorkspaceKind};
use reins_protocol::ident::{RunId, WorkspaceId};
use reins_protocol::ErrorCode;
use reins_tools::{DirWorkspace, DirWorkspaces, VerifiedDiff};

fn has_git() -> bool {
    Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args([
            // Newer versions of git start maintenance in the background after a commit.
            "-c",
            "maintenance.auto=false",
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "core.autocrlf=false",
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

fn write_files(root: &Path, files: &[(&str, &[u8])]) {
    for (path, content) in files {
        let full = root.join(path);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(full, content).unwrap();
    }
}

/// Every file under `dir` except `.git`, with bytes and the executable bit (links as their
/// target).
fn tree(dir: &Path) -> BTreeMap<String, (Vec<u8>, bool)> {
    let mut files = BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        for entry in fs::read_dir(&next).unwrap() {
            let path = entry.unwrap().path();
            let rel = path
                .strip_prefix(dir)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            if rel == ".git" {
                continue;
            }
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.file_type().is_symlink() {
                let target = fs::read_link(&path).unwrap();
                files.insert(rel, (target.to_string_lossy().as_bytes().to_vec(), false));
            } else if meta.is_dir() {
                stack.push(path);
            } else {
                #[cfg(unix)]
                let exec = {
                    use std::os::unix::fs::PermissionsExt;
                    meta.permissions().mode() & 0o111 != 0
                };
                #[cfg(not(unix))]
                let exec = false;
                files.insert(rel, (fs::read(&path).unwrap(), exec));
            }
        }
    }
    files
}

async fn open(state: &Path, root: &Path, id: &str) -> Arc<DirWorkspace> {
    DirWorkspaces::new(state)
        .unwrap()
        .open_dir(OpenWorkspace {
            run: RunId::new("run_1").unwrap(),
            id: WorkspaceId::new(id).unwrap(),
            spec: DirWorkspaces::spec(
                WorkspaceKind::Disposable,
                root,
                vec![EffectClass::FsRead, EffectClass::FsWrite],
            ),
            parent: None,
            reopen: false,
            source: None,
        })
        .await
        .unwrap()
}

const ORIGINAL: &[(&str, &[u8])] = &[
    (
        "src/lib.txt",
        b"one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\n",
    ),
    ("gone.txt", b"bye\n"),
    ("run.sh", b"echo run\n"),
    ("img.bin", &[0, 1, 2, 3, 255, 254, 0, 7]),
    ("no-newline.txt", b"last line"),
    ("caf\u{e9}/\u{65e5}\u{672c}.txt", b"unicode path\n"),
    ("empty.txt", b""),
];

/// Change the copy in every way a diff can describe.
async fn change(workspace: &DirWorkspace) {
    workspace
        .write(
            "src/lib.txt",
            Some(b"one\nTWO\nthree\nfour\nfive\nsix\nseven\nEIGHT\nnine\n".to_vec()),
        )
        .await
        .unwrap();
    workspace.write("gone.txt", None).await.unwrap();
    workspace
        .write("new/dir/added.txt", Some(b"added\n".to_vec()))
        .await
        .unwrap();
    workspace
        .write("img.bin", Some(vec![9, 0, 9, 0, 9]))
        .await
        .unwrap();
    workspace
        .write("no-newline.txt", Some(b"last line, changed".to_vec()))
        .await
        .unwrap();
    workspace
        .write(
            "caf\u{e9}/\u{65e5}\u{672c}.txt",
            Some(b"unicode path, changed\n".to_vec()),
        )
        .await
        .unwrap();
    workspace.write("empty.txt", None).await.unwrap();
    workspace
        .write("new-empty.txt", Some(Vec::new()))
        .await
        .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let script = workspace.path().join("run.sh");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("src/lib.txt", workspace.path().join("link")).unwrap();
    }
}

#[tokio::test]
async fn verified_diffs_apply_with_git_apply_both_ways() {
    if !has_git() {
        eprintln!("git is not installed; skipping");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let original = dir.path().join("original");
    write_files(&original, ORIGINAL);
    let workspace = open(&dir.path().join("state"), &original, "ws_1").await;
    change(&workspace).await;
    let diff = workspace.diff(&workspace.base_revision()).await.unwrap();
    let wanted = tree(workspace.path());

    // A plain directory (no repository) patched by `git apply`, then reverted by `git apply -R`.
    let target = dir.path().join("target");
    write_files(&target, ORIGINAL);
    let before = tree(&target);
    let patch = dir.path().join("change.diff");
    fs::write(&patch, &diff.text).unwrap();
    let patch_arg = patch.to_string_lossy().into_owned();
    git(&target, &["apply", "--check", &patch_arg]);
    git(&target, &["apply", &patch_arg]);
    assert_eq!(tree(&target), wanted);
    git(&target, &["apply", "-R", &patch_arg]);
    assert_eq!(tree(&target), before);

    // The same through the host helper.
    let verified = VerifiedDiff::parse(&diff.text).unwrap();
    let changes = verified.apply_to(&target).unwrap();
    assert_eq!(tree(&target), wanted);
    let kinds: BTreeMap<String, ChangeKind> = changes
        .into_iter()
        .map(|change| (change.path, change.change))
        .collect();
    assert_eq!(kinds["gone.txt"], ChangeKind::Deleted);
    assert_eq!(kinds["new/dir/added.txt"], ChangeKind::Added);
    assert_eq!(kinds["img.bin"], ChangeKind::Modified);
    verified.revert_from(&target).unwrap();
    assert_eq!(tree(&target), before);
}

#[tokio::test]
async fn diffs_written_by_git_apply_to_workspaces() {
    if !has_git() {
        eprintln!("git is not installed; skipping");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    write_files(
        &repo,
        &[
            (
                "a.txt",
                b"alpha\nbeta\ngamma\ndelta\nepsilon\nzeta\neta\ntheta\n",
            ),
            ("moved/from.txt", b"1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n"),
            ("tool.sh", b"echo\n"),
            ("del.txt", b"x\n"),
            ("tail.txt", b"no newline"),
            (
                "na\u{ef}ve/\u{65e5}\u{672c}.txt",
                "\u{65e5}\u{672c}\n".as_bytes(),
            ),
        ],
    );
    git(&repo, &["init", "--quiet"]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "--quiet", "-m", "base"]);
    let workspace = open(&dir.path().join("state"), &repo, "ws_1").await;

    // Change the repository with git and let git describe it.
    fs::write(
        repo.join("a.txt"),
        "alpha\nBETA\ngamma\ndelta\nepsilon\nzeta\nETA\ntheta\n",
    )
    .unwrap();
    fs::create_dir_all(repo.join("moved/to")).unwrap();
    git(&repo, &["mv", "moved/from.txt", "moved/to/renamed.txt"]);
    fs::write(
        repo.join("moved/to/renamed.txt"),
        "1\n2\n3\n4\n5\n6\n7\n8\n9\nten\n",
    )
    .unwrap();
    git(&repo, &["rm", "--quiet", "del.txt"]);
    fs::write(repo.join("new.txt"), "brand new\n").unwrap();
    fs::write(repo.join("tail.txt"), "no newline, still").unwrap();
    // git quotes this name ("na\303\257ve/...") unless core.quotePath is off.
    fs::write(repo.join("na\u{ef}ve/\u{65e5}\u{672c}.txt"), "changed\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(repo.join("tool.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    }
    git(&repo, &["add", "-A"]);
    let text = git(&repo, &["diff", "--cached", "-M", "--no-color"]);
    assert!(text.contains("rename from moved/from.txt"), "{text}");
    assert!(text.contains("\"a/na\\303\\257ve/"), "{text}");

    let base = workspace.revision().await.unwrap();
    let revision = workspace.apply_diff(&text, &BTreeMap::new()).await.unwrap();
    assert_ne!(revision, base);
    let mut expected = tree(&repo);
    expected.retain(|path, _| !path.starts_with(".git"));
    assert_eq!(tree(workspace.path()), expected);
    // And back.
    let reverted = workspace.revert(&text, &BTreeMap::new()).await.unwrap();
    assert_eq!(reverted, base);
}

#[tokio::test]
async fn the_host_helper_refuses_what_it_cannot_verify() {
    let dir = tempfile::tempdir().unwrap();
    let original = dir.path().join("original");
    write_files(&original, &[("a.txt", b"a\n"), ("sub/b.txt", b"b\n")]);
    let workspace = open(&dir.path().join("state"), &original, "ws_1").await;
    workspace
        .write("a.txt", Some(b"A\n".to_vec()))
        .await
        .unwrap();
    workspace
        .write("sub/b.txt", Some(b"B\n".to_vec()))
        .await
        .unwrap();
    let diff = workspace.diff(&workspace.base_revision()).await.unwrap();
    let verified = VerifiedDiff::parse(&diff.text).unwrap();
    assert_eq!(verified.files().len(), 2);
    assert_eq!(
        verified.base_hashes()["a.txt"],
        Some(reins_core::hash::digest(b"a\n"))
    );
    assert_eq!(
        verified.result_hashes()["sub/b.txt"],
        Some(reins_core::hash::digest(b"B\n"))
    );

    // A target whose content differs: stale, and nothing is written (not even the file that
    // matches).
    let target = dir.path().join("target");
    write_files(&target, &[("a.txt", b"a\n"), ("sub/b.txt", b"changed\n")]);
    let error = verified.apply_to(&target).unwrap_err();
    assert_eq!(error.code, ErrorCode::StaleRevision);
    assert_eq!(
        error.data.unwrap()["paths"],
        serde_json::json!(["sub/b.txt"])
    );
    assert_eq!(fs::read(target.join("a.txt")).unwrap(), b"a\n");
    assert_eq!(
        verified.check(&target).unwrap_err().code,
        ErrorCode::StaleRevision
    );

    // A target whose directory is a link out of it.
    #[cfg(unix)]
    {
        let outside = dir.path().join("outside");
        write_files(&outside, &[("b.txt", b"b\n")]);
        let linked = dir.path().join("linked");
        write_files(&linked, &[("a.txt", b"a\n")]);
        std::os::unix::fs::symlink(&outside, linked.join("sub")).unwrap();
        let error = verified.apply_to(&linked).unwrap_err();
        assert_eq!(error.code, ErrorCode::ValidationFailed);
        assert_eq!(fs::read(outside.join("b.txt")).unwrap(), b"b\n");
        assert_eq!(fs::read(linked.join("a.txt")).unwrap(), b"a\n");
    }

    // A diff whose verification lines do not match its body.
    let forged = diff.text.replacen("+A", "+Z", 1);
    let target = dir.path().join("target2");
    write_files(&target, &[("a.txt", b"a\n"), ("sub/b.txt", b"b\n")]);
    let error = VerifiedDiff::parse(&forged)
        .unwrap()
        .apply_to(&target)
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ValidationFailed);
    assert_eq!(fs::read(target.join("a.txt")).unwrap(), b"a\n");

    // A diff without verification lines is no verified diff; an empty one changes nothing.
    let plain = "--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-a\n+A\n";
    assert_eq!(
        VerifiedDiff::parse(plain).unwrap_err().code,
        ErrorCode::ValidationFailed
    );
    let empty = VerifiedDiff::parse("").unwrap();
    assert!(empty.is_empty());
    assert!(empty.apply_to(&target).unwrap().is_empty());
    // The original was never touched by any of this.
    assert_eq!(fs::read(original.join("a.txt")).unwrap(), b"a\n");
}
