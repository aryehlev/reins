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
//!
//! Names that are aliases of `.git` on NTFS or HFS+ ([`is_git_alias`]: `.git.`, `git~1`,
//! `.git::$INDEX_ALLOCATION`, `.g\u{200c}it`) count as `.git` on every platform, because a
//! repository written on Linux may be checked out on Windows or macOS. Names Windows cannot hold
//! ([`windows_name_problem`]: device names such as `aux.c`, `<>:"|?*`, a trailing dot or space) are
//! refused on Windows only: they are legal elsewhere, and real repositories use them. On a file
//! system that folds names (case-insensitive, or normalization-insensitive like APFS), a path must
//! name an entry with its exact on-disk spelling ([`spelling`]).

use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

/// Whether a workspace-relative path (already split on `/`) can be carried by a unified diff
/// and by the protocol: valid UTF-8 (guaranteed by `&str`), no control characters, no
/// backslash, no trailing white space (diff headers lose it), and no first segment that starts
/// with an ASCII letter and `:` (`c:notes.txt`), which a verified diff's applier reads as a drive
/// prefix and refuses (specification section 5.6, apply step 2). Such a name is legal on Linux
/// and macOS, so a walk meets it and leaves it out like a name with a backslash.
pub fn representable(path: &str) -> bool {
    let bytes = path.as_bytes();
    !path.is_empty()
        && !(bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
        && !path
            .chars()
            .any(|c| c.is_control() || c == '\\' || c == '\u{2028}' || c == '\u{2029}')
        && !path.ends_with(char::is_whitespace)
}

/// The canonical workspace-relative form of `path`, or why it is refused. On Windows a component
/// that cannot be a Windows file name ([`windows_name_problem`]) is refused too.
pub fn normalize(path: &str) -> Result<String, String> {
    normalize_for(path, cfg!(windows))
}

/// [`normalize`] with the Windows name rules on (`windows`) or off, whatever the platform: the
/// rules are tested on every platform through this function.
#[doc(hidden)]
pub fn normalize_for(path: &str, windows: bool) -> Result<String, String> {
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
    if windows {
        windows_names(&normal)?;
    }
    Ok(normal)
}

/// The start of the reason [`normalize`] gives for a name Windows cannot hold; the crate's errors
/// recognise it to add `data.reason` `windows_name`.
pub const WINDOWS_NAME: &str = "is not a valid file name on Windows";

/// `Ok` when every component of the normalized `rel` can be a Windows file name.
pub fn windows_names(rel: &str) -> Result<(), String> {
    for part in rel.split('/') {
        if let Some(problem) = windows_name_problem(part) {
            return Err(format!("{WINDOWS_NAME}: {part:?} {problem}"));
        }
    }
    Ok(())
}

/// The device names of Windows: a file name whose part before the first `.` is one of them (any
/// letter case, trailing spaces ignored) opens the device instead of a file.
const DEVICE_NAMES: [&str; 6] = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"];

/// Why a name (one component) cannot be a file name on Windows, if it cannot: a reserved device
/// name with any extension (`CON`, `nul.txt`, `COM1`, `LPT9.log`, `COM¹`, `CONIN$`), a character
/// Windows does not allow (`<>:"/\|?*` and control characters; `:` also opens an alternate data
/// stream), or a trailing dot or space (Win32 removes them, so `.git.` is `.git`).
pub fn windows_name_problem(name: &str) -> Option<&'static str> {
    if name.is_empty() {
        return Some("is empty");
    }
    if name.chars().any(|c| {
        (c as u32) < 0x20 || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
    }) {
        return Some("contains a character Windows does not allow in file names (<>:\"/\\|?* or a control character)");
    }
    if name.ends_with('.') || name.ends_with(' ') {
        return Some("ends with a dot or a space, which Windows removes");
    }
    let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    let upper = stem.to_uppercase();
    let numbered = |prefix: &str| {
        upper.strip_prefix(prefix).is_some_and(|rest| {
            let mut chars = rest.chars();
            matches!(
                (chars.next(), chars.next()),
                (Some('0'..='9' | '¹' | '²' | '³'), None)
            )
        })
    };
    if DEVICE_NAMES.contains(&upper.as_str()) || numbered("COM") || numbered("LPT") {
        return Some("is a reserved device name");
    }
    None
}

/// Whether a code point is one HFS+ ignores in names (git's `is_hfs_dotgit` list).
fn hfs_ignorable(c: char) -> bool {
    matches!(c, '\u{200c}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{206a}'..='\u{206f}' | '\u{feff}')
}

/// Whether a component is an alias of `.git` on NTFS or HFS+ (git's `is_ntfs_dotgit` and
/// `is_hfs_dotgit`): `.git` in any letter case after removing the code points HFS+ ignores
/// (U+200C–U+200F, U+202A–U+202E, U+206A–U+206F, U+FEFF), everything from the first `:` (an
/// alternate data stream) and trailing dots and spaces; or the short name `git~` followed by
/// digits. Workspace tools treat every such name as `.git`, on every platform.
pub fn is_git_alias(name: &str) -> bool {
    let visible: String = name.chars().filter(|c| !hfs_ignorable(*c)).collect();
    let stream = visible.split(':').next().unwrap_or("");
    let trimmed = stream.trim_end_matches(['.', ' ']);
    if trimmed.eq_ignore_ascii_case(".git") {
        return true;
    }
    trimmed.len() > 4
        && trimmed.is_char_boundary(4)
        && trimmed[..4].eq_ignore_ascii_case("git~")
        && trimmed[4..].bytes().all(|byte| byte.is_ascii_digit())
}

/// `path` as other programs are given it: on Windows without the verbatim prefix that
/// `std::fs::canonicalize` adds and that many programs (git among them) do not understand, where
/// Win32 can express the path without it ([`simplify_verbatim`]); elsewhere as it is.
pub fn for_programs(path: &Path) -> PathBuf {
    match path.to_str() {
        Some(text) if cfg!(windows) => PathBuf::from(simplify_verbatim(text).as_ref()),
        _ => path.to_path_buf(),
    }
}

/// `root` as a value of git's `safe.directory`: [`for_programs`], with `/` on Windows, as git
/// writes the paths it compares it with.
pub(crate) fn for_git(root: &Path) -> String {
    let root = for_programs(root).to_string_lossy().into_owned();
    if cfg!(windows) {
        root.replace('\\', "/")
    } else {
        root
    }
}

/// A Windows path without its verbatim prefix where Win32 can express it: `\\?\C:\x` becomes
/// `C:\x` and `\\?\UNC\server\share\x` becomes `\\server\share\x`. A path that Win32 would
/// read differently without the prefix (a component it rewrites, such as `x.` or `aux`, or `.`
/// and `..` components) and every other path are returned unchanged. String level only.
pub fn simplify_verbatim(path: &str) -> Cow<'_, str> {
    let (prefix, rest) = if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        (r"\\", rest)
    } else if let Some(rest) = path.strip_prefix(r"\\?\") {
        let drive = rest.as_bytes();
        // Only `X:\…`: `\\?\X:` without a separator would become drive-relative.
        if drive.len() < 3
            || !drive[0].is_ascii_alphabetic()
            || drive[1] != b':'
            || drive[2] != b'\\'
        {
            return Cow::Borrowed(path);
        }
        ("", rest)
    } else {
        return Cow::Borrowed(path);
    };
    let names = if prefix.is_empty() {
        rest.get(3..).unwrap_or("")
    } else {
        rest
    };
    let expressible = names.is_empty()
        || names.split('\\').all(|part| {
            !part.is_empty() && part != "." && part != ".." && windows_name_problem(part).is_none()
        });
    if expressible {
        Cow::Owned(format!("{prefix}{rest}"))
    } else {
        Cow::Borrowed(path)
    }
}

/// The part of the Windows path `location` below `root`, both simplified
/// ([`simplify_verbatim`]); the drive letter compares in any case. `None` when `location` is not
/// below `root`, or when either still needs its verbatim prefix.
pub(crate) fn windows_inside(root: &str, location: &str) -> Option<String> {
    let (root, location) = (simplify_verbatim(root), simplify_verbatim(location));
    if root.starts_with(r"\\?\") || location.starts_with(r"\\?\") {
        return None;
    }
    let root = root.trim_end_matches('\\');
    if location.len() < root.len() || !location.is_char_boundary(root.len()) {
        return None;
    }
    let (head, rest) = location.split_at(root.len());
    let drive = root.len() >= 2 && root.as_bytes()[1] == b':';
    let same = if drive {
        // `root` starts with two ASCII bytes; `head` may not (`get` keeps a multi-byte first
        // character from panicking).
        match (head.get(..2), head.get(2..)) {
            (Some(letter), Some(names)) => {
                letter.eq_ignore_ascii_case(&root[..2]) && names == &root[2..]
            }
            _ => false,
        }
    } else {
        head == root
    };
    if !same {
        return None;
    }
    match rest.strip_prefix('\\') {
        Some(rest) => Some(rest.to_owned()),
        None if rest.is_empty() => Some(String::new()),
        None => None,
    }
}

/// Whether a normalized path lies inside a `.git` directory (any letter case, or any alias of
/// `.git` on NTFS or HFS+: [`is_git_alias`]), which workspace tools never read or write: git's own
/// data is reached through the git tools only.
pub fn in_git_dir(path: &str) -> bool {
    path.split('/').any(is_git_alias)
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

/// `Ok` when the absolute `location` lies inside `root` and outside `.git` (and its aliases,
/// [`is_git_alias`]). On Windows both go through [`simplify_verbatim`] first, so a canonical
/// (verbatim) root and a link target written without the prefix compare; a location that still
/// needs the prefix is refused.
pub fn confined(root: &Path, location: &Path) -> Result<(), String> {
    let outside = || "leaves the workspace".to_owned();
    let names: Vec<String> = if cfg!(windows) {
        let inside = windows_inside(&root.to_string_lossy(), &location.to_string_lossy())
            .ok_or_else(outside)?;
        inside
            .split('\\')
            .filter(|part| !part.is_empty())
            .map(str::to_owned)
            .collect()
    } else {
        let inside = location.strip_prefix(root).map_err(|_| outside())?;
        inside
            .components()
            .map(|part| part.as_os_str().to_string_lossy().into_owned())
            .collect()
    };
    if names.iter().any(|part| is_git_alias(part)) {
        return Err("lies inside .git; use the git tools for repository data".to_owned());
    }
    Ok(())
}

/// What [`spelling`] found: on a file system that folds names, the path reaches an entry that is
/// spelled differently on disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Collision {
    /// The path as requested.
    pub path: String,
    /// The path with the on-disk spelling of the entry it reaches, when it could be told.
    pub existing: Option<String>,
}

/// How names compare on a file system that folds them: Unicode lower case of the NFC form, so
/// that `A.txt` and `a.txt`, and `é` composed and decomposed, are one name (NTFS folds case, APFS
/// and HFS+ case and normalization).
pub fn fold_name(name: &str) -> String {
    icu_normalizer::ComposingNormalizerBorrowed::new_nfc()
        .normalize(name)
        .to_lowercase()
}

/// Directory listings read during one call of [`spelling`]: each directory is read once.
pub type Listings = HashMap<PathBuf, Option<Vec<OsString>>>;

/// On a file system that folds names: `Ok` when every component of the normalized `rel` that
/// exists under `root` is spelled exactly as on disk. A component that exists only under another
/// spelling (`A.txt` where `a.txt` is, or that the file system resolves to an entry no listing
/// spells the same way) is a [`Collision`]: writing it would write the other entry while the
/// manifest recorded a new path. Missing components end the check.
///
/// Another writer can create an entry after its directory was listed. So a directory is listed
/// once more before anything in it is a [`Collision`].
pub fn spelling(root: &Path, rel: &str, listings: &mut Listings) -> Result<(), Collision> {
    let mut dir = root.to_path_buf();
    let mut done: Vec<&str> = Vec::new();
    for name in rel.split('/') {
        let requested = OsStr::new(name);
        let mut again = false;
        loop {
            let entries = listings.entry(dir.clone()).or_insert_with(|| {
                fs::read_dir(&dir).ok().map(|entries| {
                    entries
                        .filter_map(|entry| entry.ok().map(|entry| entry.file_name()))
                        .collect()
                })
            });
            let Some(entries) = entries else {
                return Ok(());
            };
            if entries.iter().any(|entry| entry == requested) {
                break;
            }
            let folded = fold_name(name);
            let existing = entries
                .iter()
                .filter_map(|entry| entry.to_str())
                .find(|entry| fold_name(entry) == folded);
            if existing.is_none() && fs::symlink_metadata(dir.join(name)).is_err() {
                return Ok(());
            }
            if again {
                let joined = |spelled: &str| {
                    let mut path = done.join("/");
                    if !path.is_empty() {
                        path.push('/');
                    }
                    path.push_str(spelled);
                    path
                };
                return Err(Collision {
                    path: joined(name),
                    existing: existing.map(joined),
                });
            }
            again = true;
            listings.remove(&dir);
        }
        done.push(name);
        dir.push(name);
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

    /// Review finding S8P2-SPEC-01: a root name such as `c:notes.txt` is legal on Linux, but
    /// every verified-diff applier refuses it as a drive prefix (section 5.6 step 2), so the walk
    /// must not let it into a tree. A colon later in the path, or after a longer first part, is
    /// fine.
    #[test]
    fn drive_like_first_segments_are_not_representable() {
        for bad in ["c:notes.txt", "Z:", "c:dir/file.txt", "a:b"] {
            assert!(!representable(bad), "{bad:?}");
        }
        for good in ["dir/c:notes.txt", "ab:c", "1:x", ":x", "notes:c"] {
            assert!(representable(good), "{good:?}");
        }
    }

    /// WIN-TOOLS: names Win32 rewrites or opens as devices are refused by the Windows rules, and
    /// only by them (`aux.c` is a legal name elsewhere, and real repositories have one).
    #[test]
    fn windows_reserved_names_are_refused() {
        for name in [
            "CON",
            "con.txt",
            "Prn",
            "aux.c",
            "NUL.tar.gz",
            "COM1",
            "com0",
            "COM¹",
            "lpt³.x",
            "LPT9.log",
            "CONIN$",
            "conout$.txt",
            "CON .txt",
            "nul ",
            "a.",
            "a ",
            "x..",
        ] {
            assert!(windows_name_problem(name).is_some(), "{name:?}");
        }
        for name in [
            "console",
            "com",
            "COM10",
            "LPT",
            "auxiliary.c",
            "nul_",
            "a.b",
            ".a",
            "CONIN",
            "a$",
            "é.txt",
            "COMx",
        ] {
            assert_eq!(windows_name_problem(name), None, "{name:?}");
        }
        // Through `normalize`: refused with the Windows rules only, with a reason the crate's
        // errors recognise.
        assert_eq!(normalize_for("src/aux.c", false).unwrap(), "src/aux.c");
        let reason = normalize_for("src/aux.c", true).unwrap_err();
        assert!(reason.starts_with(WINDOWS_NAME), "{reason}");
        assert!(normalize_for("lpt9.log/x", true).is_err());
        assert_eq!(normalize_for("src/main.rs", true).unwrap(), "src/main.rs");
        assert_eq!(normalize("src/aux.c").is_ok(), !cfg!(windows));
    }

    /// WIN-TOOLS: `:` (alternate data streams) and the other characters Windows forbids.
    #[test]
    fn ads_and_forbidden_characters() {
        for name in [
            "a:b",
            "file.txt::$DATA",
            ".git::$INDEX_ALLOCATION",
            "a<b",
            "a>b",
            "a\"b",
            "a|b",
            "a?b",
            "a*b",
            "a\\b",
            "a\u{1}b",
            "tab\there",
        ] {
            assert!(windows_name_problem(name).is_some(), "{name:?}");
        }
        assert!(windows_names("ok/also ok/fine.txt").is_ok());
        let error = windows_names("ok/a:b/c").unwrap_err();
        assert!(error.contains("\"a:b\""), "{error}");
    }

    /// WIN-TOOLS: every NTFS and HFS+ alias of `.git` is `.git`, on every platform. Revert check:
    /// `eq_ignore_ascii_case(".git")` misses `.git.`, `.git::$INDEX_ALLOCATION`, `git~1`,
    /// `GIT~12`, `.g\u{200c}it` and `.\u{feff}git`.
    #[test]
    fn git_aliases() {
        for name in [
            ".git",
            ".GIT",
            ".git.",
            ".git ",
            ".git. . ",
            ".git::$INDEX_ALLOCATION",
            ".GIT:stream",
            "git~1",
            "GIT~12",
            ".g\u{200c}it",
            ".\u{feff}git",
            "\u{206a}.GiT\u{202e}",
        ] {
            assert!(is_git_alias(name), "{name:?}");
        }
        for name in [
            ".github",
            "git~a",
            "git~",
            "git",
            ".gitignore",
            ".gitattributes",
            "x.git",
            "git~1x",
            "a:.git",
            "",
        ] {
            assert!(!is_git_alias(name), "{name:?}");
        }
        assert!(in_git_dir("sub/git~1/config"));
        assert!(in_git_dir(".g\u{200d}it/HEAD"));
        assert!(!in_git_dir("src/git~x/a"));
    }

    /// WIN-TOOLS: verbatim prefixes come off where Win32 reads the rest the same way.
    #[test]
    fn verbatim_prefixes_simplify() {
        for (path, simple) in [
            (r"\\?\C:\work\repo", r"C:\work\repo"),
            (r"\\?\c:\", r"c:\"),
            (r"\\?\UNC\server\share\x", r"\\server\share\x"),
            (r"C:\already", r"C:\already"),
            (r"\\server\share", r"\\server\share"),
            // Kept: Win32 would rewrite these without the prefix.
            (r"\\?\C:\work\name.", r"\\?\C:\work\name."),
            (r"\\?\C:\work\aux", r"\\?\C:\work\aux"),
            (r"\\?\C:\a\..\b", r"\\?\C:\a\..\b"),
            (r"\\?\C:\a\\b", r"\\?\C:\a\\b"),
            (r"\\?\C:", r"\\?\C:"),
            (r"\\?\GLOBALROOT\Device\x", r"\\?\GLOBALROOT\Device\x"),
            (r"\\?\Volume{1}\x", r"\\?\Volume{1}\x"),
        ] {
            assert_eq!(simplify_verbatim(path), simple, "{path:?}");
        }
        // Confinement compares the simplified forms, the drive letter in any case.
        let root = r"\\?\C:\work\repo";
        assert_eq!(
            windows_inside(root, r"c:\work\repo\src\a.rs").as_deref(),
            Some(r"src\a.rs")
        );
        assert_eq!(
            windows_inside(root, r"\\?\C:\work\repo").as_deref(),
            Some("")
        );
        assert_eq!(windows_inside(root, r"C:\work\repo2\a"), None);
        assert_eq!(windows_inside(root, r"C:\work"), None);
        assert_eq!(windows_inside(root, r"D:\work\repo\a"), None);
        assert_eq!(windows_inside(root, r"\\?\C:\work\repo\x."), None);
        assert_eq!(windows_inside(r"C:\", r"C:\x").as_deref(), Some("x"));
        // A location that starts with a multi-byte character is outside, without a panic.
        assert_eq!(windows_inside(root, "\\€abcdefghijklmnop"), None);
        assert_eq!(windows_inside(r"C:\a", "é\\aa"), None);
    }

    /// WIN-TOOLS: on a file system that folds names, only the exact on-disk spelling of an
    /// existing entry is accepted. Tested on any file system: the listing decides.
    #[test]
    fn spelling_finds_case_and_normalization_collisions() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("Src")).unwrap();
        fs::write(root.join("Src/a.txt"), "a").unwrap();
        fs::write(root.join("\u{e9}.txt"), "nfc").unwrap();
        let mut listings = Listings::new();
        assert_eq!(spelling(root, "Src/a.txt", &mut listings), Ok(()));
        assert_eq!(spelling(root, "Src/new/b.txt", &mut listings), Ok(()));
        assert_eq!(spelling(root, "new.txt", &mut listings), Ok(()));
        assert_eq!(
            spelling(root, "src/a.txt", &mut listings),
            Err(Collision {
                path: "src".to_owned(),
                existing: Some("Src".to_owned()),
            })
        );
        assert_eq!(
            spelling(root, "Src/A.TXT", &mut listings),
            Err(Collision {
                path: "Src/A.TXT".to_owned(),
                existing: Some("Src/a.txt".to_owned()),
            })
        );
        assert_eq!(
            spelling(root, "e\u{301}.txt", &mut listings),
            Err(Collision {
                path: "e\u{301}.txt".to_owned(),
                existing: Some("\u{e9}.txt".to_owned()),
            })
        );
        assert_eq!(fold_name("A\u{301}.TXT"), fold_name("\u{e1}.txt"));
        assert_ne!(fold_name("a.txt"), fold_name("b.txt"));
    }

    /// What another writer did after a directory was listed counts.
    #[test]
    fn spelling_lists_again_before_it_finds_a_collision() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("old.txt"), "old").unwrap();
        let mut listings = Listings::new();
        assert_eq!(spelling(root, "new/a.txt", &mut listings), Ok(()));
        fs::create_dir(root.join("new")).unwrap();
        fs::rename(root.join("old.txt"), root.join("Old.txt")).unwrap();
        assert_eq!(spelling(root, "new/a.txt", &mut listings), Ok(()));
        let before = |name: &str| Some(vec![OsString::from(name)]);
        listings.insert(root.to_path_buf(), before("old.txt"));
        assert_eq!(spelling(root, "Old.txt", &mut listings), Ok(()));
        listings.insert(root.to_path_buf(), before("old.txt"));
        assert_eq!(
            spelling(root, "OLD.txt", &mut listings),
            Err(Collision {
                path: "OLD.txt".to_owned(),
                existing: Some("Old.txt".to_owned()),
            })
        );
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
