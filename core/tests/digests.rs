//! `args_hash` against the protocol's fixtures: wherever a valid fixture `<name>-hashed.json`
//! has an object `args` next to an `args_hash`, the digest is that of the RFC 8785 canonical
//! form of `args` (specification sections 10.4 and 14).

use std::path::{Path, PathBuf};

use reins_core::hash::args_hash;
use serde_json::Value;

fn hashed_fixtures(directory: &Path, found: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = std::fs::read_dir(directory)
        .unwrap_or_else(|error| panic!("{}: {error}", directory.display()))
        .map(|entry| entry.unwrap().path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            hashed_fixtures(&path, found);
        } else if path.to_string_lossy().ends_with("-hashed.json") {
            found.push(path);
        }
    }
}

fn check(value: &Value, path: &Path, pointer: &str, checked: &mut usize) {
    match value {
        Value::Object(members) => {
            if let (Some(Value::Object(args)), Some(Value::String(hash))) =
                (members.get("args"), members.get("args_hash"))
            {
                assert_eq!(
                    args_hash(args).as_str(),
                    hash,
                    "{} at {pointer}",
                    path.display()
                );
                *checked += 1;
            }
            for (name, member) in members {
                check(member, path, &format!("{pointer}/{name}"), checked);
            }
        }
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                check(item, path, &format!("{pointer}/{index}"), checked);
            }
        }
        _ => {}
    }
}

#[test]
fn args_hash_matches_the_hashed_fixtures() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../protocol/fixtures/valid");
    let mut fixtures = Vec::new();
    hashed_fixtures(&root, &mut fixtures);
    assert!(fixtures.len() >= 7, "{fixtures:?}");
    let mut checked = 0;
    for path in &fixtures {
        let value: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        check(&value, path, "", &mut checked);
    }
    assert!(
        checked >= fixtures.len(),
        "{checked} digests in {} fixtures",
        fixtures.len()
    );
}
