//! The verified-diff fixtures of the protocol (`protocol/fixtures/vdiff`, specification section
//! 5.6), played against this crate: [`VerifiedDiff::apply_to`] must give each fixture's outcome,
//! and the producer ([`vdiff::produce`]) must write exactly the diff of every fixture marked
//! `produced`.
//!
//! Each fixture is self-describing: `before` (the tree the diff is applied to), `diff` (the exact
//! text), and `expect`, either `{"after": tree}` (the complete tree afterwards, files and links
//! only) or `{"error": {"code", "data"}}` (the code, and the members of `data` that must be there
//! with these values). A tree maps a path to `{"kind": "file" | "exec", "content" |
//! "content_base64"}` or `{"kind": "link", "target"}`. The Go, Python and TypeScript appliers play
//! the same files.
//!
//! Every fixture must give exactly its outcome: there is no list of tolerated deviations.
//! Whatever the outcome, a refused diff must leave the directory exactly as it was, and nothing
//! may be written outside it.
//!
//! Unix only: the fixtures create symbolic links and executable files, which a Windows workspace
//! refuses (`links_unsupported`) or does not have.

#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use reins_tools::base64_decode;
use reins_tools::objects::Kind;
use reins_tools::vdiff::{self, Node};
use reins_tools::VerifiedDiff;
use serde_json::Value;

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../protocol/fixtures/vdiff")
}

struct Fixture {
    name: String,
    document: Value,
}

fn fixtures() -> Vec<Fixture> {
    let mut out: Vec<Fixture> = fs::read_dir(fixture_dir())
        .expect("protocol/fixtures/vdiff")
        .map(|entry| entry.expect("a fixture").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .map(|path| Fixture {
            name: path.file_stem().unwrap().to_string_lossy().into_owned(),
            document: serde_json::from_slice(&fs::read(&path).unwrap())
                .unwrap_or_else(|error| panic!("{}: {error}", path.display())),
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    assert!(out.len() >= 50, "the vdiff fixtures are missing");
    out
}

/// A tree as the fixture states it: path → (kind, bytes); a link's bytes are its target.
fn tree_of(value: &Value) -> BTreeMap<String, Node> {
    let mut tree = BTreeMap::new();
    for (path, entry) in value.as_object().expect("a tree is an object") {
        let kind = match entry["kind"].as_str() {
            Some("file") => Kind::File,
            Some("exec") => Kind::Exec,
            Some("link") => Kind::Link,
            other => panic!("{path}: kind {other:?}"),
        };
        let content = if let Some(target) = entry.get("target") {
            target.as_str().unwrap().as_bytes().to_vec()
        } else if let Some(text) = entry.get("content") {
            text.as_str().unwrap().as_bytes().to_vec()
        } else {
            base64_decode(entry["content_base64"].as_str().unwrap()).unwrap()
        };
        tree.insert(path.clone(), Node { kind, content });
    }
    tree
}

fn materialize(root: &Path, tree: &BTreeMap<String, Node>) {
    for (path, node) in tree {
        let full = root.join(path);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        match node.kind {
            Kind::Link => {
                std::os::unix::fs::symlink(std::str::from_utf8(&node.content).unwrap(), &full)
                    .unwrap()
            }
            Kind::File | Kind::Exec => {
                fs::write(&full, &node.content).unwrap();
                let mode = if node.kind == Kind::Exec {
                    0o755
                } else {
                    0o644
                };
                fs::set_permissions(&full, fs::Permissions::from_mode(mode)).unwrap();
            }
        }
    }
}

/// Every file and link under `dir`, as a tree (directories are implied by paths).
fn read_back(dir: &Path) -> BTreeMap<String, Node> {
    let mut tree = BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        for entry in fs::read_dir(&next).unwrap() {
            let path = entry.unwrap().path();
            let rel = path.strip_prefix(dir).unwrap().to_str().unwrap().to_owned();
            let meta = fs::symlink_metadata(&path).unwrap();
            let node = if meta.file_type().is_symlink() {
                let target = fs::read_link(&path).unwrap();
                Node {
                    kind: Kind::Link,
                    content: target.to_str().unwrap().as_bytes().to_vec(),
                }
            } else if meta.is_dir() {
                stack.push(path);
                continue;
            } else {
                Node {
                    kind: if meta.permissions().mode() & 0o100 != 0 {
                        Kind::Exec
                    } else {
                        Kind::File
                    },
                    content: fs::read(&path).unwrap(),
                }
            };
            tree.insert(rel, node);
        }
    }
    tree
}

/// Every directory under `dir` (not following links), relative to it: a refused diff writes
/// nothing, so it creates no directory either.
fn directories_of(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        for entry in fs::read_dir(&next).unwrap() {
            let path = entry.unwrap().path();
            if fs::symlink_metadata(&path).unwrap().is_dir() {
                found.push(path.strip_prefix(dir).unwrap().to_path_buf());
                stack.push(path);
            }
        }
    }
    found.sort();
    found
}

/// What applying the fixture's diff to its `before` gives: the tree afterwards, or the error.
enum Outcome {
    Applied(BTreeMap<String, Node>),
    Refused(Value),
}

/// Apply in a fresh directory `<tmp>/root`, and check what must hold whatever the outcome: a
/// refusal changes nothing, and nothing appears beside `root`.
fn play(fixture: &Fixture) -> Outcome {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    fs::create_dir(&root).unwrap();
    let before = tree_of(&fixture.document["before"]);
    materialize(&root, &before);
    let directories = directories_of(&root);
    let diff = fixture.document["diff"].as_str().expect("diff is a string");
    let result = VerifiedDiff::parse(diff).and_then(|parsed| parsed.apply_to(&root));
    let beside: Vec<_> = fs::read_dir(tmp.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(
        beside,
        vec![std::ffi::OsString::from("root")],
        "{}: something was written outside the directory",
        fixture.name
    );
    match result {
        Ok(_) => Outcome::Applied(read_back(&root)),
        Err(error) => {
            assert!(
                read_back(&root) == before,
                "{}: a refused diff ({error:?}) changed the directory",
                fixture.name
            );
            assert_eq!(
                directories_of(&root),
                directories,
                "{}: a refused diff ({error:?}) created or removed a directory",
                fixture.name
            );
            Outcome::Refused(serde_json::to_value(&error).unwrap())
        }
    }
}

/// `Ok` when the outcome is the fixture's `expect`; otherwise what differs.
fn compare(fixture: &Fixture, outcome: &Outcome) -> Result<(), String> {
    let expect = &fixture.document["expect"];
    match (outcome, expect.get("after"), expect.get("error")) {
        (Outcome::Applied(tree), Some(after), None) => {
            let after = tree_of(after);
            if *tree == after {
                Ok(())
            } else {
                Err(format!(
                    "applied, but the tree differs: got {:?}, expected {:?}",
                    tree.keys().collect::<Vec<_>>(),
                    after.keys().collect::<Vec<_>>()
                ))
            }
        }
        (Outcome::Applied(_), None, Some(error)) => Err(format!("applied; expected {error}")),
        (Outcome::Refused(got), Some(_), None) => Err(format!("refused with {got}")),
        (Outcome::Refused(got), None, Some(error)) => {
            if got["code"] != error["code"] {
                return Err(format!("refused with {got}; expected {error}"));
            }
            let empty = serde_json::Map::new();
            let wanted = error["data"].as_object().unwrap_or(&empty);
            let missing: Vec<&String> = wanted
                .iter()
                .filter(|(member, value)| got["data"].get(member.as_str()) != Some(value))
                .map(|(member, _)| member)
                .collect();
            if missing.is_empty() {
                Ok(())
            } else {
                Err(format!(
                    "refused with {got}; data members that differ: {missing:?} (expected {error})"
                ))
            }
        }
        _ => panic!("{}: expect is neither after nor error", fixture.name),
    }
}

#[test]
fn every_fixture_gives_its_outcome() {
    let mut failures = Vec::new();
    for fixture in fixtures() {
        if let Err(why) = compare(&fixture, &play(&fixture)) {
            failures.push(format!("{}: {why}", fixture.name));
        }
    }
    assert!(
        failures.is_empty(),
        "fixtures of section 5.6 that this crate does not follow:\n{}",
        failures.join("\n")
    );
}

#[test]
fn produced_fixtures_are_exactly_what_the_producer_writes() {
    let mut produced = 0;
    for fixture in fixtures() {
        if fixture.document.get("produced") != Some(&Value::Bool(true)) {
            continue;
        }
        let before = tree_of(&fixture.document["before"]);
        let after = tree_of(&fixture.document["expect"]["after"]);
        let diff = fixture.document["diff"].as_str().unwrap();
        // The revisions are opaque to the format; take them from the fixture's header line.
        let header: Value = diff
            .lines()
            .next()
            .and_then(|line| line.strip_prefix("reins-diff: "))
            .map(|json| serde_json::from_str(json).unwrap())
            .unwrap_or(Value::Null);
        let (text, _) = vdiff::produce(
            &before,
            &after,
            header["base_revision"].as_str(),
            header["revision"].as_str(),
        )
        .unwrap();
        assert_eq!(
            text, diff,
            "{}: the producer writes another text",
            fixture.name
        );
        produced += 1;
    }
    assert!(produced >= 20, "too few produced fixtures: {produced}");
}
