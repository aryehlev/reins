//! Workspace-relative paths and confinement (specification sections 7.6 and 12, rule 6).
//!
//! Every path a tool receives is untrusted. [`normalize`] turns it into the one canonical
//! workspace-relative form (`/` separators, no `.`, no empty and no `..` components) or rejects
//! it: absolute paths, `..` that leaves the root, NUL, backslashes and names a unified diff
//! cannot carry are refused. [`resolve`] then maps the relative path to a location under the
//! (canonical) root, following symbolic links component by component with the operating
//! system's semantics (so `link/..` is the parent of where `link` leads, not the directory
//! that holds `link`), and refuses a location outside the root or inside `.git`. The location
//! it returns contains no symbolic link: a writer that creates the missing directories of it
//! writes exactly there. [`resolve_link`] checks where a link about to be created would lead,
//! in the tree as it will be after the whole change ([`Plan`]), so that several links created
//! together cannot combine into a way out.
//!
//! Confinement is checked when a path is resolved. A process that swaps a directory for a
//! symbolic link between the check and the use (a time-of-check race) is not prevented: the
//! crate forbids `unsafe` and the standard library has no `openat`. Tools of one run execute one
//! at a time, so only a process outside the run can race, and such a process is outside what a
//! workspace can contain anyway.

use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

/// Whether a workspace-relative path (already split on `/`) can be carried by a unified diff
/// and by the protocol: valid UTF-8 (guaranteed by `&str`), no control characters, no
/// backslash, and no trailing white space (diff headers lose it).
pub fn representable(path: &str) -> bool {
    !path.is_empty()
        && !path
            .chars()
            .any(|c| c.is_control() || c == '\\' || c == '\u{2028}' || c == '\u{2029}')
        && !path.ends_with(char::is_whitespace)
}

/// The canonical workspace-relative form of `path`, or why it is refused.
pub fn normalize(path: &str) -> Result<String, String> {
    if path.is_empty() {
        return Err("is empty".to_owned());
    }
    if path.contains('\0') {
        return Err("contains NUL".to_owned());
    }
    if path.contains('\\') {
        return Err("contains a backslash".to_owned());
    }
    let bytes = path.as_bytes();
    if path.starts_with('/')
        || (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
    {
        return Err("is absolute; workspace paths are relative to the workspace root".to_owned());
    }
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return Err("leaves the workspace".to_owned());
                }
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        return Err("names the workspace root, not a file".to_owned());
    }
    let normal = parts.join("/");
    if !representable(&normal) {
        return Err(
            "contains characters a unified diff cannot carry (control characters or trailing white space)"
                .to_owned(),
        );
    }
    Ok(normal)
}

/// Whether a normalized path lies inside a `.git` directory (any letter case), which workspace
/// tools never read or write: git's own data is reached through the git tools only.
pub fn in_git_dir(path: &str) -> bool {
    path.split('/')
        .any(|part| part.eq_ignore_ascii_case(".git"))
}

/// What a resolution is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// Reading: a final symbolic link is followed if it stays inside the root.
    Read,
    /// Writing: a final symbolic link is refused; the path is replaced, never written through.
    Write,
}

/// Lexically normalise an absolute path (`.` and `..` removed without touching the disk).
pub fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

const MAX_LINKS: usize = 40;

/// What a change that is about to be written makes of a location: used by
/// [`resolve_planned`] and [`resolve_link`] to see the tree as it will be after the change, so
/// that links created together are checked together.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Planned {
    /// A symbolic link with this target.
    Link(PathBuf),
    /// A regular file.
    File,
    /// Nothing (the entry is deleted).
    Absent,
}

/// Planned entries by absolute location (as [`resolve`] computes locations).
pub type Plan = HashMap<PathBuf, Planned>;

/// One step of a path walk.
enum Step {
    /// Start again at an absolute location (`/`, or a Windows prefix).
    Restart(PathBuf),
    /// `..`
    Up,
    /// A name.
    Name(OsString),
}

fn steps(path: &Path) -> Vec<Step> {
    let mut out = Vec::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => out.push(Step::Restart(PathBuf::from(prefix.as_os_str()))),
            Component::RootDir => match out.last_mut() {
                // `C:` followed by `\`: one absolute start.
                Some(Step::Restart(start)) => start.push(component.as_os_str()),
                _ => out.push(Step::Restart(PathBuf::from(component.as_os_str()))),
            },
            Component::CurDir => {}
            Component::ParentDir => out.push(Step::Up),
            Component::Normal(name) => out.push(Step::Name(name.to_owned())),
        }
    }
    out
}

/// What a location is, the plan taking precedence over the disk.
enum Found {
    Link(PathBuf),
    Dir,
    File,
    Missing,
}

fn lookup(location: &Path, plan: &Plan) -> Result<Found, String> {
    if let Some(planned) = plan.get(location) {
        return Ok(match planned {
            Planned::Link(target) => Found::Link(target.clone()),
            Planned::File => Found::File,
            Planned::Absent => Found::Missing,
        });
    }
    match fs::symlink_metadata(location) {
        Ok(meta) if meta.file_type().is_symlink() => fs::read_link(location)
            .map(Found::Link)
            .map_err(|error| error.to_string()),
        Ok(meta) if meta.is_dir() => Ok(Found::Dir),
        Ok(_) => Ok(Found::File),
        // Below a file the plan deletes: missing once the change is written.
        Err(error)
            if error.kind() == io::ErrorKind::NotFound
                || error.kind() == io::ErrorKind::NotADirectory =>
        {
            Ok(Found::Missing)
        }
        Err(error) => Err(error.to_string()),
    }
}

/// Walk `steps` from the directory `start` the way the operating system resolves a path,
/// following every symbolic link (the plan's before the disk's), and return the location
/// reached. Components that do not exist are taken as directories still to be created, so
/// the result is a real directory path followed by plain names. The result must lie inside
/// `root` and outside `.git`; intermediate locations may lie anywhere (a link may leave the
/// root and come back).
fn walk(
    root: &Path,
    start: PathBuf,
    path: Vec<Step>,
    access: Access,
    plan: &Plan,
) -> Result<PathBuf, String> {
    let mut current = start;
    let mut queue: VecDeque<Step> = path.into();
    let mut links = 0;
    let mut through_link = false;
    while let Some(step) = queue.pop_front() {
        match step {
            Step::Restart(start) => current = start,
            Step::Up => {
                current.pop();
            }
            Step::Name(name) => {
                let candidate = current.join(&name);
                let last = queue.is_empty();
                match lookup(&candidate, plan)? {
                    Found::Link(target) => {
                        if last && access == Access::Write {
                            return Err("is a symbolic link; change the file it points to instead"
                                .to_owned());
                        }
                        links += 1;
                        if links > MAX_LINKS {
                            return Err("has too many levels of symbolic links".to_owned());
                        }
                        let expanded = steps(&target);
                        if expanded.is_empty() && target.as_os_str().is_empty() {
                            return Err(
                                "goes through a symbolic link with an empty target".to_owned()
                            );
                        }
                        through_link = true;
                        // A relative target continues from the link's own directory.
                        for step in expanded.into_iter().rev() {
                            queue.push_front(step);
                        }
                    }
                    Found::Dir | Found::Missing => current = candidate,
                    Found::File => {
                        if !last {
                            return Err("goes through a file as if it were a directory".to_owned());
                        }
                        current = candidate;
                    }
                }
            }
        }
    }
    confined(root, &current).map_err(|reason| {
        if through_link && !current.starts_with(root) {
            "leaves the workspace through a symbolic link".to_owned()
        } else {
            reason
        }
    })?;
    Ok(current)
}

/// `Ok` when the absolute `location` lies inside `root` and outside `.git`.
pub fn confined(root: &Path, location: &Path) -> Result<(), String> {
    let Ok(inside) = location.strip_prefix(root) else {
        return Err("leaves the workspace".to_owned());
    };
    if inside.components().any(|part| {
        part.as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(".git")
    }) {
        return Err("lies inside .git; use the git tools for repository data".to_owned());
    }
    Ok(())
}

/// The location of the normalized workspace-relative `rel` under `root`, which must be
/// canonical. Every symbolic link met on the way is followed with the operating system's
/// semantics (`..` after a link applies to where the link leads, not to its name), and the
/// location reached must lie inside `root` and outside `.git`. Components that do not exist
/// are kept as plain names, so the result is a real directory followed by names a writer may
/// create as directories: nothing in it is a symbolic link. With [`Access::Write`] a final
/// symbolic link is refused.
pub fn resolve(root: &Path, rel: &str, access: Access) -> Result<PathBuf, String> {
    resolve_planned(root, rel, access, &Plan::new())
}

/// [`resolve`] in the tree as it will be once `plan` is written.
pub fn resolve_planned(
    root: &Path,
    rel: &str,
    access: Access,
    plan: &Plan,
) -> Result<PathBuf, String> {
    walk(
        root,
        root.to_path_buf(),
        steps(Path::new(rel)),
        access,
        plan,
    )
}

/// Where a symbolic link in the directory `dir` (a location [`resolve`] produced) with
/// `target` leads, in the tree as it will be once `plan` is written; it must lead inside
/// `root` and outside `.git`.
pub fn resolve_link(
    root: &Path,
    dir: &Path,
    target: &Path,
    plan: &Plan,
) -> Result<PathBuf, String> {
    if target.as_os_str().is_empty() {
        return Err("is empty".to_owned());
    }
    walk(root, dir.to_path_buf(), steps(target), Access::Read, plan)
}

/// The relative path from directory `from` to `to`, both absolute and lexically normal.
pub fn relative(from: &Path, to: &Path) -> PathBuf {
    let from: Vec<Component> = from.components().collect();
    let to: Vec<Component> = to.components().collect();
    let common = from
        .iter()
        .zip(to.iter())
        .take_while(|(a, b)| a == b)
        .count();
    let mut out = PathBuf::new();
    for _ in common..from.len() {
        out.push("..");
    }
    for part in &to[common..] {
        out.push(part.as_os_str());
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalization() {
        assert_eq!(normalize("a/./b//c").unwrap(), "a/b/c");
        assert_eq!(normalize("a/../b").unwrap(), "b");
        assert_eq!(
            normalize("docs/שלום/naïve.md").unwrap(),
            "docs/שלום/naïve.md"
        );
        for bad in [
            "",
            "/etc/passwd",
            "C:/x",
            "../x",
            "a/../../b",
            ".",
            "a/..",
            "a\\b",
            "a\0b",
            "a\nb",
            "a ",
        ] {
            assert!(normalize(bad).is_err(), "{bad:?}");
        }
        assert!(in_git_dir(".git/config"));
        assert!(in_git_dir("sub/.GIT/hooks/pre-commit"));
        assert!(!in_git_dir(".github/workflows/ci.yml"));
    }

    #[test]
    fn relative_paths() {
        assert_eq!(
            relative(Path::new("/a/b"), Path::new("/a/c/d")),
            PathBuf::from("../c/d")
        );
        assert_eq!(
            relative(Path::new("/a"), Path::new("/a/x")),
            PathBuf::from("x")
        );
        assert_eq!(
            relative(Path::new("/a"), Path::new("/a")),
            PathBuf::from(".")
        );
    }
}
