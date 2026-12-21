//! What the two suites that play `protocol/fixtures/vdiff` share: which fixtures a platform can
//! hold, and the links and modes of their trees.

use std::fs;
use std::path::Path;

use serde_json::Value;

/// Whether this platform can hold the fixture: Windows has no executable mode, and a workspace
/// there refuses symbolic links (`links_unsupported`), so the fixtures with either, in their
/// trees or in their diff, are left out.
pub fn playable(document: &Value) -> bool {
    cfg!(unix) || !needs_unix(document)
}

fn needs_unix(document: &Value) -> bool {
    let trees = [&document["before"], &document["expect"]["after"]];
    let other_kind = |entry: &Value| entry["kind"] != "file";
    let diff = document["diff"].as_str().unwrap_or_default();
    trees
        .iter()
        .filter_map(|tree| tree.as_object())
        .any(|tree| tree.values().any(other_kind))
        || ["base", "result"].iter().any(|side| {
            ["100755", "120000"]
                .iter()
                .any(|mode| diff.contains(&format!("\"{side}_mode\":\"{mode}\"")))
        })
}

/// Links and modes are few: most fixtures must play everywhere.
#[test]
fn most_fixtures_need_neither_links_nor_modes() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../protocol/fixtures/vdiff");
    let documents: Vec<Value> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| serde_json::from_slice(&fs::read(entry.unwrap().path()).unwrap()).unwrap())
        .collect();
    let left_out = documents.iter().filter(|it| needs_unix(it)).count();
    assert!(left_out > 0 && left_out * 3 < documents.len(), "{left_out}");
}

/// Create the link `path` to `target`.
#[cfg(unix)]
pub fn link(target: &[u8], path: &Path) {
    std::os::unix::fs::symlink(std::str::from_utf8(target).unwrap(), path).unwrap();
}

#[cfg(not(unix))]
pub fn link(_target: &[u8], path: &Path) {
    panic!("no link is created here: {}", path.display());
}

#[cfg(unix)]
pub fn set_executable(path: &Path, executable: bool) {
    use std::os::unix::fs::PermissionsExt;
    let mode = if executable { 0o755 } else { 0o644 };
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

#[cfg(not(unix))]
pub fn set_executable(path: &Path, executable: bool) {
    assert!(!executable, "no executable mode here: {}", path.display());
}

#[cfg(unix)]
pub fn is_executable(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o100 != 0
}

#[cfg(not(unix))]
pub fn is_executable(_meta: &fs::Metadata) -> bool {
    false
}

/// `path` below `dir` as a tree names it, with `/`.
pub fn relative(dir: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(dir).unwrap().to_str().unwrap();
    rel.replace(std::path::MAIN_SEPARATOR, "/")
}
