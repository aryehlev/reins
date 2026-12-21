//! `docs/release-tests.md` names the tests that prove each release test, and
//! `docs/missing-primitives.md` those of each primitive. A name that no longer exists proves nothing,
//! so every one of them is looked up in the sources here.

use std::fs;
use std::path::Path;

/// The pages, and how many names each has at least. They name a test like this: `` `path/to/file::name` ``, or `` `::name` `` for another test
/// of the file named last in the same table row or paragraph. A TypeScript test is named by its title
/// in quotes.
const PAGES: [(&str, usize); 2] = [
    ("docs/release-tests.md", 300),
    ("docs/missing-primitives.md", 100),
];

#[test]
fn every_test_the_pages_name_exists() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut missing = Vec::new();
    for (page, at_least) in PAGES {
        let text = fs::read_to_string(root.join(page)).expect(page);
        let named = named_tests(&text);
        assert!(
            named.len() >= at_least,
            "{page}: only {} names",
            named.len()
        );
        for (line, file, name) in named {
            if !defines(root, &file, &name) {
                missing.push(format!("{page}:{line}: {file}::{name}"));
            }
        }
    }
    assert!(
        missing.is_empty(),
        "these tests do not exist:\n{}",
        missing.join("\n")
    );
}

/// Line, file and test of every name on `page`.
fn named_tests(page: &str) -> Vec<(usize, String, String)> {
    let mut named = Vec::new();
    let mut file = "";
    for (index, line) in page.lines().enumerate() {
        if line.trim().is_empty() || line.starts_with(['|', '#']) {
            file = "";
        }
        // The odd parts between backquotes are code.
        for span in line.split('`').skip(1).step_by(2) {
            match span.split_once("::") {
                Some(("", name)) => named.push((index + 1, file.to_owned(), name.to_owned())),
                Some((path, name)) if path.contains('/') => {
                    file = path;
                    named.push((index + 1, file.to_owned(), name.to_owned()));
                }
                // A path of code (`crate::module`).
                Some(_) => {}
                None if is_test_file(span) => file = span,
                None => {}
            }
        }
    }
    named
}

fn is_test_file(span: &str) -> bool {
    span.contains('/')
        && [".rs", ".go", ".py", ".ts"]
            .iter()
            .any(|end| span.ends_with(end))
}

fn defines(root: &Path, file: &str, name: &str) -> bool {
    let Ok(source) = fs::read_to_string(root.join(file)) else {
        return false;
    };
    // `name[case]` is one case of a parametrized test; `Test/case` a subtest.
    let plain = name.split(['[', '/', '(']).next().unwrap_or(name);
    // `tests::name` is a unit test.
    let plain = plain.rsplit("::").next().unwrap_or(plain);
    match file.rsplit('.').next() {
        Some("rs") => ["(", "<"]
            .iter()
            .any(|after| source.contains(&format!("fn {plain}{after}"))),
        Some("go") => source.contains(&format!("func {plain}(")),
        Some("py") => source.contains(&format!("def {plain}(")),
        Some("ts") => {
            let title = name.trim_matches('"');
            !title.is_empty()
                && ['"', '`', '\'']
                    .iter()
                    .any(|quote| source.contains(&format!("{quote}{title}{quote}")))
        }
        _ => false,
    }
}

#[test]
fn a_name_is_found_only_where_it_is_defined() {
    let page = "| core | `core/tests/a.rs::one` and `::two`, `bindings/go/b_test.go::TestB` | `crate::item` |\n\
                | go | `x/c.test.ts::\"a title\"` (see `x/d.py`), `::test_d[case]` |";
    let names: Vec<String> = named_tests(page)
        .into_iter()
        .map(|(line, file, name)| format!("{line} {file} {name}"))
        .collect();
    assert_eq!(
        names,
        [
            "1 core/tests/a.rs one",
            "1 core/tests/a.rs two",
            "1 bindings/go/b_test.go TestB",
            "2 x/c.test.ts \"a title\"",
            "2 x/d.py test_d[case]",
        ]
    );
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    assert!(defines(
        root,
        "tests/release_page.rs",
        "a_name_is_found_only_where_it_is_defined"
    ));
    assert!(!defines(
        root,
        "tests/release_page.rs",
        "a_name_that_is_not_there"
    ));
    assert!(!defines(root, "tests/no_such_file.rs", "one"));
}
