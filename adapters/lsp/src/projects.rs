//! Which projects a workspace has. A server that is not told of one leaves its code out of its
//! answers without a sign.

use std::collections::{BTreeMap, BTreeSet};

use crate::preset::Projects;
use crate::sync::Files;

/// The directory of `path`, empty for the workspace directory.
pub(crate) fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

/// The name of the file `path`.
pub(crate) fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Whether `path` is below the directory `dir`, or is it.
fn within(path: &str, dir: &str) -> bool {
    dir.is_empty()
        || path == dir
        || path
            .strip_prefix(dir)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// The nearest of `dirs` that `path` is in.
pub(crate) fn nearest<'a>(
    dirs: impl IntoIterator<Item = &'a String>,
    path: &str,
) -> Option<&'a String> {
    let around = dirs.into_iter().filter(|dir| within(path, dir));
    around.max_by_key(|dir| dir.len())
}

/// The files that say what the projects are; `texts` of [`directories`] must hold them.
pub(crate) fn descriptions(rule: Projects) -> &'static [&'static str] {
    match rule {
        Projects::Root | Projects::TypeScript => &[],
        Projects::Cargo => &["Cargo.toml"],
        Projects::Go => &["go.work", "go.mod"],
    }
}

/// The directories of the projects in `files`, the outermost first where they are nested.
pub(crate) fn directories(
    rule: Projects,
    files: &Files,
    texts: &BTreeMap<String, String>,
) -> Vec<String> {
    let having = |names: &[&str]| -> Vec<String> {
        let found = files.keys().filter(|path| names.contains(&file_name(path)));
        let mut dirs: Vec<String> = found.map(|path| parent(path).to_owned()).collect();
        dirs.sort_by_key(|dir| (!dir.is_empty(), dir.matches('/').count(), dir.clone()));
        dirs.dedup();
        dirs
    };
    let text = |dir: &str, name: &str| -> &str {
        let path = [dir, name].join(if dir.is_empty() { "" } else { "/" });
        texts.get(&path).map_or("", String::as_str)
    };
    match rule {
        Projects::Root => vec![String::new()],
        Projects::TypeScript => having(&["tsconfig.json", "jsconfig.json"]),
        Projects::Cargo => {
            let mut roots: Vec<String> = Vec::new();
            for dir in having(&["Cargo.toml"]) {
                // A package belongs to the workspace around it, unless that leaves it out or it
                // is a workspace itself.
                let member = nearest(&roots, &dir).is_some_and(|root| {
                    let inner = dir[root.len()..].trim_start_matches('/');
                    let left_out = excluded(text(root, "Cargo.toml"));
                    !left_out.iter().any(|path| within(inner, path))
                });
                if !member || has_workspace(text(&dir, "Cargo.toml")) {
                    roots.push(dir);
                }
            }
            roots
        }
        Projects::Go => {
            let mut roots = having(&["go.work"]);
            let mut modules = Vec::new();
            for dir in having(&["go.mod"]) {
                let used = nearest(&roots, &dir).is_some_and(|root| {
                    let inner = dir[root.len()..].trim_start_matches('/');
                    used_modules(text(root, "go.work")).any(|path| path == inner)
                });
                if !used && !roots.contains(&dir) {
                    modules.push(dir);
                }
            }
            roots.extend(modules);
            roots
        }
    }
}

/// The packages one of `projects` uses by their path although they are in another one, and what
/// they use themselves. A server has their code once for each of the projects, and finds the uses
/// in one of them only.
pub(crate) fn shared(
    rule: Projects,
    projects: &[String],
    texts: &BTreeMap<String, String>,
) -> BTreeSet<String> {
    let mut uses: Vec<(&str, String)> = Vec::new();
    for (path, text) in texts {
        let paths: Vec<&str> = match rule {
            Projects::Root | Projects::TypeScript => break,
            // `a = { path = "../a" }`
            Projects::Cargo => {
                let values = text.split("path").skip(1);
                let values = values.filter_map(|rest| rest.trim_start().strip_prefix('='));
                values
                    .filter_map(|rest| rest.split(['"', '\'']).nth(1))
                    .collect()
            }
            // `replace example.com/a => ../a`
            Projects::Go => {
                let targets = text.split("=>").skip(1);
                let targets = targets.filter_map(|rest| rest.split_whitespace().next());
                targets.filter(|target| target.starts_with('.')).collect()
            }
        };
        let dir = parent(path);
        let targets = paths.iter().filter_map(|path| joined(dir, path));
        uses.extend(targets.map(|target| (dir, target)));
    }
    let mut shared = BTreeSet::new();
    loop {
        let count = shared.len();
        for (from, to) in &uses {
            if shared.contains(*from) || nearest(projects, from) != nearest(projects, to) {
                shared.insert(to.clone());
            }
        }
        if shared.len() == count {
            return shared;
        }
    }
}

/// The path that `path` is, seen from the directory `dir`; `None` outside of the workspace.
fn joined(dir: &str, path: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for part in dir.split('/').chain(path.split(['/', '\\'])) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    Some(parts.join("/"))
}

/// The Go modules below a `go.work` that does not use them. A server leaves them out unless it is
/// told to leave out the `go.work`.
pub(crate) fn unused<'a>(projects: &'a [String], files: &'a Files) -> Vec<&'a String> {
    let having = |name: &'static str| {
        projects.iter().filter(move |dir| {
            let path = [dir, name].join(if dir.is_empty() { "" } else { "/" });
            files.contains_key(&path)
        })
    };
    let works: Vec<&String> = having("go.work").collect();
    let around =
        |dir: &&String| nearest(works.iter().copied(), dir).is_some_and(|work| work != *dir);
    having("go.mod").filter(around).collect()
}

fn has_workspace(manifest: &str) -> bool {
    manifest.lines().any(|line| line.trim() == "[workspace]")
}

/// `workspace.exclude` of a `Cargo.toml`. It is read by hand, for a list of plain strings.
fn excluded(manifest: &str) -> Vec<&str> {
    let lines = manifest.split_once("[workspace]").map(|(_, rest)| rest);
    let table = lines.map(|lines| lines.split("\n[").next().unwrap_or(lines));
    let list = table
        .and_then(|table| table.split("\nexclude").nth(1))
        .and_then(|rest| rest.split_once('['))
        .and_then(|(_, rest)| rest.split_once(']'))
        .map_or("", |(list, _)| list);
    let quoted = list.split(['"', '\'']).skip(1).step_by(2);
    quoted.map(|path| path.trim_matches('/')).collect()
}

/// The directories of the `use` directives of a `go.work`.
fn used_modules(work: &str) -> impl Iterator<Item = String> + '_ {
    let lines = work.lines().filter(|line| !line.contains("=>"));
    let words = lines.flat_map(|line| line.split("//").next().unwrap_or("").split_whitespace());
    let paths = words.map(|word| word.trim_matches(['"', '`', '(', ')']));
    let paths = paths.filter(|word| *word == "." || word.starts_with("./"));
    paths.map(|path| path.trim_start_matches('.').trim_matches('/').to_owned())
}

/// For each project the file that is opened so that the server loads it: the one in `kept` when it
/// is still there, else one the project should have. Sources come before scripts beside them, and
/// `src` before the rest.
pub(crate) fn representatives<'a>(
    files: impl Iterator<Item = &'a String>,
    projects: &[String],
    kept: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut best = BTreeMap::new();
    for path in files {
        let Some(dir) = nearest(projects, path) else {
            continue;
        };
        let inner = path[dir.len()..].trim_start_matches('/');
        let script = path.ends_with("js") || path.ends_with("jsx");
        let depth = inner.matches('/').count();
        let new = kept.get(dir) != Some(path);
        let rank = (new, script, !inner.starts_with("src/"), depth, path);
        let entry = best.entry(dir).or_insert(rank);
        *entry = rank.min(*entry);
    }
    let owned = |(dir, rank): (&String, (_, _, _, _, &String))| (dir.clone(), rank.4.clone());
    best.into_iter().map(owned).collect()
}

#[cfg(test)]
mod tests {
    use reins_tools::objects::{digest_of_hex, Kind};

    use super::*;

    fn found(rule: Projects, tree: &[(&str, &str)]) -> Vec<String> {
        let entry = (Kind::File, digest_of_hex(&"0".repeat(64)));
        let files = tree
            .iter()
            .map(|(path, _)| ((*path).to_owned(), entry.clone()))
            .collect();
        let texts = tree
            .iter()
            .map(|(path, text)| ((*path).to_owned(), (*text).to_owned()))
            .collect();
        directories(rule, &files, &texts)
    }

    #[test]
    fn cargo_packages_belong_to_the_workspace_around_them() {
        let workspace = "[workspace]\nmembers = [\"a\"]\nexclude = [\"old\", 'x/y']\n[package]\n";
        let tree = [
            ("Cargo.toml", workspace),
            ("a/Cargo.toml", "[package]"),
            ("Z/Cargo.toml", "[package]"),
            ("old/one/Cargo.toml", "[package]"),
            ("old/one/two/Cargo.toml", "[package]"),
            ("older/Cargo.toml", "[package]"),
            ("x/y/Cargo.toml", "[package]"),
            ("fuzz/Cargo.toml", "[package]\nname = 'f'\n\n[workspace]\n"),
            ("fuzz/in/Cargo.toml", ""),
        ];
        let roots = found(Projects::Cargo, &tree);
        assert_eq!(roots, ["", "fuzz", "old/one", "x/y"]);
        let tree = [("b/Cargo.toml", ""), ("a/Cargo.toml", ""), ("a.rs", "")];
        assert_eq!(found(Projects::Cargo, &tree), ["a", "b"]);
        assert!(found(Projects::Cargo, &[("a.rs", "")]).is_empty());
    }

    #[test]
    fn go_modules_belong_to_the_workspace_that_uses_them() {
        let work = "go 1.24\nuse (\n\t./a // the first\n\t\"./b/c\"\n)\nreplace x => ./d\n";
        let tree = [
            ("go.work", work),
            ("a/go.mod", ""),
            ("b/c/go.mod", ""),
            ("d/go.mod", ""),
        ];
        assert_eq!(found(Projects::Go, &tree), ["", "d"]);
        let tree = [("go.work", "use ."), ("go.mod", ""), ("a/go.mod", "")];
        assert_eq!(found(Projects::Go, &tree), ["", "a"]);
        assert_eq!(found(Projects::Go, &[("a/go.mod", "")]), ["a"]);

        let paths = [
            "go.work",
            "a/go.mod",
            "d/go.mod",
            "d/in/go.work",
            "d/in/go.mod",
        ];
        let entry = (Kind::File, digest_of_hex(&"0".repeat(64)));
        let files = paths
            .map(|path| (path.to_owned(), entry.clone()))
            .into_iter()
            .collect();
        let projects = ["", "d", "d/in"].map(str::to_owned);
        assert_eq!(unused(&projects, &files), ["d"]);
    }

    #[test]
    fn code_that_another_project_uses_by_its_path_is_known() {
        let of = |rule: Projects, projects: &[&str], tree: &[(&str, &str)]| {
            let projects: Vec<String> = projects.iter().map(|dir| (*dir).to_owned()).collect();
            let owned = |(path, text): &(&str, &str)| ((*path).to_owned(), (*text).to_owned());
            let shared = shared(rule, &projects, &tree.iter().map(owned).collect());
            shared.into_iter().collect::<Vec<_>>()
        };
        let tree = [
            (
                "w/a/Cargo.toml",
                "[lib]\npath = \"src/lib.rs\"\n[dependencies]\nb = {path='../b'}",
            ),
            ("w/c/Cargo.toml", "d = {path='../d'}"),
            (
                "x/Cargo.toml",
                "pathfinder = { version = \"1\", path = \"..\\w/a\" }",
            ),
            (
                "y/Cargo.toml",
                "z = { path = \"../../z\" }\nw = { path = \"src\" }",
            ),
        ];
        let shared = of(Projects::Cargo, &["w", "x", "y"], &tree);
        assert_eq!(shared, ["w/a", "w/a/src/lib.rs", "w/b"]);
        let tree = [
            (
                "a/go.mod",
                "replace (\n\te.org/b => ../b\n\te.org/c v1 => e.org/d v2\n)",
            ),
            ("w/x/go.mod", "replace e.org/y => ../y"),
        ];
        assert_eq!(of(Projects::Go, &["a", "b", "w"], &tree), ["b"]);
    }

    #[test]
    fn a_file_belongs_to_the_nearest_project() {
        let dirs = [String::new(), "a".to_owned(), "a/b".to_owned()];
        assert_eq!(nearest(&dirs, "a/b/x.ts"), Some(&dirs[2]));
        assert_eq!(nearest(&dirs, "ab/x.ts"), Some(&dirs[0]));
        assert_eq!(nearest(&dirs[1..], "ab/x.ts"), None);
    }

    #[test]
    fn the_file_that_loads_a_project_is_one_of_its_sources() {
        let files = [
            "a/eslint.config.js",
            "a/deep/x.ts",
            "a/src/z/y.ts",
            "a/b/x.ts",
            "c.ts",
            "d/x.jsx",
            "d/a.mjs",
        ];
        let files = files.map(str::to_owned);
        let projects = ["a", "a/b", "d", "empty"].map(str::to_owned);
        let of = |kept: &BTreeMap<String, String>| {
            let found = representatives(files.iter(), &projects, kept);
            found.into_values().collect::<Vec<_>>()
        };
        assert_eq!(
            of(&BTreeMap::new()),
            ["a/src/z/y.ts", "a/b/x.ts", "d/a.mjs"]
        );
        let kept = [("a", "a/deep/x.ts"), ("d", "d/gone.ts")];
        let kept = kept.map(|(dir, path)| (dir.to_owned(), path.to_owned()));
        let kept = of(&kept.into_iter().collect());
        assert_eq!(kept, ["a/deep/x.ts", "a/b/x.ts", "d/a.mjs"]);
    }
}
