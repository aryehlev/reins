//! Tests that need POSIX facilities say so, so that `cargo test` on Windows skips them with a reason
//! instead of failing (docs/release-tests.md, "Platform coverage").
//!
//! The scan reads the test sources of `runtime/tests`, `adapters/*/tests` and `coding/tests` as text.
//! A test needs a gate when its body, or the body of a function of the same test target that it calls,
//! names a POSIX shell (`"sh"`, `"bash"`, `"/bin/sh"`, as in `Command::new("sh")`), the `"python3"`
//! program, or `std::os::unix`. Code under a `#[cfg(...)]` that is false on Windows does not count: it is
//! not compiled there. A gate is one of
//!
//! * `#[cfg(unix)]` (or another `cfg` that is false on Windows) on the test, or `#![cfg(unix)]` on its
//!   file;
//! * `#[cfg_attr(windows, ignore = "<reason>")]` (or another predicate that is true on Windows);
//! * `#[ignore = "<reason>"]`: the test runs on no platform unless asked for.
//!
//! The parser is small: a tokenizer that knows comments and literals, `#[...]` attributes, `cfg`
//! predicates, and the extent of the item or statement an attribute applies to. It runs on any host.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

#[test]
fn adapter_and_coding_tests_that_need_posix_are_gated() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut dirs = vec![root.join("coding/tests")];
    let mut adapters: Vec<PathBuf> = fs::read_dir(root.join("adapters"))
        .expect("the adapters directory")
        .map(|entry| entry.expect("an adapters entry").path().join("tests"))
        .filter(|dir| dir.is_dir())
        .collect();
    adapters.sort();
    dirs.extend(adapters);
    assert_gated(root, &dirs);
}

#[test]
fn runtime_tests_that_need_posix_are_gated() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    assert_gated(root, &[root.join("runtime/tests")]);
}

/// The scanner itself, on a sample: every way of gating is accepted, every way of needing a gate is
/// found, and code gated inside a test or a helper does not count.
#[test]
fn the_scan_finds_exactly_the_ungated_tests_of_a_sample() {
    let sample = r##"
        #![allow(dead_code)]
        use std::process::Command;
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;

        fn python() -> bool { Command::new("python3").status().is_ok() }
        fn shell(script: &str) -> Command { let mut c = Command::new("sh"); c.arg(script); c }
        fn portable() -> u32 { 1 }
        fn gated_inside() {
            #[cfg(unix)]
            { let _ = std::os::unix::fs::symlink("a", "b"); }
        }
        struct Fixture;
        impl Fixture { fn python(&self) -> bool { true } }

        #[test]
        fn direct_shell() { let _ = Command::new("sh"); }
        #[tokio::test(flavor = "multi_thread")]
        async fn through_a_helper() { if !python() { return; } }
        #[test]
        fn through_a_path() { let _ = self::shell("true"); }
        #[test]
        fn modes_in_a_statement() {
            #[cfg(unix)]
            let mode = std::fs::metadata("x").unwrap().permissions().mode();
            let unix = std::os::unix::fs::symlink("a", "b");
        }
        #[test]
        #[cfg_attr(windows, ignore = "python3 fixtures")]
        fn gated_by_ignore() { python(); }
        #[cfg_attr(not(unix), ignore = "a shell")]
        #[test]
        fn gated_by_not_unix() { shell("x"); }
        #[cfg(all(unix, not(target_os = "macos")))]
        #[test]
        fn gated_by_cfg() { shell("x"); }
        #[test]
        #[ignore = "live"]
        fn ignored_everywhere() { python(); }
        #[test]
        #[cfg_attr(windows, ignore)]
        fn ignore_without_a_reason() { python(); }
        #[test]
        #[cfg_attr(any(unix, windows), ignore = "always")]
        fn ignored_by_any() { python(); }
        #[test]
        #[cfg_attr(target_os = "linux", ignore = "not on Windows")]
        fn ignored_on_linux_only() { python(); }
        #[test]
        fn gated_code_only() {
            #[cfg(unix)]
            {
                let _ = Command::new("sh");
            }
            #[cfg(target_os = "linux")]
            let _ = Command::new("python3");
            gated_inside();
            portable();
        }
        #[test]
        fn a_method_of_the_same_name() { let f = Fixture; f.python(); }
        #[test]
        fn a_field_value() { let _ = json!({"ok": python()}); }
        #[test]
        fn through_two_helpers() { let _ = support::start(); }
        mod support { pub fn start() -> Command { super::shell("x") } }
        #[test]
        fn an_associated_function() { let _ = Fixture::python(); }
        #[test]
        fn names_in_comments_and_text() {
            // Command::new("sh") and std::os::unix in a comment
            /* "python3" /* nested */ "sh" */
            let text = "Command::new(\"sh\") std::os::unix python3";
            let raw = r#"" "sh" "#;
            let c = '"';
            let _ = (text, raw, c, 'x', "sh ");
        }
        #[test]
        fn a_match_arm_that_is_gated() {
            match 1 {
                #[cfg(unix)]
                1 => { let _ = Command::new("bash"); }
                _ => {}
            }
        }
        #[test]
        fn an_if_else_that_is_gated() {
            #[cfg(unix)]
            if true { } else { let _ = Command::new("/bin/sh"); }
        }
    "##;
    let mut target = Target::default();
    target.add(Path::new("sample.rs"), sample);
    let found: Vec<String> = target
        .ungated()
        .into_iter()
        .map(|finding| format!("{} {}", finding.name, finding.why))
        .collect();
    assert_eq!(
        found,
        [
            "direct_shell names \"sh\"",
            "through_a_helper calls python, which names \"python3\"",
            "through_a_path calls shell, which names \"sh\"",
            "modes_in_a_statement names std::os::unix",
            "ignore_without_a_reason calls python, which names \"python3\"",
            "ignored_on_linux_only calls python, which names \"python3\"",
            "a_field_value calls python, which names \"python3\"",
            "through_two_helpers calls start, which calls shell, which names \"sh\"",
        ]
    );
}

fn assert_gated(root: &Path, dirs: &[PathBuf]) {
    let mut findings = BTreeSet::new();
    let mut scanned = 0;
    for dir in dirs {
        for top in targets(dir) {
            let target = Target::load(&top);
            scanned += target.files.len();
            for finding in target.ungated() {
                let file = finding.file.strip_prefix(root).unwrap_or(&finding.file);
                findings.insert(format!(
                    "{}:{} {} {}",
                    file.display(),
                    finding.line,
                    finding.name,
                    finding.why
                ));
            }
        }
    }
    assert!(scanned > 0, "no test sources under {dirs:?}");
    assert!(
        findings.is_empty(),
        "these tests need POSIX facilities and run on Windows: add \
         #[cfg_attr(windows, ignore = \"<reason>\")] or #[cfg(unix)] to each, or #![cfg(unix)] to \
         its file\n{}",
        findings.into_iter().collect::<Vec<_>>().join("\n")
    );
}

/// The test targets of a `tests` directory: its `*.rs` files and its `*/main.rs` files.
fn targets(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir).unwrap_or_else(|err| panic!("{}: {err}", dir.display())) {
        let path = entry.expect("a directory entry").path();
        if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        } else if path.join("main.rs").is_file() {
            out.push(path.join("main.rs"));
        }
    }
    out.sort();
    out
}

#[derive(Debug, Clone, PartialEq)]
enum Kind {
    Ident(String),
    /// A string literal's text between its delimiters (escapes are kept as written).
    Str(String),
    Punct(char),
    /// Numbers, characters and lifetimes: nothing the scan looks at.
    Other,
}

#[derive(Debug, Clone)]
struct Token {
    kind: Kind,
    line: usize,
}

impl Token {
    fn is(&self, c: char) -> bool {
        self.kind == Kind::Punct(c)
    }

    fn ident(&self) -> Option<&str> {
        match &self.kind {
            Kind::Ident(name) => Some(name),
            _ => None,
        }
    }
}

fn lex(src: &str) -> Vec<Token> {
    let chars: Vec<char> = src.chars().collect();
    let mut tokens = Vec::new();
    let mut line = 1;
    let mut i = 0;
    let n = chars.len();
    let count = |from: usize, to: usize| {
        chars[from..to.min(n)]
            .iter()
            .filter(|c| **c == '\n')
            .count()
    };
    while i < n {
        let c = chars[i];
        let start = i;
        if c.is_whitespace() {
            i += 1;
        } else if c == '/' && chars.get(i + 1) == Some(&'/') {
            while i < n && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && chars.get(i + 1) == Some(&'*') {
            let mut depth = 0;
            while i < n {
                if chars[i] == '/' && chars.get(i + 1) == Some(&'*') {
                    depth += 1;
                    i += 2;
                } else if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
        } else if c.is_alphabetic() || c == '_' {
            while i < n && (chars[i].is_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            let raw = matches!(word.as_str(), "r" | "br" | "cr");
            let quoted = matches!(word.as_str(), "b" | "c") || raw;
            if raw && i < n && (chars[i] == '"' || chars[i] == '#') {
                let mut hashes = 0;
                while i < n && chars[i] == '#' {
                    hashes += 1;
                    i += 1;
                }
                if i < n && chars[i] == '"' {
                    i += 1;
                    let body = i;
                    loop {
                        if i >= n {
                            break;
                        }
                        if chars[i] == '"'
                            && (0..hashes).all(|k| chars.get(i + 1 + k) == Some(&'#'))
                        {
                            break;
                        }
                        i += 1;
                    }
                    tokens.push(Token {
                        kind: Kind::Str(chars[body..i.min(n)].iter().collect()),
                        line,
                    });
                    i = (i + 1 + hashes).min(n);
                } else {
                    // `r#ident`: a raw identifier.
                    let name = i;
                    while i < n && (chars[i].is_alphanumeric() || chars[i] == '_') {
                        i += 1;
                    }
                    tokens.push(Token {
                        kind: Kind::Ident(chars[name..i].iter().collect()),
                        line,
                    });
                }
            } else if quoted && i < n && chars[i] == '"' {
                i = string(&chars, i, &mut tokens, line);
            } else if word == "b" && i < n && chars[i] == '\'' {
                i = character(&chars, i, &mut tokens, line);
            } else {
                tokens.push(Token {
                    kind: Kind::Ident(word),
                    line,
                });
            }
        } else if c.is_ascii_digit() {
            while i < n && (chars[i].is_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            tokens.push(Token {
                kind: Kind::Other,
                line,
            });
        } else if c == '"' {
            i = string(&chars, i, &mut tokens, line);
        } else if c == '\'' {
            i = character(&chars, i, &mut tokens, line);
        } else {
            tokens.push(Token {
                kind: Kind::Punct(c),
                line,
            });
            i += 1;
        }
        line += count(start, i);
    }
    tokens
}

/// A `"..."` literal starting at `chars[at]`; returns the index after it.
fn string(chars: &[char], at: usize, tokens: &mut Vec<Token>, line: usize) -> usize {
    let mut i = at + 1;
    while i < chars.len() && chars[i] != '"' {
        i += if chars[i] == '\\' { 2 } else { 1 };
    }
    let end = i.min(chars.len());
    tokens.push(Token {
        kind: Kind::Str(chars[at + 1..end].iter().collect()),
        line,
    });
    (i + 1).min(chars.len())
}

/// A character literal or a lifetime starting at `chars[at]` (a quote); returns the index after it.
fn character(chars: &[char], at: usize, tokens: &mut Vec<Token>, line: usize) -> usize {
    let n = chars.len();
    let mut i = at + 1;
    if chars.get(i) == Some(&'\\') {
        i += 2;
        while i < n && chars[i] != '\'' {
            i += 1;
        }
        i += 1;
    } else if chars.get(i + 1) == Some(&'\'') {
        i += 2;
    } else {
        while i < n && (chars[i].is_alphanumeric() || chars[i] == '_') {
            i += 1;
        }
    }
    tokens.push(Token {
        kind: Kind::Other,
        line,
    });
    i.min(n)
}

/// Whether a `cfg` predicate holds when compiling for Windows: `Some(true)`, `Some(false)`, or `None`
/// when it depends on something else (a feature, `test`, ...).
fn on_windows(tokens: &[Token], i: &mut usize) -> Option<bool> {
    let name = tokens
        .get(*i)
        .and_then(Token::ident)
        .unwrap_or("")
        .to_string();
    *i += 1;
    if matches!(name.as_str(), "all" | "any" | "not") && tokens.get(*i).is_some_and(|t| t.is('(')) {
        *i += 1;
        let mut values = Vec::new();
        while *i < tokens.len() && !tokens[*i].is(')') {
            values.push(on_windows(tokens, i));
            if tokens.get(*i).is_some_and(|t| t.is(',')) {
                *i += 1;
            }
        }
        *i += 1;
        return match name.as_str() {
            "not" => values.first().copied().flatten().map(|v| !v),
            "all" if values.contains(&Some(false)) => Some(false),
            "all" if values.iter().all(|v| *v == Some(true)) => Some(true),
            "any" if values.contains(&Some(true)) => Some(true),
            "any" if values.iter().all(|v| *v == Some(false)) => Some(false),
            _ => None,
        };
    }
    if tokens.get(*i).is_some_and(|t| t.is('=')) {
        let value = match tokens.get(*i + 1).map(|t| &t.kind) {
            Some(Kind::Str(value)) => value.clone(),
            _ => String::new(),
        };
        *i += 2;
        return match name.as_str() {
            "target_os" => Some(value == "windows"),
            "target_family" => Some(value == "windows"),
            _ => None,
        };
    }
    match name.as_str() {
        "windows" => Some(true),
        "unix" => Some(false),
        _ => None,
    }
}

/// An attribute `#[...]`: the tokens between the brackets.
fn attribute_path(attr: &[Token]) -> String {
    let mut path = String::new();
    for token in attr {
        match &token.kind {
            Kind::Ident(name) => path.push_str(name),
            Kind::Punct(':') => path.push(':'),
            _ => break,
        }
    }
    path
}

/// Whether an attribute keeps the item it is on from running on Windows.
fn gates(attr: &[Token]) -> bool {
    let path = attribute_path(attr);
    let args = attr.get(1).is_some_and(|t| t.is('('));
    match path.as_str() {
        "cfg" if args => on_windows(attr, &mut 2) == Some(false),
        "cfg_attr" if args => {
            let mut i = 2;
            if on_windows(attr, &mut i) != Some(true) {
                return false;
            }
            // The attributes it applies: an `ignore` with a reason.
            attr[i..].windows(3).any(|w| {
                w[0].ident() == Some("ignore")
                    && w[1].is('=')
                    && matches!(&w[2].kind, Kind::Str(reason) if !reason.trim().is_empty())
            })
        }
        "ignore" => matches!(
            (attr.get(1), attr.get(2)),
            (Some(eq), Some(Token { kind: Kind::Str(reason), .. }))
                if eq.is('=') && !reason.trim().is_empty()
        ),
        _ => false,
    }
}

fn is_test(attr: &[Token]) -> bool {
    let path = attribute_path(attr);
    path == "test" || path.ends_with("::test")
}

/// The index of the token that closes the bracket opened at `open`.
fn closing(tokens: &[Token], open: usize) -> usize {
    let mut depth = 0usize;
    for (i, token) in tokens.iter().enumerate().skip(open) {
        match token.kind {
            Kind::Punct('(' | '[' | '{') => depth += 1,
            Kind::Punct(')' | ']' | '}') => {
                depth -= 1;
                if depth == 0 {
                    return i;
                }
            }
            _ => {}
        }
    }
    tokens.len() - 1
}

/// The last token of the item, statement, field or arm that starts at `start`.
fn extent(tokens: &[Token], start: usize) -> usize {
    let mut i = start;
    while i < tokens.len() && matches!(tokens[i].ident(), Some("pub")) {
        i += 1;
        if tokens.get(i).is_some_and(|t| t.is('(')) {
            i = closing(tokens, i) + 1;
        }
    }
    let first = tokens.get(i).and_then(Token::ident).unwrap_or("");
    let next = tokens.get(i + 1).and_then(Token::ident).unwrap_or("");
    let statement = matches!(first, "let" | "use" | "static" | "type")
        || (first == "const" && !matches!(next, "fn" | "unsafe" | "async"));
    // Items whose header may hold commas outside brackets (`fn f<A, B>()`, `where` clauses).
    let item = matches!(
        first,
        "fn" | "async"
            | "unsafe"
            | "extern"
            | "impl"
            | "struct"
            | "enum"
            | "union"
            | "trait"
            | "mod"
    ) || (first == "const" && !statement);
    let mut i = start;
    while i < tokens.len() {
        match tokens[i].kind {
            Kind::Punct(';') => return i,
            Kind::Punct(',') if !item => return i,
            Kind::Punct(')' | ']' | '}') => return i.saturating_sub(1),
            Kind::Punct('{') if !statement => {
                let close = closing(tokens, i);
                if tokens.get(close + 1).and_then(Token::ident) == Some("else") {
                    i = close + 1;
                    continue;
                }
                return close;
            }
            Kind::Punct('(' | '[' | '{') => i = closing(tokens, i),
            _ => {}
        }
        i += 1;
    }
    tokens.len() - 1
}

struct Function {
    file: PathBuf,
    name: String,
    line: usize,
    /// Not in an `impl` or `trait` block: a helper the tests of the target may call.
    free: bool,
    test: bool,
    gated: bool,
    /// What the body names directly: `"sh"`, `"python3"`, `std::os::unix`, ...
    names: Option<String>,
    /// Functions the body calls by path (`f(...)`, `m::f(...)`, `Self::f(...)`; not `x.f(...)`).
    calls: BTreeSet<String>,
}

#[derive(Default)]
struct Target {
    files: Vec<PathBuf>,
    functions: Vec<Function>,
}

struct Finding {
    file: PathBuf,
    line: usize,
    name: String,
    why: String,
}

impl Target {
    /// A test target and the module files it declares with `mod name;`.
    fn load(top: &Path) -> Target {
        let mut target = Target::default();
        let mut todo = vec![(top.to_path_buf(), true)];
        let mut seen = BTreeSet::new();
        while let Some((file, root)) = todo.pop() {
            if !seen.insert(file.clone()) {
                continue;
            }
            let src =
                fs::read_to_string(&file).unwrap_or_else(|err| panic!("{}: {err}", file.display()));
            let modules = target.add(&file, &src);
            let parent = file.parent().unwrap_or(Path::new("."));
            let base = if root || file.file_name().is_some_and(|name| name == "mod.rs") {
                parent.to_path_buf()
            } else {
                parent.join(file.file_stem().unwrap_or_default())
            };
            for module in modules {
                for candidate in [
                    base.join(format!("{module}.rs")),
                    base.join(&module).join("mod.rs"),
                ] {
                    if candidate.is_file() {
                        todo.push((candidate, false));
                        break;
                    }
                }
            }
        }
        target
    }

    /// Adds a file's functions; returns the modules it declares in other files.
    fn add(&mut self, file: &Path, src: &str) -> Vec<String> {
        self.files.push(file.to_path_buf());
        let tokens = lex(src);
        let mut excluded = vec![false; tokens.len()];
        let mut file_gated = false;
        let mut depth = 0usize;
        let mut i = 0;
        while i < tokens.len() {
            match tokens[i].kind {
                Kind::Punct('{') => depth += 1,
                Kind::Punct('}') => depth = depth.saturating_sub(1),
                Kind::Punct('#') => {
                    let inner = tokens.get(i + 1).is_some_and(|t| t.is('!'));
                    let open = i + 1 + usize::from(inner);
                    if tokens.get(open).is_some_and(|t| t.is('[')) {
                        let close = closing(&tokens, open);
                        let attr = &tokens[open + 1..close];
                        let cfg_false = attribute_path(attr) == "cfg"
                            && attr.get(1).is_some_and(|t| t.is('('))
                            && on_windows(attr, &mut 2) == Some(false);
                        if inner && depth == 0 && cfg_false {
                            file_gated = true;
                        } else if !inner && cfg_false {
                            let mut item = close + 1;
                            while tokens.get(item).is_some_and(|t| t.is('#'))
                                && tokens.get(item + 1).is_some_and(|t| t.is('['))
                            {
                                item = closing(&tokens, item + 1) + 1;
                            }
                            let end = extent(&tokens, item);
                            excluded[i..=end.max(i)].iter_mut().for_each(|e| *e = true);
                            i = end + 1;
                            continue;
                        }
                        i = close + 1;
                        continue;
                    }
                }
                _ => {}
            }
            i += 1;
        }
        // The bodies of `impl` and `trait` blocks: their functions are not helpers.
        let mut associated = Vec::new();
        for i in 0..tokens.len() {
            let item_start = i == 0
                || matches!(tokens[i - 1].kind, Kind::Punct('}' | ';' | '{' | ']'))
                || matches!(tokens[i - 1].ident(), Some("unsafe" | "pub"));
            if excluded[i] || !item_start || !matches!(tokens[i].ident(), Some("impl" | "trait")) {
                continue;
            }
            let mut open = i + 1;
            while open < tokens.len() && !tokens[open].is('{') && !tokens[open].is(';') {
                if tokens[open].is('(') || tokens[open].is('[') {
                    open = closing(&tokens, open);
                }
                open += 1;
            }
            if open < tokens.len() && tokens[open].is('{') {
                associated.push(open..closing(&tokens, open));
            }
        }
        let mut modules = Vec::new();
        for i in 0..tokens.len() {
            if excluded[i] {
                continue;
            }
            if tokens[i].ident() == Some("mod")
                && tokens.get(i + 2).is_some_and(|t| t.is(';'))
                && (i == 0 || tokens[i - 1].ident() != Some("fn"))
            {
                if let Some(name) = tokens.get(i + 1).and_then(Token::ident) {
                    modules.push(name.to_string());
                }
            }
            if tokens[i].ident() != Some("fn") {
                continue;
            }
            let Some(name) = tokens.get(i + 1).and_then(Token::ident) else {
                continue;
            };
            let mut open = i + 2;
            while open < tokens.len() && !tokens[open].is('{') && !tokens[open].is(';') {
                if tokens[open].is('(') || tokens[open].is('[') {
                    open = closing(&tokens, open);
                }
                open += 1;
            }
            if open >= tokens.len() || tokens[open].is(';') {
                continue;
            }
            let close = closing(&tokens, open);
            // The attributes before `fn` and its qualifiers.
            let mut at = i;
            while at > 0 {
                let prev = &tokens[at - 1];
                if matches!(
                    prev.ident(),
                    Some("pub" | "async" | "unsafe" | "const" | "extern")
                ) || matches!(prev.kind, Kind::Str(_))
                {
                    at -= 1;
                } else if prev.is(')') {
                    // `pub(crate)`, `pub(in path)`.
                    let Some(open) = (0..at - 1).rev().find(|&k| tokens[k].is('(')) else {
                        break;
                    };
                    if open == 0 || tokens[open - 1].ident() != Some("pub") {
                        break;
                    }
                    at = open - 1;
                } else {
                    break;
                }
            }
            let mut attrs = Vec::new();
            while at >= 2 && tokens[at - 1].is(']') {
                let mut open_bracket = at - 1;
                let mut level = 0usize;
                loop {
                    match tokens[open_bracket].kind {
                        Kind::Punct(']' | ')' | '}') => level += 1,
                        Kind::Punct('[' | '(' | '{') => {
                            level -= 1;
                            if level == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                    if open_bracket == 0 {
                        break;
                    }
                    open_bracket -= 1;
                }
                if open_bracket == 0 || !tokens[open_bracket - 1].is('#') {
                    break;
                }
                attrs.push(&tokens[open_bracket + 1..at - 1]);
                at = open_bracket - 1;
            }
            let body = &tokens[open..=close];
            let live = |k: usize| !excluded[open + k];
            let mut names = None;
            let mut calls = BTreeSet::new();
            for (k, token) in body.iter().enumerate() {
                if !live(k) {
                    continue;
                }
                match &token.kind {
                    Kind::Str(value)
                        if matches!(value.as_str(), "sh" | "bash" | "/bin/sh" | "python3") =>
                    {
                        names.get_or_insert_with(|| format!("{value:?}"));
                    }
                    Kind::Ident(word) if word == "os" => {
                        let path = body.get(k + 1..k + 4).unwrap_or(&[]);
                        if path.len() == 3
                            && path[0].is(':')
                            && path[1].is(':')
                            && path[2].ident() == Some("unix")
                        {
                            names.get_or_insert_with(|| "std::os::unix".to_string());
                        }
                    }
                    Kind::Ident(word) => {
                        let before = k.checked_sub(1).map(|b| &body[b]);
                        let method = before.is_some_and(|b| b.is('.'));
                        let definition = before.and_then(Token::ident) == Some("fn");
                        // `f(...)` or `module::f(...)`, not `Type::f(...)` or `Self::f(...)`.
                        let qualified =
                            before.is_some_and(|b| b.is(':')) && k >= 2 && body[k - 2].is(':');
                        let by_module = qualified
                            && k >= 3
                            && body[k - 3]
                                .ident()
                                .is_some_and(|q| q.starts_with(|c: char| c.is_lowercase()));
                        let called = body.get(k + 1).is_some_and(|t| t.is('('))
                            || (body.get(k + 1).is_some_and(|t| t.is(':'))
                                && body.get(k + 3).is_some_and(|t| t.is('<')));
                        if called && !method && !definition && (!qualified || by_module) {
                            calls.insert(word.clone());
                        }
                    }
                    _ => {}
                }
            }
            self.functions.push(Function {
                file: file.to_path_buf(),
                name: name.to_string(),
                line: tokens[i].line,
                free: !associated.iter().any(|block| block.contains(&i)),
                test: attrs.iter().any(|attr| is_test(attr)),
                gated: file_gated || attrs.iter().any(|attr| gates(attr)),
                names,
                calls,
            });
        }
        modules
    }

    /// Why a function needs POSIX: it names a POSIX facility, or calls a helper that does, directly
    /// or through other helpers of the target.
    fn reasons(&self) -> BTreeMap<&str, String> {
        let mut reasons: BTreeMap<&str, String> = BTreeMap::new();
        let helpers: Vec<&Function> = self
            .functions
            .iter()
            .filter(|f| f.free && !f.gated)
            .collect();
        for helper in &helpers {
            if let Some(names) = &helper.names {
                reasons
                    .entry(&helper.name)
                    .or_insert_with(|| format!("names {names}"));
            }
        }
        loop {
            let mut found = Vec::new();
            for helper in &helpers {
                if reasons.contains_key(helper.name.as_str()) {
                    continue;
                }
                if let Some(call) = helper
                    .calls
                    .iter()
                    .find(|call| reasons.contains_key(call.as_str()))
                {
                    found.push((
                        helper.name.as_str(),
                        format!("calls {call}, which {}", reasons[call.as_str()]),
                    ));
                }
            }
            if found.is_empty() {
                return reasons;
            }
            for (name, why) in found {
                reasons.entry(name).or_insert(why);
            }
        }
    }

    /// The tests that need a gate and have none, in source order.
    fn ungated(&self) -> Vec<Finding> {
        let reasons = self.reasons();
        let mut out = Vec::new();
        for function in self.functions.iter().filter(|f| f.test && !f.gated) {
            let why = match &function.names {
                Some(names) => Some(format!("names {names}")),
                None => function
                    .calls
                    .iter()
                    .filter(|call| **call != function.name)
                    .find_map(|call| {
                        reasons
                            .get(call.as_str())
                            .map(|why| format!("calls {call}, which {why}"))
                    }),
            };
            if let Some(why) = why {
                out.push(Finding {
                    file: function.file.clone(),
                    line: function.line,
                    name: function.name.clone(),
                    why,
                });
            }
        }
        out
    }
}
