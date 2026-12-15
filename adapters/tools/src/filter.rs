//! Which files belong to a workspace: ignore rules and the directory walk.
//!
//! A workspace's content is every regular file and symbolic link under its root except:
//!
//! * directories (and files) named in [`DEFAULT_IGNORES`] at any depth, unless
//!   [`Rules::default_ignores`] is off (`.git` is always excluded);
//! * paths excluded by `.gitignore` files inside the root (git's syntax and precedence; files
//!   above the root, the global excludes file and `.git/info/exclude` are not read, so that a
//!   disposable copy and its original have the same content);
//! * paths matched by [`Rules::extra`] (lines in `.gitignore` syntax);
//! * names a unified diff cannot carry ([`crate::path::representable`]) and file types other
//!   than regular files and links (sockets, FIFOs, devices); these are reported as skipped.
//!
//! The paths in [`Rules::keep`] count even when a rule above excludes them: a workspace over
//! a git repository fills it with the files git tracks that the ignore rules would leave out
//! (a committed `dist/`, force-added fixtures), because git's own ignore rules never apply to
//! tracked files.
//!
//! Symbolic links are entries of their own and are never followed by the walk.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use ignore::WalkBuilder;

use crate::path::representable;

/// Directory names that are never content by default: version-control data, build output,
/// dependency caches and virtual environments.
pub const DEFAULT_IGNORES: [&str; 5] = [".git", "target", "node_modules", "__pycache__", ".venv"];

/// Prefix of the temporary files the crate writes before renaming them into place.
pub(crate) const TEMP_PREFIX: &str = ".reins-tmp.";

/// The ignore rules of a workspace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rules {
    /// Exclude [`DEFAULT_IGNORES`] (default true). `.git` is excluded either way.
    pub default_ignores: bool,
    /// Honour `.gitignore` files inside the root (default true).
    pub gitignore: bool,
    /// Further exclusions, one `.gitignore` line each.
    pub extra: Vec<String>,
    /// Absolute directories never walked (the crate's own state, when it lies under a root).
    pub exclude_dirs: Vec<PathBuf>,
    /// Workspace-relative paths that count although the rules above exclude them (files git
    /// tracks), when they exist as a file or a link.
    pub keep: Vec<String>,
}

impl Default for Rules {
    fn default() -> Self {
        Self {
            default_ignores: true,
            gitignore: true,
            extra: Vec::new(),
            exclude_dirs: Vec::new(),
            keep: Vec::new(),
        }
    }
}

/// What kind of entry a path is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    /// A regular file.
    File,
    /// A symbolic link.
    Link,
    /// A directory (only reported by [`walk_tree`]).
    Dir,
}

/// One entry of a walk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Workspace-relative path with `/` separators.
    pub path: String,
    /// Its kind.
    pub kind: EntryKind,
    /// Its location.
    pub full: PathBuf,
}

/// An entry a walk left out of the content.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skipped {
    /// Workspace-relative path, lossily converted to text (for diagnostics only).
    pub path: String,
    /// Its location.
    pub full: PathBuf,
    /// Its kind, when it is a file, a link or a directory (its name is the problem); `None`
    /// for sockets, FIFOs and devices.
    pub kind: Option<EntryKind>,
}

/// The result of a walk.
#[derive(Clone, Debug, Default)]
pub struct Walk {
    /// Entries in byte order of their paths.
    pub entries: Vec<Entry>,
    /// Entries left out because their names cannot be represented, or their type is not a
    /// file, link or directory.
    pub skipped: Vec<Skipped>,
}

fn extra_matcher(root: &Path, rules: &Rules) -> Result<Option<Gitignore>, String> {
    if rules.extra.is_empty() {
        return Ok(None);
    }
    let mut builder = GitignoreBuilder::new(root);
    for line in &rules.extra {
        builder
            .add_line(None, line)
            .map_err(|error| format!("bad ignore pattern {line:?}: {error}"))?;
    }
    builder
        .build()
        .map(Some)
        .map_err(|error| format!("bad ignore patterns: {error}"))
}

/// Walk `root` (which must be canonical) under `rules`: the content of a workspace. With
/// `include_ignored` only `.git` and the excluded directories are left out (used to copy build
/// caches into a disposable workspace on request). Directories are reported by
/// [`walk_tree`] only.
pub fn walk(root: &Path, rules: &Rules) -> Result<Walk, String> {
    walk_inner(root, rules, false, false)
}

/// Like [`walk`] but also reports directories, and optionally ignores nothing except `.git`.
pub fn walk_tree(root: &Path, rules: &Rules, include_ignored: bool) -> Result<Walk, String> {
    walk_inner(root, rules, include_ignored, true)
}

fn walk_inner(
    root: &Path,
    rules: &Rules,
    include_ignored: bool,
    dirs: bool,
) -> Result<Walk, String> {
    let extra = if include_ignored {
        None
    } else {
        extra_matcher(root, rules)?.map(Arc::new)
    };
    let default_ignores = rules.default_ignores && !include_ignored;
    let exclude: Arc<Vec<PathBuf>> = Arc::new(rules.exclude_dirs.clone());
    let mut builder = WalkBuilder::new(root);
    builder
        .standard_filters(false)
        .follow_links(false)
        .git_ignore(rules.gitignore && !include_ignored)
        .require_git(false);
    let filter_root = root.to_path_buf();
    builder.filter_entry(move |entry| {
        if entry.depth() == 0 {
            return true;
        }
        let name = entry.file_name();
        if name.eq_ignore_ascii_case(".git") {
            return false;
        }
        let is_dir = entry.file_type().is_some_and(|kind| kind.is_dir());
        if is_dir {
            if default_ignores && DEFAULT_IGNORES.iter().any(|ignored| name == *ignored) {
                return false;
            }
            if exclude.iter().any(|dir| entry.path() == dir) {
                return false;
            }
        }
        if name.to_string_lossy().starts_with(TEMP_PREFIX) {
            return false;
        }
        if let Some(extra) = &extra {
            if let Ok(relative) = entry.path().strip_prefix(&filter_root) {
                if extra
                    .matched_path_or_any_parents(relative, is_dir)
                    .is_ignore()
                {
                    return false;
                }
            }
        }
        true
    });
    let mut walk = Walk::default();
    for item in builder.build() {
        let entry = item.map_err(|error| format!("cannot walk the workspace: {error}"))?;
        if entry.depth() == 0 {
            continue;
        }
        let Some(kind) = entry.file_type() else {
            continue;
        };
        let relative = entry
            .path()
            .strip_prefix(root)
            .map_err(|_| "the walk left the root".to_owned())?;
        let kind = if kind.is_symlink() {
            Some(EntryKind::Link)
        } else if kind.is_file() {
            Some(EntryKind::File)
        } else if kind.is_dir() {
            Some(EntryKind::Dir)
        } else {
            None
        };
        let path = relative
            .to_str()
            .map(|text| text.replace(std::path::MAIN_SEPARATOR, "/"));
        match (path, kind) {
            (Some(path), Some(kind)) if representable(&path) => {
                if kind == EntryKind::Dir && !dirs {
                    continue;
                }
                walk.entries.push(Entry {
                    path,
                    kind,
                    full: entry.path().to_path_buf(),
                });
            }
            (path, kind) => {
                if kind == Some(EntryKind::Dir) && !dirs && path.is_some() {
                    // A directory with a name that is fine but for trailing white space:
                    // what it holds is reported on its own.
                    continue;
                }
                walk.skipped.push(Skipped {
                    path: path.unwrap_or_else(|| relative.to_string_lossy().into_owned()),
                    full: entry.path().to_path_buf(),
                    kind,
                });
            }
        }
    }
    if !rules.keep.is_empty() {
        let known: HashSet<String> = walk
            .entries
            .iter()
            .map(|entry| entry.path.clone())
            .collect();
        for path in &rules.keep {
            if known.contains(path)
                || !representable(path)
                || crate::path::in_git_dir(path)
                || path.split('/').any(|part| part.starts_with(TEMP_PREFIX))
            {
                continue;
            }
            let full = root.join(path);
            if rules
                .exclude_dirs
                .iter()
                .any(|dir| dir.starts_with(root) && full.starts_with(dir))
            {
                continue;
            }
            // Only through real directories: a kept path never leads through a link.
            if let Some((parent, _)) = path.rsplit_once('/') {
                let real = crate::path::resolve(root, parent, crate::path::Access::Read);
                if real.ok() != Some(root.join(parent)) {
                    continue;
                }
            }
            let kind = match std::fs::symlink_metadata(&full) {
                Ok(meta) if meta.file_type().is_symlink() => EntryKind::Link,
                Ok(meta) if meta.is_file() => EntryKind::File,
                _ => continue,
            };
            walk.entries.push(Entry {
                path: path.clone(),
                kind,
                full,
            });
        }
    }
    walk.entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(walk)
}
