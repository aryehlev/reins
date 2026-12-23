//! When packages were last installed. They are not content of a workspace, so nothing else shows
//! that they came.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use reins_tools::{Command, Executor};
use serde_json::Value;

use crate::config::Server;
use crate::preset::Projects;
use crate::projects::{file_name, parent};
use crate::session::Session;
use crate::sync::{Files, MAX_PROJECTS};

/// In how many directories with a `package.json` packages are looked for.
const MAX_PACKAGES: usize = 1000;

/// What one installation has: a directory changes when something is added to it.
pub(crate) type Installed = Vec<Option<SystemTime>>;

impl Session {
    pub fn installed(&self, files: &Files, projects: &[String]) -> Installed {
        let root = Path::new(&self.root);
        let traits = self.server.traits;
        let marks: Vec<PathBuf> = if traits.projects == Projects::TypeScript {
            let packages = files.keys().map(|path| (parent(path), file_name(path)));
            let packages = packages.filter(|(_, name)| *name == "package.json");
            let first: BTreeSet<&str> = projects.iter().map(String::as_str).chain([""]).collect();
            let others: BTreeSet<&str> = packages.map(|(dir, _)| dir).collect();
            let others = others.difference(&first).take(MAX_PACKAGES);
            let dirs = first.iter().chain(others).map(|dir| root.join(dir));
            // Packages are looked for in the directories above, too.
            let dirs = dirs.chain(root.ancestors().skip(1).map(Path::to_owned));
            let modules = dirs.map(|dir| dir.join("node_modules"));
            let marks = modules.flat_map(|dir| [dir.join(".package-lock.json"), dir]);
            marks.collect()
        } else if traits.projects == Projects::Python {
            let described = files.keys();
            let described =
                described.filter(|path| traits.project_files.contains(&file_name(path)));
            let dirs = std::iter::once("").chain(described.map(|path| parent(path)));
            let environments = dirs.take(MAX_PROJECTS).map(|dir| root.join(dir));
            let environments = environments.flat_map(|dir| environments_in(&dir));
            let known = self.interpreter.get().into_iter().flatten().cloned();
            let prefixes = environments.chain(known);
            prefixes.flat_map(|prefix| site_packages(&prefix)).collect()
        } else {
            Vec::new()
        };
        let modified = |mark| std::fs::metadata(mark).and_then(|found| found.modified());
        marks.into_iter().map(|mark| modified(mark).ok()).collect()
    }
}

/// The virtual environments of Python that are `dir` or a directory in it.
fn environments_in(dir: &Path) -> Vec<PathBuf> {
    let inner = std::fs::read_dir(dir).into_iter().flatten().flatten();
    let mut dirs: Vec<PathBuf> = inner.map(|entry| entry.path()).collect();
    dirs.push(dir.to_owned());
    dirs.retain(|dir| dir.join("pyvenv.cfg").is_file());
    dirs.sort();
    dirs
}

/// Where the interpreter with the prefix `prefix` has its packages.
fn site_packages(prefix: &Path) -> Vec<PathBuf> {
    let versions = std::fs::read_dir(prefix.join("lib")).into_iter().flatten();
    let versions = versions.flatten().map(|entry| entry.path());
    let mut dirs: Vec<PathBuf> = versions
        .filter(|dir| {
            let name = dir.file_name().unwrap_or_default();
            name.to_string_lossy().starts_with("python3")
        })
        .flat_map(|dir| [dir.join("site-packages"), dir.join("dist-packages")])
        .collect();
    // On Windows.
    dirs.push(prefix.join("Lib/site-packages"));
    dirs.sort();
    dirs
}

/// The prefixes of the Python that the server asks for its packages: of the one its settings name,
/// else of the first on its `PATH`, with where packages for a user or beside the system are.
pub(crate) fn interpreter(server: &Server, root: &str, executor: &Executor) -> Vec<PathBuf> {
    let variable = |name: &str| {
        let given = server.env.get(name).map(OsString::from);
        given.or_else(|| executor.parent_var(name))
    };
    let named = server.settings.pointer("/python/pythonPath");
    let named = named.and_then(Value::as_str).map(PathBuf::from);
    let found = |name: &str| {
        let mut command = Command::new(vec![name.to_owned()], root);
        command.env = server.env.clone();
        executor.find_program(&command).ok()
    };
    let program = named.or_else(|| match cfg!(windows) {
        true => found("python").or_else(|| found("python3")),
        false => found("python3").or_else(|| found("python")),
    });
    let mut prefixes = Vec::new();
    if let Some(program) = program {
        let real = std::fs::canonicalize(&program).ok();
        for program in real.iter().chain([&program]) {
            // It is in the directory `bin` or `Scripts` of the prefix, or in the prefix itself.
            prefixes.extend(program.ancestors().skip(1).take(2).map(Path::to_owned));
        }
    }
    prefixes.extend(variable("VIRTUAL_ENV").map(PathBuf::from));
    prefixes.extend(variable("HOME").map(|home| Path::new(&home).join(".local")));
    if cfg!(unix) {
        prefixes.push("/usr/local".into());
    }
    prefixes
}
