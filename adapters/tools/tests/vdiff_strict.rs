//! `VerifiedDiff` against every fixture of `protocol/fixtures/vdiff` (section 5.6) with no
//! exception: the outcome, the error's code and `data` members, a refused diff that changes
//! nothing, and, for every diff that applies, its reverse that gives the tree back.
//!
//! On Windows the fixtures with a symbolic link or an executable file are left out ([`playable`]).

mod vdiff_support;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use reins_protocol::ErrorCode;
use reins_tools::base64_decode;
use reins_tools::VerifiedDiff;
use serde_json::{json, Value};
use vdiff_support::{is_executable, link, playable, relative, set_executable};

/// A tree: path → (kind, bytes); a link's bytes are its target.
type Tree = BTreeMap<String, (String, Vec<u8>)>;

fn fixtures() -> Vec<(String, Value)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../protocol/fixtures/vdiff");
    let mut out: Vec<(String, Value)> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .map(|path| {
            (
                path.file_stem().unwrap().to_string_lossy().into_owned(),
                serde_json::from_slice(&fs::read(&path).unwrap()).unwrap(),
            )
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    assert!(out.len() >= 50);
    out
}

fn tree_of(value: &Value) -> Tree {
    value
        .as_object()
        .unwrap()
        .iter()
        .map(|(path, entry)| {
            let kind = entry["kind"].as_str().unwrap().to_owned();
            let content = if let Some(target) = entry.get("target") {
                target.as_str().unwrap().as_bytes().to_vec()
            } else if let Some(text) = entry.get("content") {
                text.as_str().unwrap().as_bytes().to_vec()
            } else {
                base64_decode(entry["content_base64"].as_str().unwrap()).unwrap()
            };
            (path.clone(), (kind, content))
        })
        .collect()
}

fn materialize(root: &Path, tree: &Tree) {
    for (path, (kind, content)) in tree {
        let full = root.join(path);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        if kind == "link" {
            link(content, &full);
        } else {
            fs::write(&full, content).unwrap();
            set_executable(&full, kind == "exec");
        }
    }
}

fn read_back(dir: &Path) -> Tree {
    let mut tree = Tree::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        for entry in fs::read_dir(&next).unwrap() {
            let path = entry.unwrap().path();
            let rel = relative(dir, &path);
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.file_type().is_symlink() {
                let target = fs::read_link(&path).unwrap();
                tree.insert(
                    rel,
                    ("link".into(), target.to_str().unwrap().as_bytes().to_vec()),
                );
            } else if meta.is_dir() {
                stack.push(path);
            } else {
                let kind = if is_executable(&meta) { "exec" } else { "file" };
                tree.insert(rel, (kind.into(), fs::read(&path).unwrap()));
            }
        }
    }
    tree
}

fn root_with(tree: &Tree) -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    fs::create_dir(&root).unwrap();
    materialize(&root, tree);
    (tmp, root)
}

#[test]
fn every_fixture_gives_its_outcome_and_reverts() {
    let mut problems = Vec::new();
    for (name, document) in fixtures() {
        if !playable(&document) {
            continue;
        }
        let before = tree_of(&document["before"]);
        let (_tmp, root) = root_with(&before);
        let text = document["diff"].as_str().unwrap();
        let result = VerifiedDiff::parse(text).and_then(|diff| diff.apply_to(&root).map(|_| diff));
        let expect = &document["expect"];
        match (result, expect.get("after")) {
            (Ok(diff), Some(after)) => {
                if read_back(&root) != tree_of(after) {
                    problems.push(format!("{name}: applied to another tree"));
                    continue;
                }
                // The reverse gives the tree back; a second application is stale.
                if let Err(error) = diff.revert_from(&root) {
                    problems.push(format!("{name}: does not revert: {error:?}"));
                } else if read_back(&root) != before {
                    problems.push(format!("{name}: reverted to another tree"));
                }
                if !diff.is_empty() {
                    let error = diff.revert_from(&root).unwrap_err();
                    if error.code != ErrorCode::StaleRevision
                        || error.data_member("expected").and_then(Value::as_str) != diff.revision()
                    {
                        problems.push(format!("{name}: a repeated revert gives {error:?}"));
                    }
                }
            }
            (Ok(_), None) => {
                problems.push(format!("{name}: applied; expected {}", expect["error"]))
            }
            (Err(error), Some(_)) => problems.push(format!("{name}: refused with {error:?}")),
            (Err(error), None) => {
                if read_back(&root) != before {
                    problems.push(format!("{name}: a refusal changed the directory"));
                }
                let got = serde_json::to_value(&error).unwrap();
                let wanted = &expect["error"];
                if got["code"] != wanted["code"] {
                    problems.push(format!("{name}: refused with {got}; expected {wanted}"));
                    continue;
                }
                for (member, value) in wanted["data"].as_object().into_iter().flatten() {
                    if got["data"].get(member) != Some(value) {
                        problems.push(format!(
                            "{name}: data.{member} is {}; expected {value}",
                            got["data"][member]
                        ));
                    }
                }
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// Section 5.6, step 5: a stale base names the diff's base revision as `data.expected`, lists
/// every path that differs in order, and `check` gives the same error without writing.
#[test]
fn a_stale_base_names_the_expected_revision() {
    let (_, document) = fixtures()
        .into_iter()
        .find(|(name, _)| name == "many-files-sorted")
        .expect("the fixture many-files-sorted");
    let diff = VerifiedDiff::parse(document["diff"].as_str().unwrap()).unwrap();
    let mut before = tree_of(&document["before"]);
    let paths: Vec<String> = diff.files().into_iter().map(|file| file.path).collect();
    let changed: Vec<&String> = paths
        .iter()
        .filter(|path| before.contains_key(*path))
        .collect();
    assert!(changed.len() >= 2, "{paths:?}");
    for path in &changed {
        before
            .get_mut(*path)
            .unwrap()
            .1
            .extend_from_slice(b"drift\n");
    }
    let (_tmp, root) = root_with(&before);
    for error in [
        diff.check(&root).unwrap_err(),
        diff.apply_to(&root).unwrap_err(),
    ] {
        assert_eq!(error.code, ErrorCode::StaleRevision);
        assert_eq!(
            error.data_member("expected").unwrap(),
            diff.base_revision().unwrap()
        );
        assert_eq!(error.data_member("paths").unwrap(), &json!(changed));
    }
    assert_eq!(read_back(&root), before);
}

/// Section 5.6, step 2: a path with a segment that is an alias of `.git` is refused while the
/// diff is read, before the state of any path is read (step 4) or checked against its base (step
/// 5). Here the file the diff would create already exists, so its base is stale: the refusal is
/// still `bad_path` with the path, and nothing changes. On Windows the alias names a real `.git`
/// directory, whose file is the one that stays as it was.
#[test]
fn a_path_with_a_git_alias_is_refused_before_its_base_is_read() {
    for name in [
        "git-short-name-path",
        "git-ignorable-path",
        "git-trailing-dot-path",
        "git-stream-path",
    ] {
        let (_, document) = fixtures()
            .into_iter()
            .find(|(fixture, _)| fixture == name)
            .unwrap_or_else(|| panic!("the fixture {name}"));
        let text = document["diff"].as_str().unwrap();
        let file = document["expect"]["error"]["data"]["file"]
            .as_str()
            .unwrap()
            .to_owned();
        let mut before = tree_of(&document["before"]);
        let there = match file.split_once('/') {
            Some((_, rest)) if cfg!(windows) => format!(".git/{rest}"),
            _ => file.clone(),
        };
        before.insert(there, ("file".to_owned(), b"already here\n".to_vec()));
        let (_tmp, root) = root_with(&before);
        let error = VerifiedDiff::parse(text)
            .and_then(|diff| diff.check(&root).map(|()| diff))
            .and_then(|diff| diff.apply_to(&root))
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::ValidationFailed, "{name}: {error:?}");
        assert_eq!(
            error.data_member("reason").unwrap(),
            "bad_path",
            "{name}: {error:?}"
        );
        assert_eq!(error.data_member("file").unwrap(), &json!(file), "{name}");
        assert_eq!(read_back(&root), before, "{name}");
    }
}

/// Format rule 1: only the empty text is the empty diff.
#[test]
fn only_the_empty_text_is_the_empty_diff() {
    assert!(VerifiedDiff::parse("").unwrap().is_empty());
    for text in ["\n", " ", "reins-diff: {}\n"] {
        let error = VerifiedDiff::parse(text).unwrap_err();
        assert_eq!(error.code, ErrorCode::ValidationFailed, "{text:?}");
        assert_eq!(
            error.data_member("reason").unwrap(),
            "bad_format",
            "{text:?}"
        );
    }
}
