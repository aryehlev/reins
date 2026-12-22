//! `README.md` and `docs/reference/tools.md` say what the crate does: the second example of the
//! README is `examples/patch_gate.rs`, which runs here; the tables of tools match the tools; the
//! JSON is read by the real types; the sample diff is a verified diff. The other Rust examples of
//! the README run as documentation tests (`src/lib.rs`).

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use reins_tools::{CheckTool, ExecRule, Executor, Toolbox, VerifiedDiff, WorkspaceOptions};
use serde_json::Value;

#[allow(dead_code)]
#[path = "../examples/patch_gate.rs"]
mod patch_gate;

const README: &str = include_str!("../README.md");

/// The reference page, or `None` in a published package, which does not hold it.
fn reference() -> Option<String> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/reference/tools.md");
    fs::read_to_string(path).ok()
}

/// The code blocks of `page` in `language`.
fn blocks(page: &str, language: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut lines = page.lines();
    while let Some(line) = lines.next() {
        let Some(info) = line.strip_prefix("```") else {
            continue;
        };
        let code: Vec<&str> = lines.by_ref().take_while(|line| *line != "```").collect();
        if info.split(',').next() == Some(language) {
            found.push(code.join("\n") + "\n");
        }
    }
    found
}

/// Every tool with its effects, as `Toolbox` builds them.
fn tools() -> BTreeMap<String, String> {
    Toolbox::new(Arc::new(Executor::new()))
        .exec_rules(vec![ExecRule::exact(&["true"])])
        .tools()
        .iter()
        .map(|tool| {
            let spec = tool.spec();
            let effects: Vec<_> = spec
                .effects
                .iter()
                .map(|effect| format!("`{}`", effect.as_str()))
                .collect();
            (spec.name.to_string(), effects.join(", "))
        })
        .collect()
}

/// The table under the heading `title`: its rows, each with its cells.
fn table(page: &str, title: &str) -> Vec<Vec<String>> {
    let section = page.split_once(&format!("\n{title}\n")).unwrap().1;
    section
        .lines()
        .skip_while(|line| !line.starts_with('|'))
        .take_while(|line| line.starts_with('|'))
        .skip(2)
        .map(|line| {
            let cells = line.trim_matches('|').split('|');
            cells.map(|cell| cell.trim().to_owned()).collect()
        })
        .collect()
}

#[test]
fn the_readme_shows_the_example() {
    let example = include_str!("../examples/patch_gate.rs");
    let code = example.split_once("\n\n").unwrap().1;
    assert!(
        blocks(README, "rust").iter().any(|block| block == code),
        "README.md does not show the code of examples/patch_gate.rs"
    );
}

#[tokio::test]
async fn a_patch_reaches_the_project_only_when_its_tests_pass() {
    let dir = tempfile::tempdir().unwrap();
    let (project, state) = (dir.path().join("calc"), dir.path().join("state"));
    let library = |operator: &str| {
        format!(
            "pub fn add(a: i32, b: i32) -> i32 {{\n    a {operator} b\n}}\n\n\
             #[test]\nfn adds() {{\n    assert_eq!(add(2, 3), 5);\n}}\n"
        )
    };
    let patch = |operator: &str| {
        format!(
            "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,3 +1,3 @@\n \
             pub fn add(a: i32, b: i32) -> i32 {{\n-    a - b\n+    a {operator} b\n }}\n"
        )
    };
    fs::create_dir_all(project.join("src")).unwrap();
    let manifest = "[package]\nname = \"calc\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
    fs::write(project.join("Cargo.toml"), manifest).unwrap();
    fs::write(project.join(".gitignore"), "/target\nCargo.lock\n").unwrap();
    fs::write(project.join("src/lib.rs"), library("-")).unwrap();
    let now = || fs::read_to_string(project.join("src/lib.rs")).unwrap();

    let applied = patch_gate::apply_if_tests_pass(&project, &patch("*"), &state).await;
    assert!(!applied.unwrap());
    assert_eq!(now(), library("-"));

    let applied = patch_gate::apply_if_tests_pass(&project, &patch("+"), &state).await;
    assert!(applied.unwrap());
    assert_eq!(now(), library("+"));

    let copies = fs::read_dir(state.join("runs")).unwrap().count();
    assert_eq!(copies, 0, "the copies are still there");
}

#[test]
fn the_tables_name_every_tool_with_its_effects() {
    let mut listed = BTreeMap::new();
    for row in table(README, "## Tools") {
        // `workspace.read`, `.list`: the names after the first one share its beginning.
        let names: Vec<&str> = row[0]
            .split(", ")
            .map(|name| name.trim_matches('`'))
            .collect();
        let group = names[0].split_once('.').map_or("", |(group, _)| group);
        for name in &names {
            let name = match name.strip_prefix('.') {
                Some(_) => format!("{group}{name}"),
                None => (*name).to_owned(),
            };
            listed.insert(name, row[2].clone());
        }
    }
    assert_eq!(listed, tools());

    let Some(reference) = reference() else { return };
    let rows = table(&reference, "## Tools");
    let listed: BTreeMap<String, String> = rows
        .iter()
        .map(|row| (row[0].trim_matches('`').to_owned(), row[1].clone()))
        .collect();
    assert_eq!(listed, tools());
}

#[test]
fn the_reference_states_repeats_isolation_and_arguments() {
    let Some(reference) = reference() else { return };
    let toolbox =
        Toolbox::new(Arc::new(Executor::new())).exec_rules(vec![ExecRule::exact(&["true"])]);
    let rows = table(&reference, "## Tools");
    let arguments = table(&reference, "### Arguments and results");
    for tool in toolbox.tools() {
        let spec = tool.spec();
        let name = format!("`{}`", spec.name);
        let row = rows.iter().find(|row| row[0] == name).unwrap();
        assert_eq!(row[2].starts_with("yes"), spec.idempotent, "{name}");
        let isolation = spec.isolation.map_or("none", |level| level.as_str());
        assert_eq!(row[3], format!("`{isolation}`"), "{name}");

        let row = arguments
            .iter()
            .find(|row| row[0].split(", ").any(|listed| listed == name))
            .unwrap();
        let mut listed: Vec<&str> = row[1].split('`').skip(1).step_by(2).collect();
        listed.sort_unstable();
        let schema = spec.input_schema.as_value();
        let mut known: Vec<&str> = match schema["properties"].as_object() {
            Some(properties) => properties.keys().map(String::as_str).collect(),
            None => Vec::new(),
        };
        known.sort_unstable();
        assert_eq!(listed, known, "{name}");
        for required in schema["required"].as_array().into_iter().flatten() {
            let bold = format!("**`{}`**", required.as_str().unwrap());
            assert!(row[1].contains(&bold), "{name}: {bold}");
        }
    }
}

#[test]
fn the_json_of_the_reference_is_accepted() {
    let Some(reference) = reference() else { return };
    let (mut options, mut rules, mut checks) = (0, 0, 0);
    for block in blocks(&reference, "json") {
        let value: Value = serde_json::from_str(&block).unwrap();
        if value.is_array() {
            serde_json::from_value::<Vec<ExecRule>>(value).unwrap();
            rules += 1;
        } else if value.get("profiles").is_some() {
            CheckTool::from_options(Arc::new(Executor::new()), &value).unwrap();
            checks += 1;
        } else {
            WorkspaceOptions::default()
                .merged(value.as_object())
                .unwrap();
            options += 1;
        }
    }
    assert_eq!((options, rules, checks), (1, 1, 1));
}

#[test]
fn the_sample_diff_applies() {
    let Some(reference) = reference() else { return };
    let samples = blocks(&reference, "diff");
    assert_eq!(samples.len(), 1);
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("calc.py");
    fs::write(&file, "def add(a, b):\n    return a - b\n").unwrap();
    let diff = VerifiedDiff::parse(&samples[0]).unwrap();
    diff.apply_to(dir.path()).unwrap();
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        "def add(a, b):\n    return a + b\n"
    );
}
