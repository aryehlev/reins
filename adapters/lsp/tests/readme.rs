//! `README.md` and `docs/reference/lsp.md` say what the crate does: the README shows the code of
//! `examples/find_uses.rs`, the tables match the tools and the options, and the JSON is read by
//! the real types. What the example prints is compared in `tests/real.rs`, because it needs
//! `rust-analyzer`.

use std::fs;
use std::path::Path;
use std::sync::Arc;

use reins_lsp::{LanguageServers, Options, MAX_MS, MAX_RUNNING};
use reins_protocol::common::ToolSpec;
use reins_tools::Executor;
use serde_json::{from_value, json, to_value, Value};

const README: &str = include_str!("../README.md");

/// The reference page, or `None` in a published package, which does not hold it.
fn reference() -> Option<String> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/reference/lsp.md");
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

/// The names in backticks in `cells`, sorted.
fn names(cells: &[String]) -> Vec<String> {
    let mut names: Vec<String> = cells
        .iter()
        .flat_map(|cell| cell.split('`').skip(1).step_by(2))
        .map(str::to_owned)
        .collect();
    names.sort();
    names
}

fn specs() -> Vec<ToolSpec> {
    let options = json!({"servers": {"go": {"preset": "gopls"}}});
    let options = from_value(options).unwrap();
    let servers = LanguageServers::new(options, Arc::new(Executor::new())).unwrap();
    servers.tools().iter().map(|tool| tool.spec()).collect()
}

/// The names of the arguments of a tool, sorted.
fn arguments(spec: &ToolSpec) -> Vec<String> {
    let schema = to_value(&spec.input_schema).unwrap();
    let mut names: Vec<String> = schema["properties"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    names.sort();
    names
}

#[test]
fn the_readme_shows_the_example() {
    // The README leaves out `main`, which only starts the function and prints.
    let example = include_str!("../examples/find_uses.rs");
    let code = example.split_once("\n\n").unwrap().1;
    let (code, _) = code.split_once("\n#[tokio::main]\n").unwrap();
    assert_eq!(
        blocks(README, "rust"),
        [code],
        "README.md does not show the code of examples/find_uses.rs"
    );
}

#[test]
fn the_tables_of_tools_match_the_tools() {
    let specs = specs();
    let shown = table(README, "## What the tools answer");
    assert_eq!(shown.len(), specs.len());
    for (row, spec) in shown.iter().zip(&specs) {
        assert_eq!(row[0], format!("`{}`", spec.name));
        // `limit` is not in the table of the README.
        let arguments = arguments(spec);
        let named = names(&row[1..2]);
        assert!(named.iter().all(|name| arguments.contains(name)), "{row:?}");
        let left = arguments.iter().filter(|name| !named.contains(name));
        assert!(left.eq(arguments.iter().filter(|name| *name == "limit")));
    }
    let Some(reference) = reference() else { return };
    let shown = table(&reference, "### Arguments");
    assert_eq!(shown.len(), specs.len());
    for (row, spec) in shown.iter().zip(&specs) {
        assert_eq!(row[0], format!("`{}`", spec.name));
        assert_eq!(names(&row[1..]), arguments(spec));
    }
}

#[test]
fn the_reference_has_every_option_and_every_member_of_an_answer() {
    let Some(reference) = reference() else { return };
    let options = to_value(Options::default()).unwrap();
    let options = options.as_object().unwrap();
    let rows = table(&reference, "### Options");
    assert_eq!(rows.len(), options.len());
    for row in &rows {
        let name = row[0].trim_matches('`');
        let number = |cell: &str| cell.replace(' ', "").parse::<u64>().unwrap();
        let most = match name {
            "servers" => {
                assert_eq!((&*row[1], &options[name]), ("`{}`", &json!({})));
                continue;
            }
            "max_running" => MAX_RUNNING as u64,
            _ => MAX_MS,
        };
        assert_eq!(json!(number(&row[1])), options[name], "{name}");
        let (least, given) = row[2].split_once(" to ").unwrap();
        assert_eq!((number(least), number(given)), (1, most), "{name}");
    }

    let rows = table(&reference, "### Answers");
    let named: Vec<String> = rows.iter().flat_map(|row| names(&row[..1])).collect();
    for spec in specs() {
        let schema = to_value(spec.output_schema.unwrap()).unwrap();
        for (name, member) in schema["properties"].as_object().unwrap() {
            assert!(named.contains(name), "{name} of {}", spec.name);
            let Some(items) = member["items"]["properties"].as_object() else {
                continue;
            };
            let about = rows.iter().find(|row| names(&row[..1]) == [&**name]);
            let about = names(&about.unwrap()[2..]);
            for item in items.keys() {
                assert!(about.contains(item), "{item} of {name}");
            }
        }
    }
}

#[test]
fn every_configuration_in_the_documents_is_read() {
    let mut read = 0;
    for page in [Some(README.to_owned()), reference()].into_iter().flatten() {
        for block in blocks(&page, "json") {
            let mut value: Value = serde_json::from_str(&block).unwrap();
            if value.get("complete").is_some() {
                continue; // an answer
            }
            // The settings of the runtime have the options in `lsp`; some blocks are one server.
            if let Some(options) = value.get_mut("lsp") {
                value = options.take();
            }
            if value.get("servers").is_none() {
                value = json!({"servers": {"one": value}});
            }
            let options: Options =
                from_value(value).unwrap_or_else(|error| panic!("{error}: {block}"));
            options
                .check()
                .unwrap_or_else(|error| panic!("{error}: {block}"));
            read += 1;
        }
    }
    assert!(read >= 4, "only {read}");
}
