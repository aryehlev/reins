//! Check profiles: named commands whose outcome becomes evidence (`check` tool).
//!
//! Profiles are detected from marker files of the workspace (ignore rules applied) in the root
//! and in directories up to two levels below it; a marker below a directory that already has
//! the same ecosystem's marker is part of that project and adds nothing:
//!
//! | Marker | Profiles |
//! |---|---|
//! | `Cargo.toml` | `cargo.build` (`cargo build --all-targets`), `cargo.test` (`cargo test`), `cargo.clippy` (`cargo clippy --all-targets -- -D warnings`), `cargo.fmt` (`cargo fmt --check`) |
//! | `go.mod` | `go.build` (`go build ./...`), `go.test` (`go test ./...`), `go.vet` (`go vet ./...`), `go.fmt` (`gofmt -l .`, passes when it lists nothing) |
//! | `pyproject.toml`, `setup.cfg`, `setup.py`, `pytest.ini`, `tox.ini`, `requirements.txt` | `python.test` (`python3 -m pytest -q`) |
//! | `package.json` | `npm.test` (`npm test`); with `tsconfig.json` beside it also `npm.typecheck` (`npx --no-install tsc --noEmit`) |
//!
//! **Names**: `<ecosystem>.<kind>` for the root, `<dir>.<ecosystem>.<kind>` for a directory
//! below it (so `services/api/go.mod` gives `services.api.go.test`). The directory is written
//! so that no two directories get the same name: its components are joined by `.`, ASCII
//! letters, digits and `-` stay as they are (except a leading `-`), `_` is written `__`, and
//! every other byte is written `_` and two lowercase hexadecimal digits (`my_pkg` gives
//! `my__pkg`, `a.b` gives `a_2eb`, `.services` gives `_2eservices`). A name longer than a
//! protocol name may be (128 characters) is not offered. Evidence carries the profile's name,
//! so `verify.require` names it.
//!
//! Explicit profiles ([`CheckProfile`], for example from configuration) are added to the
//! detected ones and replace a detected profile of the same name. Several profiles can run in
//! one run, one `check` call each.

use std::collections::{BTreeMap, BTreeSet};

use reins_protocol::ident::Name;
use reins_protocol::ErrorObject;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error;

/// Where the `check` tool detects profiles from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Detection {
    /// No detection: explicit profiles only.
    Off,
    /// The marker files of the workspace's base revision (the default): a project a model
    /// creates or moves during the run adds no check and cannot take the name of one, so the
    /// names `verify.require` lists keep meaning what the host configured them to mean.
    #[default]
    Base,
    /// The marker files of the current content (projects created during the run get checks
    /// too).
    Current,
}

/// When a check passes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PassRule {
    /// Exit code 0 within the timeout.
    #[default]
    ExitZero,
    /// Exit code 0 and nothing on standard output (`gofmt -l`).
    ExitZeroAndEmptyStdout,
}

/// Which test-count parser reads the output.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Counts {
    /// No counts.
    #[default]
    None,
    /// `cargo test` result lines.
    Cargo,
    /// Python `unittest` (`Ran N tests`, `FAILED (failures=..)`).
    Unittest,
    /// `pytest` summary line.
    Pytest,
    /// `go test` package lines.
    Go,
}

/// A named check.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckProfile {
    /// The name (a protocol name: `[A-Za-z0-9_][A-Za-z0-9_.-]*`, at most 128 characters).
    pub name: String,
    /// Program and arguments.
    pub argv: Vec<String>,
    /// Workspace-relative directory to run in; empty for the root.
    #[serde(default)]
    pub cwd: String,
    /// When it passes.
    #[serde(default)]
    pub pass: PassRule,
    /// Which counts to parse from the output.
    #[serde(default)]
    pub counts: Counts,
    /// Timeout in milliseconds (default: the tool's).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// Literal variables for the command (never credentials; such names are refused).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}

impl CheckProfile {
    /// A profile running `argv` in the workspace root, passing on exit code 0.
    pub fn new(name: &str, argv: &[&str]) -> Self {
        Self {
            name: name.to_owned(),
            argv: argv.iter().map(|arg| (*arg).to_owned()).collect(),
            cwd: String::new(),
            pass: PassRule::ExitZero,
            counts: Counts::None,
            timeout_ms: None,
            env: BTreeMap::new(),
        }
    }

    /// Run in a workspace-relative directory.
    #[must_use]
    pub fn cwd(mut self, cwd: &str) -> Self {
        self.cwd = cwd.to_owned();
        self
    }

    /// Parse counts with `counts`.
    #[must_use]
    pub fn counts(mut self, counts: Counts) -> Self {
        self.counts = counts;
        self
    }

    /// Pass by `pass`.
    #[must_use]
    pub fn pass(mut self, pass: PassRule) -> Self {
        self.pass = pass;
        self
    }

    /// Set the timeout.
    #[must_use]
    pub fn timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = Some(timeout_ms);
        self
    }

    /// Add a literal variable.
    #[must_use]
    pub fn env(mut self, name: &str, value: &str) -> Self {
        self.env.insert(name.to_owned(), value.to_owned());
        self
    }

    /// `validation_failed` (stage `config`) unless the profile is usable.
    pub fn validate(&self) -> Result<(), ErrorObject> {
        if !Name::is_valid(&self.name) {
            return Err(error::config(format!(
                "the check name {:?} is not a valid name",
                self.name
            )));
        }
        if self.argv.is_empty() || self.argv[0].is_empty() {
            return Err(error::config(format!(
                "the check {} has no program",
                self.name
            )));
        }
        if !self.cwd.is_empty() {
            crate::path::normalize(&self.cwd).map_err(|reason| {
                error::config(format!("the directory of the check {} {reason}", self.name))
            })?;
        }
        for name in self.env.keys() {
            if crate::exec::looks_like_credential(name) {
                return Err(error::config(format!(
                    "the check {} sets {name}, which looks like a credential",
                    self.name
                )));
            }
        }
        Ok(())
    }
}

const PYTHON_MARKERS: [&str; 6] = [
    "pyproject.toml",
    "setup.cfg",
    "setup.py",
    "pytest.ini",
    "tox.ini",
    "requirements.txt",
];

fn ecosystem(file: &str) -> Option<&'static str> {
    match file {
        "Cargo.toml" => Some("cargo"),
        "go.mod" => Some("go"),
        "package.json" => Some("npm"),
        _ if PYTHON_MARKERS.contains(&file) => Some("python"),
        _ => None,
    }
}

/// The name prefix of a directory (see the module documentation): reversible, so two
/// directories never share it, and always a valid start of a protocol name.
pub fn prefix(dir: &str) -> String {
    let mut out = String::with_capacity(dir.len());
    for (index, part) in dir.split('/').enumerate() {
        if index > 0 {
            out.push('.');
        }
        for (position, byte) in part.bytes().enumerate() {
            match byte {
                b'_' => out.push_str("__"),
                b'-' if index == 0 && position == 0 => out.push_str("_2d"),
                byte if byte.is_ascii_alphanumeric() || byte == b'-' => out.push(char::from(byte)),
                byte => out.push_str(&format!("_{byte:02x}")),
            }
        }
    }
    out
}

fn profiles_for(eco: &str, dir: &str, files: &BTreeSet<&str>) -> Vec<CheckProfile> {
    let at = |name: &str| {
        if dir.is_empty() {
            name.to_owned()
        } else {
            format!("{}.{name}", prefix(dir))
        }
    };
    let make =
        |kind: &str, argv: &[&str]| CheckProfile::new(&at(&format!("{eco}.{kind}")), argv).cwd(dir);
    match eco {
        "cargo" => vec![
            make("build", &["cargo", "build", "--all-targets"]).env("CARGO_TERM_COLOR", "never"),
            make("test", &["cargo", "test"])
                .env("CARGO_TERM_COLOR", "never")
                .counts(Counts::Cargo),
            make(
                "clippy",
                &["cargo", "clippy", "--all-targets", "--", "-D", "warnings"],
            )
            .env("CARGO_TERM_COLOR", "never"),
            make("fmt", &["cargo", "fmt", "--check"]),
        ],
        "go" => vec![
            make("build", &["go", "build", "./..."]),
            make("test", &["go", "test", "./..."]).counts(Counts::Go),
            make("vet", &["go", "vet", "./..."]),
            make("fmt", &["gofmt", "-l", "."]).pass(PassRule::ExitZeroAndEmptyStdout),
        ],
        "python" => vec![make("test", &["python3", "-m", "pytest", "-q"])
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .counts(Counts::Pytest)],
        "npm" => {
            let mut profiles = vec![make("test", &["npm", "test"]).env("CI", "true")];
            let tsconfig = if dir.is_empty() {
                "tsconfig.json".to_owned()
            } else {
                format!("{dir}/tsconfig.json")
            };
            if files.contains(tsconfig.as_str()) {
                profiles.push(make(
                    "typecheck",
                    &["npx", "--no-install", "tsc", "--noEmit"],
                ));
            }
            profiles
        }
        _ => Vec::new(),
    }
}

/// The profiles detected from a workspace's file list (see the module documentation).
pub fn detect(files: &[String]) -> Vec<CheckProfile> {
    let set: BTreeSet<&str> = files.iter().map(String::as_str).collect();
    // (directory, ecosystem), shallowest first.
    let mut projects: Vec<(String, &'static str)> = Vec::new();
    for file in files {
        let (dir, name) = match file.rsplit_once('/') {
            Some((dir, name)) => (dir, name),
            None => ("", file.as_str()),
        };
        if !dir.is_empty() && dir.split('/').count() > 2 {
            continue;
        }
        if let Some(eco) = ecosystem(name) {
            if !projects.iter().any(|(known, e)| *known == dir && *e == eco) {
                projects.push((dir.to_owned(), eco));
            }
        }
    }
    projects.sort_by_key(|(dir, _)| {
        (
            dir.split('/').filter(|part| !part.is_empty()).count(),
            dir.clone(),
        )
    });
    let mut kept: Vec<(String, &'static str)> = Vec::new();
    for (dir, eco) in projects {
        let nested = kept.iter().any(|(parent, e)| {
            *e == eco && (parent.is_empty() || dir.starts_with(&format!("{parent}/")))
        });
        if !nested {
            kept.push((dir, eco));
        }
    }
    let mut profiles = Vec::new();
    let mut names = BTreeSet::new();
    for (dir, eco) in kept {
        for profile in profiles_for(eco, &dir, &set) {
            if Name::is_valid(&profile.name) && names.insert(profile.name.clone()) {
                profiles.push(profile);
            }
        }
    }
    profiles.sort_by(|a, b| a.name.cmp(&b.name));
    profiles
}

fn number(text: &str) -> u64 {
    text.parse().unwrap_or(0)
}

/// Counts parsed from a check's output, when the parser recognizes it.
pub fn parse_counts(counts: Counts, stdout: &str, stderr: &str) -> Option<Value> {
    match counts {
        Counts::None => None,
        Counts::Cargo => {
            let pattern =
                regex::Regex::new(r"test result: \w+\. (\d+) passed; (\d+) failed; (\d+) ignored")
                    .ok()?;
            let mut totals = [0u64; 3];
            let mut seen = false;
            for found in pattern.captures_iter(stdout) {
                seen = true;
                for (index, total) in totals.iter_mut().enumerate() {
                    *total += number(&found[index + 1]);
                }
            }
            seen.then(|| json!({"passed": totals[0], "failed": totals[1], "ignored": totals[2]}))
        }
        Counts::Unittest => {
            let text = format!("{stderr}\n{stdout}");
            let ran = regex::Regex::new(r"(?m)^Ran (\d+) tests? in").ok()?;
            let tests = number(&ran.captures_iter(&text).last()?[1]);
            let detail = regex::Regex::new(r"(?m)^(?:OK|FAILED)(?: \(([^)]*)\))?\s*$").ok()?;
            let mut counts = BTreeMap::from([
                ("failures", 0u64),
                ("errors", 0),
                ("skipped", 0),
                // Written with a space, unlike the reported members.
                ("expected failures", 0),
                ("unexpected successes", 0),
            ]);
            if let Some(found) = detail.captures_iter(&text).last() {
                if let Some(inner) = found.get(1) {
                    for part in inner.as_str().split(',') {
                        if let Some((key, value)) = part.trim().split_once('=') {
                            if let Some(slot) = counts.get_mut(key) {
                                *slot = number(value);
                            }
                        }
                    }
                }
            }
            // An unexpected success fails the run, so it is a failed test.
            let failed = counts["failures"] + counts["errors"] + counts["unexpected successes"];
            let expected = counts["expected failures"];
            let passed = tests.saturating_sub(failed + counts["skipped"] + expected);
            let mut reported = json!({
                "tests": tests,
                "passed": passed,
                "failed": failed,
                "errors": counts["errors"],
                "skipped": counts["skipped"],
            });
            if expected > 0 {
                reported["expected_failures"] = json!(expected);
            }
            Some(reported)
        }
        Counts::Pytest => {
            let item = regex::Regex::new(
                r"(\d+) (passed|failed|errors?|skipped|xfailed|xpassed|deselected|warnings?)",
            )
            .ok()?;
            let line = format!("{stdout}\n{stderr}")
                .lines()
                .rev()
                .find(|line| item.is_match(line) && line.contains(" in "))?
                .to_owned();
            let mut counts = serde_json::Map::new();
            for found in item.captures_iter(&line) {
                let key = match &found[2] {
                    "error" | "errors" => "errors",
                    "warning" | "warnings" => "warnings",
                    other => other,
                };
                counts.insert(key.to_owned(), json!(number(&found[1])));
            }
            Some(Value::Object(counts))
        }
        Counts::Go => {
            let mut passed = 0u64;
            let mut failed = 0u64;
            let mut tests_failed = 0u64;
            for line in stdout.lines() {
                if line.starts_with("ok  \t") || line.starts_with("ok \t") {
                    passed += 1;
                } else if line.starts_with("FAIL\t") {
                    failed += 1;
                } else if line.trim_start().starts_with("--- FAIL:") {
                    tests_failed += 1;
                }
            }
            (passed + failed + tests_failed > 0).then(|| {
                json!({
                    "packages_passed": passed,
                    "packages_failed": failed,
                    "tests_failed": tests_failed,
                })
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(files: &[&str]) -> Vec<String> {
        let files: Vec<String> = files.iter().map(|file| (*file).to_owned()).collect();
        detect(&files)
            .into_iter()
            .map(|profile| profile.name)
            .collect()
    }

    #[test]
    fn profiles_are_detected_by_directory() {
        assert_eq!(
            names(&["Cargo.toml", "crates/a/Cargo.toml", "src/lib.rs"]),
            vec!["cargo.build", "cargo.clippy", "cargo.fmt", "cargo.test"]
        );
        assert_eq!(
            names(&[
                "services/api/go.mod",
                "web/package.json",
                "web/tsconfig.json",
                "tools/pyproject.toml",
                "tools/requirements.txt",
                "deep/a/b/Cargo.toml",
                "README.md",
            ]),
            vec![
                "services.api.go.build",
                "services.api.go.fmt",
                "services.api.go.test",
                "services.api.go.vet",
                "tools.python.test",
                "web.npm.test",
                "web.npm.typecheck",
            ]
        );
        let profiles = detect(&["services/api/go.mod".to_owned()]);
        let fmt = profiles
            .iter()
            .find(|p| p.name == "services.api.go.fmt")
            .unwrap();
        assert_eq!(fmt.cwd, "services/api");
        assert_eq!(fmt.pass, PassRule::ExitZeroAndEmptyStdout);
        assert_eq!(
            names(&["dir with space/package.json"]),
            vec!["dir_20with_20space.npm.test"]
        );
        assert!(names(&["README.md"]).is_empty());
    }

    /// Review finding: `a/b`, `a.b`, `.a/b`, `a_b` and `a b` used to share a name, and the
    /// first directory in sort order (a dot-prefixed one a model can create) won.
    #[test]
    fn directories_never_share_a_name() {
        let dirs = [
            "a/b",
            "a.b",
            ".a/b",
            "a_b",
            "a b",
            "a-b",
            "-a/b",
            "_a/b",
            "a__b",
            "a_2eb",
            "a/b_",
            "services/api",
            ".services/api",
            "services.api",
            "my_pkg",
            "my__pkg",
        ];
        let mut seen = BTreeMap::new();
        for dir in dirs {
            let name = prefix(dir);
            assert!(
                Name::is_valid(&format!("{name}.go.test")),
                "{dir:?} -> {name}"
            );
            if let Some(other) = seen.insert(name.clone(), dir) {
                panic!("{dir:?} and {other:?} both give {name}");
            }
        }
        assert_eq!(prefix("services/api"), "services.api");
        assert_eq!(prefix("my_pkg"), "my__pkg");
        assert_eq!(prefix(".services/api"), "_2eservices.api");
        let files: Vec<String> = [
            "services/api/go.mod",
            ".services/api/go.mod",
            "a/b/Cargo.toml",
            "a.b/Cargo.toml",
        ]
        .iter()
        .map(|file| (*file).to_owned())
        .collect();
        let profiles = detect(&files);
        let cwd = |name: &str| {
            profiles
                .iter()
                .find(|profile| profile.name == name)
                .map(|profile| profile.cwd.clone())
        };
        assert_eq!(cwd("services.api.go.test").as_deref(), Some("services/api"));
        assert_eq!(
            cwd("_2eservices.api.go.test").as_deref(),
            Some(".services/api")
        );
        assert_eq!(cwd("a.b.cargo.test").as_deref(), Some("a/b"));
        assert_eq!(cwd("a_2eb.cargo.test").as_deref(), Some("a.b"));
    }

    #[test]
    fn counts_are_parsed() {
        let cargo = "test result: ok. 3 passed; 0 failed; 1 ignored; 0 measured\n\ntest result: FAILED. 2 passed; 1 failed; 0 ignored;";
        assert_eq!(
            parse_counts(Counts::Cargo, cargo, ""),
            Some(json!({"passed": 5, "failed": 1, "ignored": 1}))
        );
        let unittest = "..F\n======\nFAIL: test_x\n----------------------------------------------------------------------\nRan 3 tests in 0.001s\n\nFAILED (failures=1)\n";
        assert_eq!(
            parse_counts(Counts::Unittest, "", unittest),
            Some(json!({"tests": 3, "passed": 2, "failed": 1, "errors": 0, "skipped": 0}))
        );
        let ok = "...\n----------------------------------------------------------------------\nRan 3 tests in 0.000s\n\nOK (skipped=1)\n";
        assert_eq!(
            parse_counts(Counts::Unittest, "", ok),
            Some(json!({"tests": 3, "passed": 2, "failed": 0, "errors": 0, "skipped": 1}))
        );
        let every = "Ran 6 tests in 0.001s\n\nFAILED (failures=1, errors=1, skipped=1, expected failures=1, unexpected successes=1)\n";
        assert_eq!(
            parse_counts(Counts::Unittest, "", every),
            Some(json!({
                "tests": 6, "passed": 1, "failed": 3, "errors": 1, "skipped": 1,
                "expected_failures": 1
            }))
        );
        assert_eq!(
            parse_counts(
                Counts::Pytest,
                "....\n2 failed, 10 passed, 1 warning in 0.52s\n",
                ""
            ),
            Some(json!({"failed": 2, "passed": 10, "warnings": 1}))
        );
        assert_eq!(
            parse_counts(
                Counts::Go,
                "ok  \texample.com/a\t0.01s\n--- FAIL: TestX (0.00s)\nFAIL\texample.com/b\t0.02s\n",
                ""
            ),
            Some(json!({"packages_passed": 1, "packages_failed": 1, "tests_failed": 1}))
        );
        assert_eq!(parse_counts(Counts::Cargo, "nothing", ""), None);
    }

    #[test]
    fn profiles_are_validated() {
        assert!(CheckProfile::new("unit", &["python3", "-m", "unittest"])
            .validate()
            .is_ok());
        assert!(CheckProfile::new("a:b", &["x"]).validate().is_err());
        assert!(CheckProfile::new("x", &[]).validate().is_err());
        assert!(CheckProfile::new("x", &["x"])
            .cwd("../up")
            .validate()
            .is_err());
        assert!(CheckProfile::new("x", &["x"])
            .env("NPM_TOKEN", "t")
            .validate()
            .is_err());
        let parsed: CheckProfile = serde_json::from_value(json!({
            "name": "unit", "argv": ["python3", "-m", "unittest"], "counts": "unittest"
        }))
        .unwrap();
        assert_eq!(parsed.counts, Counts::Unittest);
    }
}
