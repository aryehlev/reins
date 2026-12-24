//! Lines and positions. The protocol counts lines from 0 and columns in UTF-16 units, or in bytes
//! when both sides chose UTF-8; the tools count both from 1 and columns in characters.
//!
//! A byte order mark is not part of the first line. Most servers think so too; one that counts it
//! is off by one in that line, which is why a symbol is asked for in its middle.

use std::ops::Range;

/// The most of a line that is shown, in characters.
const MAX_SHOWN_CHARS: usize = 200;

/// `text` without a byte order mark: what a server is given.
pub(crate) fn without_mark(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

/// The lines of `text` without their ends.
pub(crate) fn lines(text: &str) -> Vec<&str> {
    let lines = without_mark(text).split('\n');
    lines
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect()
}

/// `line` as answers show it.
pub(crate) fn shown(line: &str) -> String {
    cut(line.trim(), MAX_SHOWN_CHARS)
}

/// At most `limit` characters of `text`; a cut one ends with `...`.
pub(crate) fn cut(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((end, _)) => format!("{}...", &text[..end]),
        None => text.to_owned(),
    }
}

/// `text` on one line, at most 500 characters: a message of a server. It may be a stack trace, and
/// cargo writes its warnings before the error.
pub(crate) fn one_line(text: &str) -> String {
    let words: Vec<&str> = text.split_whitespace().collect();
    cut(&words.join(" "), 500)
}

/// The position in `line` a server understands for the byte `byte` of it.
pub(crate) fn to_character(line: &str, byte: usize, utf8: bool) -> usize {
    if utf8 {
        byte
    } else {
        line[..byte].encode_utf16().count()
    }
}

/// The position behind the last character of `text`: a line, and a character in the units of the
/// server. `None` when a lone `\r` is in it: it ends a line in the protocol, but not for every
/// server.
pub(crate) fn end_of(text: &str, utf8: bool) -> Option<(usize, usize)> {
    if text.replace("\r\n", "").contains('\r') {
        return None;
    }
    let last = text.rfind('\n').map_or(0, |at| at + 1);
    let last = &text[last..];
    let line = text.matches('\n').count();
    Some((line, to_character(last, last.len(), utf8)))
}

/// The column of a server's position in `line`: a position within a character is that
/// character's, one past the end is the end.
pub(crate) fn to_column(line: &str, character: usize, utf8: bool) -> usize {
    let mut units = 0;
    let before = line.chars().take_while(|c| {
        units += if utf8 { c.len_utf8() } else { c.len_utf16() };
        units <= character
    });
    before.count() + 1
}

/// `marks` are the other characters a name may have in the language.
fn is_word(marks: &str) -> impl Fn(char) -> bool + Copy + '_ {
    |c| c.is_alphanumeric() || c == '_' || marks.contains(c)
}

/// Where to ask for `symbol` in `line`, as a byte of the line: in the middle of the first word of
/// the last part of a path (`a::b`, `a.b`). The symbol is looked for as a whole word first, then
/// as it is; `None` when it is not there.
pub(crate) fn find_symbol(line: &str, symbol: &str, marks: &str) -> Option<usize> {
    let is_word = is_word(marks);
    let (first, last) = (symbol.chars().next()?, symbol.chars().next_back()?);
    let whole = |start: &usize| {
        let before = line[..*start].chars().next_back();
        let after = line[start + symbol.len()..].chars().next();
        !(is_word(first) && before.is_some_and(is_word))
            && !(is_word(last) && after.is_some_and(is_word))
    };
    let mut places = line.char_indices().map(|(start, _)| start);
    let start = places
        .find(|start| line[*start..].starts_with(symbol) && whole(start))
        .or_else(|| line.find(symbol))?;
    let part = symbol
        .rmatch_indices(['.', ':'])
        .map(|(at, separator)| at + separator.len())
        .find(|at| symbol[*at..].starts_with(is_word))
        .unwrap_or(0);
    let part = part + symbol[part..].find(is_word).unwrap_or(0);
    let word: Vec<usize> = symbol[part..]
        .char_indices()
        .take_while(|(at, c)| *at == 0 || is_word(*c))
        .map(|(at, _)| at)
        .collect();
    Some(start + part + word[word.len() / 2])
}

/// The word around the byte `byte` of `line`; empty when there is an operator.
pub(crate) fn word_at<'a>(line: &'a str, byte: usize, marks: &str) -> &'a str {
    &line[word_start(line, byte, marks)..word_end(line, byte, marks)]
}

/// Where the word around the byte `byte` of `line` starts. `r#type` is one word: so Rust writes a
/// name that is also a keyword.
pub(crate) fn word_start(line: &str, byte: usize, marks: &str) -> usize {
    let start = line[..byte].trim_end_matches(is_word(marks)).len();
    let raw = line[..start].strip_suffix("r#");
    match raw.filter(|before| !before.ends_with(is_word(marks))) {
        Some(before) if line[start..].starts_with(is_word(marks)) => before.len(),
        _ => start,
    }
}

/// Where it ends.
fn word_end(line: &str, byte: usize, marks: &str) -> usize {
    let is_word = is_word(marks);
    let end = |from: usize| line.len() - line[from..].trim_start_matches(is_word).len();
    let first = end(byte);
    let raw = line[..first].strip_suffix('r');
    let raw = raw.is_some_and(|before| !before.ends_with(is_word));
    match line[first..].strip_prefix('#') {
        Some(name) if raw && name.starts_with(is_word) => end(first + 1),
        _ => first,
    }
}

/// How far the middle of `word` is from its start, for the server.
pub(crate) fn middle(word: &str, utf8: bool) -> usize {
    let half = word.char_indices().nth(word.chars().count() / 2);
    to_character(word, half.map_or(0, |(at, _)| at), utf8)
}

/// A word where a server has it: its line, and its start in the units of the server.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Name {
    pub word: String,
    pub line: usize,
    pub character: usize,
}

/// `import from as to`. For `import to from "a"`, `from` is `default` in the place of `to`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Rename {
    pub from: Name,
    pub to: Name,
}

/// Where a text has names as whole words.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Mentions {
    /// The lines, from 0, each with the number of the name.
    pub lines: Vec<(usize, usize)>,
    /// Where an import or an export gives something another name, and one of the two is looked for.
    pub renames: Vec<Rename>,
}

/// Where `text` has one of `words`, if it does.
pub(crate) fn mentions(
    text: &str,
    words: &[impl AsRef<str>],
    marks: &str,
    utf8: bool,
) -> Option<Mentions> {
    let text = without_mark(text);
    let is_word = is_word(marks);
    let mut found = Mentions::default();
    for (index, word) in words.iter().enumerate() {
        let word = word.as_ref();
        let (mut line, mut counted) = (0, 0);
        let mut above = Above::default();
        for (at, _) in text.match_indices(word) {
            let here = at..at + word.len();
            let (before, after) = (&text[..at], &text[here.end..]);
            if before.ends_with(is_word) || after.starts_with(is_word) {
                continue;
            }
            line += text[counted..at].matches('\n').count();
            counted = at;
            found.lines.push((line, index));
            let name = |range: Range<usize>| {
                let start = text[..range.start].rfind('\n').map_or(0, |at| at + 1);
                let lines = |range: Range<usize>| text[range].matches('\n').count();
                Name {
                    word: text[range.clone()].to_owned(),
                    line: match range.start < at {
                        true => line - lines(range.start..at),
                        false => line + lines(at..range.start),
                    },
                    character: to_character(&text[start..], range.start - start, utf8),
                }
            };
            if imports_default(before, after) {
                let to = name(here.clone());
                let from = Name {
                    word: "default".to_owned(),
                    ..to.clone()
                };
                found.renames.push(Rename { from, to });
            }
            let others = [
                default_export(text, &here, marks),
                import_equals(text, &here, marks),
            ];
            let mut pairs: Vec<_> = others.into_iter().flatten().collect();
            for (from, to) in [
                before_as(text, at, marks).map(|from| (from, here.clone())),
                behind_as(text, here.end, marks).map(|to| (here.clone(), to)),
                own_name(text, here.end, marks).map(|to| (here.clone(), to)),
            ]
            .into_iter()
            .flatten()
            {
                let named = !matches!(&text[to.clone()], "" | "_" | "default");
                if named && !from.is_empty() && above.imports(text, at) {
                    pairs.push((from, to));
                }
            }
            for (from, to) in pairs {
                if text[from.clone()] != text[to.clone()] {
                    let (from, to) = (name(from), name(to));
                    found.renames.push(Rename { from, to });
                }
            }
        }
    }
    found.lines.sort_unstable();
    found.lines.dedup();
    (!found.lines.is_empty()).then_some(found)
}

/// What can be around the `as` of an import: also the end of a line, in Python behind a `\`.
fn is_gap(c: char) -> bool {
    c.is_whitespace() || c == '\\'
}

/// What `as` gives the name at the byte `at` of `text` to: in `use a::{self as b}` that is `a`.
fn before_as(text: &str, at: usize, marks: &str) -> Option<Range<usize>> {
    let before = text[..at].strip_suffix(is_gap)?.trim_end_matches(is_gap);
    let before = before.strip_suffix("as")?.strip_suffix(is_gap)?;
    let end = before.trim_end_matches(is_gap).len();
    let start = word_start(&text[..end], end, marks);
    if &text[start..end] != "self" {
        return Some(start..end);
    }
    let mut depth = 0;
    for (at, c) in text[..start].char_indices().rev() {
        match c {
            '{' if depth == 0 => {
                let end = text[..at].strip_suffix("::")?.len();
                return Some(word_start(&text[..end], end, marks)..end);
            }
            '{' => depth -= 1,
            '}' => depth += 1,
            ';' => break,
            _ => {}
        }
    }
    None
}

/// The name that `as` gives to what ends at the byte `end` of `text`.
fn behind_as(text: &str, end: usize, marks: &str) -> Option<Range<usize>> {
    let after = text[end..].strip_prefix(is_gap)?.trim_start_matches(is_gap);
    let after = after.strip_prefix("as")?.strip_prefix(is_gap)?;
    let start = text.len() - after.trim_start_matches(is_gap).len();
    Some(start..word_end(text, start, marks))
}

/// `b` of `use a::{self as b}`, where `a` ends at the byte `end` of `text`.
fn own_name(text: &str, end: usize, marks: &str) -> Option<Range<usize>> {
    let list = text[end..].strip_prefix("::{")?;
    let mut depth = 0;
    for (at, c) in list.char_indices() {
        match c {
            '{' => depth += 1,
            '}' if depth == 0 => break,
            '}' => depth -= 1,
            ';' => break,
            's' if depth == 0 && word_at(list, at, marks) == "self" => {
                return behind_as(text, text.len() - list.len() + at + "self".len(), marks);
            }
            _ => {}
        }
    }
    None
}

/// Whether `text` ends with `word` as a whole word.
fn ends_with_word(text: &str, word: &str) -> bool {
    let before = text.strip_suffix(word);
    before.is_some_and(|before| !before.ends_with(is_word("$.")))
}

/// Whether `text` ends with the `import` of a name that comes next.
fn imports_next(text: &str) -> bool {
    let before = text.trim_end();
    let import = |text: &str| ends_with_word(text, "import");
    let typed = before.strip_suffix("type").filter(|_| !import(before));
    let typed = typed.filter(|text| text.ends_with(char::is_whitespace));
    before.len() < text.len() && import(typed.map_or(before, str::trim_end))
}

/// Whether a name between the two is that of a default import: `import a from "m"`.
fn imports_default(before: &str, after: &str) -> bool {
    let next = after.trim_start();
    let from = next
        .strip_prefix("from")
        .filter(|_| next.len() < after.len());
    let more = next.strip_prefix(',');
    (from.is_some_and(|from| from.trim_start().starts_with(['"', '\'']))
        || more.is_some_and(|more| more.trim_start().starts_with(['{', '*'])))
        && imports_next(before)
}

/// `import to = a.from`, with the word at `here` as one of the two.
fn import_equals(
    text: &str,
    here: &Range<usize>,
    marks: &str,
) -> Option<(Range<usize>, Range<usize>)> {
    let is_word = is_word(marks);
    let is_path = |c| is_word(c) || c == '.';
    let (before, after) = (&text[..here.start], &text[here.end..]);
    if let Some(path) = after.trim_start().strip_prefix('=') {
        let path = path.trim_start();
        let start = text.len() - path.len();
        let end = text.len() - path.trim_start_matches(is_path).len();
        let named = end > start && !text[end..].starts_with('(') && imports_next(before);
        return named.then(|| (word_start(text, end, marks)..end, here.clone()));
    }
    let name = before.trim_end_matches(is_path).trim_end();
    let end = name.strip_suffix('=')?.trim_end().len();
    let start = word_start(&text[..end], end, marks);
    let named = start < end && !after.starts_with(['.', '(']) && imports_next(&text[..start]);
    named.then(|| (here.clone(), start..end))
}

/// The name that has the default export and the `default` of it, with the word at `here` as one of
/// the two: of `export default from`, and also of `export default class from`.
fn default_export(
    text: &str,
    here: &Range<usize>,
    marks: &str,
) -> Option<(Range<usize>, Range<usize>)> {
    // Behind the name of what was defined before there is nothing more.
    let alone = |end: usize| {
        let after = text[end..].trim_start_matches([' ', '\t']);
        after.is_empty()
            || [";", "\n", "\r", "//", "/*"]
                .iter()
                .any(|end| after.starts_with(end))
    };
    if &text[here.clone()] != "default" {
        let default = default_at(text, here.start).filter(|_| alone(here.end))?;
        return Some((here.clone(), default..default + "default".len()));
    }
    if !ends_with_word(text[..here.start].trim_end(), "export") {
        return None;
    }
    let mut defines = false;
    let mut start = here.end;
    loop {
        let skipped = |c: char| c.is_whitespace() || (defines && c == '*');
        start = text.len() - text[start..].trim_start_matches(skipped).len();
        let end = word_end(text, start, marks);
        match &text[start..end] {
            "async" | "function" | "abstract" | "class" | "interface" => defines = true,
            "" | "extends" | "implements" | "null" | "true" | "false" | "undefined" => return None,
            name if name.starts_with(char::is_numeric) => return None,
            _ => return (defines || alone(end)).then(|| (start..end, here.clone())),
        }
        start = end;
    }
}

/// Where the `default` is of an `export default` that begins at the byte `at` of `text`, or that
/// ends there.
pub(crate) fn default_at(text: &str, at: usize) -> Option<usize> {
    let (before, after) = text.split_at(at);
    if let Some(rest) = after.strip_prefix("export") {
        let word = rest.trim_start();
        let default = word.len() < rest.len() && word_at(word, 0, "") == "default";
        return default.then(|| text.len() - word.len());
    }
    let word = before.trim_end().strip_suffix("default")?;
    let export = word.trim_end();
    (export.len() < word.len() && export.ends_with("export")).then_some(word.len())
}

/// `line` without its comments, and whether one goes on in the next line. The end of a line that is
/// not `whole` is no comment: the rest is asked about.
fn code(line: &str, mut within: bool, whole: bool) -> (String, bool) {
    let mut code = String::new();
    let mut rest = line;
    loop {
        if within {
            let Some((_, after)) = rest.split_once("*/") else {
                return (code, true);
            };
            rest = after;
        }
        // In `"src/*"` it begins none.
        let begins = |at: &usize| {
            let before = rest[..*at].chars().next_back();
            before.is_none_or(|c| c.is_whitespace() || "{(,".contains(c))
        };
        let mut blocks = rest.match_indices("/*").map(|(at, _)| at);
        let block = blocks.find(begins);
        let end = ["//", "#"].iter().filter_map(|start| rest.find(start));
        let end = end.min().filter(|_| whole).unwrap_or(rest.len());
        match block.filter(|at| *at < end) {
            Some(at) => {
                code.push_str(&rest[..at]);
                rest = &rest[at + 2..];
                within = true;
            }
            None => {
                code.push_str(&rest[..end]);
                return (code, false);
            }
        }
    }
}

/// The last statement in `line`, and whether one ends before it.
fn last_statement(line: &str) -> (&str, bool) {
    // A colon ends what is before it in `try: import a as b`.
    let end = line.rfind([';', '=', ')', ']']).max(line.rfind(": "));
    (line[end.map_or(0, |at| at + 1)..].trim(), end.is_some())
}

/// Whether an import or an export begins in `statement`.
fn is_import(statement: &str) -> bool {
    const HEADS: [&str; 5] = [
        "import ",
        "from ",
        "export {",
        "export type {",
        "extern crate ",
    ];
    let uses = |part: &str| {
        let part = part.trim_start();
        part.strip_prefix("pub ")
            .unwrap_or(part)
            .starts_with("use ")
    };
    // A block of code can be around a `use`.
    HEADS.iter().any(|head| statement.starts_with(head)) || statement.split('{').any(uses)
}

/// What the lines above another one say about it.
#[derive(Default)]
struct Above {
    /// How many bytes of the text have been read.
    read: usize,
    /// How many brackets of an import or an export are open.
    open: usize,
    /// Whether it goes on without one.
    goes_on: bool,
    /// Whether a comment does.
    comment: bool,
}

impl Above {
    /// Whether the byte `at` of `text` is in an import or an export. Only there does `as` give a
    /// name: elsewhere it is a cast, or the name of an exception. Each `at` comes after the last.
    fn imports(&mut self, text: &str, at: usize) -> bool {
        let start = text[..at].rfind('\n').map_or(0, |at| at + 1);
        for line in text[self.read..start].split_terminator('\n') {
            self.pass(line);
        }
        self.read = start;
        let line = &text[start..at];
        if line.contains("@import ") {
            return true;
        }
        let (line, _) = code(line, self.comment, false);
        // The space in front of `at` ends a word.
        let (statement, ended) = last_statement(&line);
        is_import(&format!("{statement} ")) || (!ended && (self.open > 0 || self.goes_on))
    }

    fn pass(&mut self, line: &str) {
        let (line, comment) = code(line, self.comment, true);
        self.comment = comment;
        let (statement, ended) = last_statement(&line);
        if is_import(statement) || ended {
            self.open = 0;
        }
        let within = !ended && (self.open > 0 || self.goes_on);
        self.goes_on = false;
        if is_import(statement) || within {
            let opened = self.open + statement.matches(['{', '(']).count();
            self.open = opened.saturating_sub(statement.matches('}').count());
            self.goes_on = ["\\", "::"].iter().any(|end| statement.ends_with(end));
        }
    }
}

/// A name that a file has from another one, as in `import { from as to } from "module"`, or passes
/// on from there.
#[derive(Debug, PartialEq)]
pub(crate) struct Import<'a> {
    pub module: &'a str,
    /// `default` for the default export.
    pub from: String,
    /// The name it has in the file; `None` when it is only passed on.
    pub to: Option<String>,
    /// Where in the text the two are.
    pub at: Range<usize>,
}

/// What the TypeScript or JavaScript in `text` imports from other modules by its name.
pub(crate) fn imported(text: &str) -> Vec<Import<'_>> {
    let mut found = Vec::new();
    for (from, _) in text.match_indices("from") {
        let after = text[from + "from".len()..].trim_start();
        let Some(quote @ ('"' | '\'')) = after.chars().next() else {
            continue;
        };
        let Some((module, _)) = after[1..].split_once(quote) else {
            continue;
        };
        let before = text[..from].trim_end();
        let mut names = before.len();
        if let Some(list) = before.strip_suffix('}') {
            let Some(open) = list.rfind('{') else {
                continue;
            };
            names = open;
            let head = text[..open].trim_end();
            let head = head.strip_suffix("type").map_or(head, str::trim_end);
            let passed_on = ends_with_word(head, "export");
            let list = without_comments(&list[open + 1..]);
            let mut start = open + 1;
            for item in list.split(',') {
                let words: Vec<&str> = item.split_whitespace().collect();
                let (from, to) = match words[..] {
                    [name] | ["type", name] => (name, name),
                    [from, "as", to] | ["type", from, "as", to] => (from, to),
                    _ => ("", ""),
                };
                if !from.is_empty() {
                    let first = item.len() - item.trim_start().len();
                    found.push(Import {
                        module,
                        from: from.to_owned(),
                        to: (!passed_on).then(|| to.to_owned()),
                        at: start + first..start + item.trim_end().len(),
                    });
                }
                start += item.len() + 1;
            }
        }
        let mut name = text[..names].trim_end();
        if names < before.len() {
            // `import a, { b }`, not `import type { b }`.
            let Some(first) = name.strip_suffix(',') else {
                continue;
            };
            name = first.trim_end();
        }
        let start = word_start(name, name.len(), "$");
        if start < name.len() && imports_next(&name[..start]) {
            found.push(Import {
                module,
                from: "default".to_owned(),
                to: Some(name[start..].to_owned()),
                at: start..name.len(),
            });
        }
    }
    found
}

/// `list` with spaces in the place of its comments.
fn without_comments(list: &str) -> String {
    let mut code = String::new();
    let mut rest = list;
    while let Some(at) = rest.find("//").into_iter().chain(rest.find("/*")).min() {
        code.push_str(&rest[..at]);
        let end = if rest[at..].starts_with("//") {
            "\n"
        } else {
            "*/"
        };
        let end = rest[at + 2..]
            .find(end)
            .map_or(rest.len(), |to| at + 2 + to + end.len());
        code.push_str(&" ".repeat(end - at));
        rest = &rest[end..];
    }
    code + rest
}

/// The last part of a name with its path: `b` of `a::b` and `a.b`.
pub(crate) fn last_part(name: &str) -> &str {
    let last = name.rsplit(['.', ':']).next().unwrap_or_default();
    if last.is_empty() {
        name
    } else {
        last
    }
}

/// The word that is in the code where something with the name `name` is declared: `b` of `a.b(int)`.
/// Empty when that is not sure, as for an operator.
pub(crate) fn word_of(name: &str) -> &str {
    let name = last_part(name.split('(').next().unwrap_or_default());
    &name[..name.len() - name.trim_start_matches(is_word("")).len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_are_whole() {
        for (line, byte, marks, word) in [
            ("a.été_1()", 3 + 1, "", "été_1"),
            ("one", 3, "", "one"),
            ("a == b", 3, "", ""),
            ("a.b$(1)", 3, "$", "b$"),
            ("a.b$(1)", 3, "", "b"),
            ("a.r#in(1)", 2, "", "r#in"),
            ("a.r#in(1)", 3, "", "r#in"),
            ("a.r#in(1)", 6, "", "r#in"),
            ("for#in", 1, "", "for"),
            ("for#in", 4, "", "in"),
            ("r#\"in\"#", 0, "", "r"),
        ] {
            assert_eq!(word_at(line, byte, marks), word);
        }
        let on = |text: &str, words: &[&str], marks: &str| {
            let found = mentions(text, words, marks, true);
            found.map_or(Vec::new(), |found| found.lines)
        };
        for (text, lines) in [
            ("retry try", &[0][..]),
            ("retry\ntry_", &[]),
            ("a\r\n(try)\ntry try\nretry\n\ntry", &[1, 2, 5]),
        ] {
            let lines: Vec<_> = lines.iter().map(|line| (*line, 0)).collect();
            assert_eq!(on(text, &["try"], ""), lines, "{text}");
        }
        assert_eq!(on("try$\n$try", &["try"], ""), [(0, 0), (1, 0)]);
        assert!(on("try$\n$try", &["try"], "$").is_empty());
        let each = [(0, 0), (0, 1), (1, 1), (2, 0)];
        assert_eq!(on("b a\nb\na a\nc", &["a", "b"], ""), each);
    }

    #[test]
    fn an_import_or_an_export_gives_a_name() {
        for (text, renames) in [
            ("from m import x, a as b", &[(0, "a", "b")][..]),
            ("import x.a as b\n", &[(0, "a", "b")]),
            ("from m import (\n  x,\n  a as b,\n)", &[(2, "a", "b")]),
            ("pub use m::a as b;", &[(0, "a", "b")]),
            (
                "pub(crate) use m::{\n  n::{x},\n  a as b};",
                &[(2, "a", "b")],
            ),
            (
                "import { a as b, a as c } from 'm'",
                &[(0, "a", "b"), (0, "a", "c")],
            ),
            ("export {\n  x as a,\n};", &[(1, "x", "a")]),
            ("export type { a as b };", &[(0, "a", "b")]),
            ("import a from 'm'", &[(0, "default", "a")]),
            ("import type a from 'm'", &[(0, "default", "a")]),
            ("import a, { x } from 'm'", &[(0, "default", "a")]),
            ("import { default as a } from 'm'", &[(0, "default", "a")]),
            // Behind a byte order mark, and below comments.
            ("\u{feff}from m import a as b", &[(0, "a", "b")]),
            (
                "from m import (\n  x,  # it (or y) = z\n  a as b,\n)",
                &[(2, "a", "b")],
            ),
            (
                "import {\n  x, // the first; (one)\n  a as b,\n} from 'm'",
                &[(2, "a", "b")],
            ),
            // On the line of something else, with other spaces, and over the end of a line.
            ("if x: from m import a as b", &[(0, "a", "b")]),
            ("try: import a as b\nexcept E: a = b", &[(0, "a", "b")]),
            ("from m import a  as\tb", &[(0, "a", "b")]),
            ("from m import (\n  a\n  as b\n)", &[(2, "a", "b")]),
            ("from m import x, \\\n  a as b", &[(1, "a", "b")]),
            ("from m \\\r\n  import a \\\r\n  as b", &[(2, "a", "b")]),
            // `self` stands for what is before the list.
            (
                "use m::a::{x::{self}, self as b, y as z};",
                &[(0, "a", "b")],
            ),
            ("use m::a::{\n  x,\n  self as b,\n};", &[(2, "a", "b")]),
            ("use m::{x::{y}, a as b, self as z};", &[(0, "a", "b")]),
            // In a block, behind an attribute, and as another crate.
            ("mod m { pub use x::a as b; }", &[(0, "a", "b")]),
            ("fn f() { use x::{a as b}; }", &[(0, "a", "b")]),
            ("#[cfg(x)] use x::a as b;", &[(0, "a", "b")]),
            ("extern crate a as b;", &[(0, "a", "b")]),
            // A default import with other spaces, and one in a comment.
            ("import  a   from 'm'", &[(0, "default", "a")]),
            ("import a,{ x } from 'm'", &[(0, "default", "a")]),
            ("import a from\"m\"", &[(0, "default", "a")]),
            ("import\n  a, * as x\nfrom 'm'", &[(1, "default", "a")]),
            ("/** @import a from 'm' */", &[(0, "default", "a")]),
            ("/** @import { a as b } from 'm' */", &[(0, "a", "b")]),
            // A comment between the names.
            (
                "import {\n  x, /* (one); */\n  /* =\n   two; */\n  a as b,\n} from 'm'",
                &[(4, "a", "b")],
            ),
            ("import {\n  /* one; */ a as b } from 'm'", &[(1, "a", "b")]),
            ("x('m/*')\nimport {\n  a as b } from 'm'", &[(2, "a", "b")]),
            ("from m import x, \\\r\n  a as b", &[(1, "a", "b")]),
            // A part of a namespace.
            ("import b = m.a;", &[(0, "a", "b")]),
            ("export import b = m.n.a", &[(0, "a", "b")]),
            ("import b = a", &[(0, "a", "b")]),
            ("import a = require('m')", &[]),
            ("import b = a.m", &[]),
            ("b = m.a", &[]),
            // The default export of a name.
            ("export default a;", &[(0, "a", "default")]),
            ("export default a // it", &[(0, "a", "default")]),
            ("export default a.b", &[]),
            ("export default a(b)", &[]),
            // The other name says nothing, or is no other one.
            ("export { a as default };", &[]),
            ("use m::a as _;", &[]),
            ("from m import a as a", &[]),
            ("from m import a, b", &[]),
            ("import * as a from 'm'", &[]),
            ("import a, b", &[]),
            // A cast, and what an exception or a file is called.
            ("import x\ny = a as b", &[]),
            ("use m::x;\nf(\n  a as b,\n)", &[]),
            ("export default a as b", &[]),
            ("export default {\n  x: a as b,\n}", &[]),
            ("export const x = { y: a as b }", &[]),
            ("try:\n  import x\nexcept x as a:", &[]),
            ("with x as a, a as b:", &[]),
            ("// use it\nx(a as b)", &[]),
            ("x = {\n  y: a as b\n}", &[]),
            ("from m import x\n\na as b", &[]),
            ("import { x } from 'm'\nf(a as b)", &[]),
            ("import { x } from 'm'\nf([\n  a as b", &[]),
            ("import a\nfrom m import x", &[]),
            ("important a from 'm'", &[]),
        ] {
            let found = mentions(text, &["a"], "", false).unwrap().renames;
            let found = found.iter().map(|Rename { from, to }| {
                let lines: Vec<&str> = lines(text);
                for name in [from, to] {
                    let word = if name.word == "default" && from.character == to.character {
                        &to.word
                    } else {
                        &name.word
                    };
                    assert!(
                        lines[name.line][name.character..].starts_with(&word[..]),
                        "{text}: {name:?}"
                    );
                }
                (to.line, &from.word[..], &to.word[..])
            });
            assert_eq!(found.collect::<Vec<_>>(), renames, "{text}");
        }
        // It is found from each of the two names, in the units of the server.
        for (utf8, column) in [(false, 11), (true, 14)] {
            for word in ["a", "b"] {
                let found = mentions("use é😀::{a as b};", &[word], "", utf8).unwrap();
                let [Rename { from, to }] = &found.renames[..] else {
                    panic!("{found:?}");
                };
                let name = |word: &str, character| Name {
                    word: word.to_owned(),
                    line: 0,
                    character,
                };
                let start = column - 1;
                assert_eq!((from, to), (&name("a", start), &name("b", start + 5)));
            }
        }
        let names = |text: &str, word: &str| {
            let found = mentions(text, &[word], "$", true).unwrap().renames;
            let names = found.iter().map(|Rename { from, to }| {
                let place = |name: &Name| (name.word.clone(), name.character);
                (place(from), place(to))
            });
            names.collect::<Vec<_>>()
        };
        for (text, word, from, to) in [
            ("use a::{x, self as b};", "b", ("a", 4), ("b", 19)),
            ("use {m::{x}, a::{self as b}};", "b", ("a", 13), ("b", 25)),
            ("import b = m.a", "b", ("a", 13), ("b", 7)),
            ("export default a", "default", ("a", 15), ("default", 7)),
            (
                "export default async function* a() {}",
                "default",
                ("a", 31),
                ("default", 7),
            ),
            (
                "export default abstract class $a {",
                "default",
                ("$a", 30),
                ("default", 7),
            ),
            // Rust writes a name that is also a keyword with `r#`.
            ("use x::r#in as b;", "r#in", ("r#in", 7), ("b", 15)),
            ("use x::r#in as b;", "b", ("r#in", 7), ("b", 15)),
            ("use x::b as r#in;", "b", ("b", 7), ("r#in", 12)),
        ] {
            let pair = ((from.0.to_owned(), from.1), (to.0.to_owned(), to.1));
            assert_eq!(names(text, word), [pair], "{text}");
        }
        for text in [
            "export default class extends a {}",
            "export default function () {}",
            "export default a + 1",
            "export default null;",
            "export default 1",
            "x.default a",
            "use self as default;",
        ] {
            assert!(names(text, "default").is_empty(), "{text}");
        }
    }

    #[test]
    fn a_long_table_is_read_once() {
        let mut text = "use x::Id;\nstatic TABLE: &[Id] = &[\n".to_owned();
        text += &"    1 as Id, 2 as Id, 3 as Id, 4 as Id,\n".repeat(100_000);
        let start = std::time::Instant::now();
        let found = mentions(&text, &["Id"], "", true).unwrap();
        assert_eq!((found.lines.len(), found.renames.len()), (100_002, 0));
        // Going back to its start for each of them took minutes.
        assert!(start.elapsed().as_secs() < 30);
    }

    #[test]
    fn what_a_file_imports_is_known() {
        let text = r#"
            import a, { b, type c as d, /* e, */ f as g, } from "./m";
            import type { h } from 'n'
            import * as i from "o"; import type j from"p"
            export { k, l as default } from "./q";
            export * from "./r";
            import { type } from "s";
            const from = "t", { u } = await import("v");
            import w = require("w");
            import {
                x, // the first, from "m"
                "y-1" as y,
            } from "z";
        "#;
        let found = imported(text);
        let found: Vec<_> = found
            .iter()
            .map(|import| {
                let to = import.to.as_deref().unwrap_or("-");
                (
                    import.module,
                    &import.from[..],
                    to,
                    &text[import.at.clone()],
                )
            })
            .collect();
        assert_eq!(
            found,
            [
                ("./m", "b", "b", "b"),
                ("./m", "c", "d", "type c as d"),
                ("./m", "f", "g", "f as g"),
                ("./m", "default", "a", "a"),
                ("n", "h", "h", "h"),
                ("p", "default", "j", "j"),
                ("./q", "k", "-", "k"),
                ("./q", "l", "-", "l as default"),
                ("s", "type", "type", "type"),
                ("z", "x", "x", "x"),
                ("z", "\"y-1\"", "y", "\"y-1\" as y"),
            ]
        );
    }

    #[test]
    fn an_export_has_a_default() {
        for (text, starts, default) in [
            ("export default 1;", &[0, 15][..], Some(7)),
            ("/* a */ export  default () => 1", &[8, 24], Some(16)),
            ("export\n  default 1", &[0, 17], Some(9)),
            ("export default\n  1", &[0, 17], Some(7)),
            ("export const a = 1", &[0, 7, 13], None),
            ("export defaults", &[0, 7], None),
            ("exports default", &[0, 8], None),
            ("a.default (1)", &[0, 10], None),
        ] {
            for at in starts {
                assert_eq!(default_at(text, *at), default, "{text:?} at {at}");
            }
        }
    }

    #[test]
    fn lines_have_no_ends_and_no_mark() {
        assert_eq!(lines("\u{feff}a\r\nb\n\nc"), ["a", "b", "", "c"]);
        assert_eq!(lines(""), [""]);
        assert_eq!(lines("a\n"), ["a", ""]);
        assert_eq!(shown("\t x = 1  "), "x = 1");
        assert_eq!(shown(&"é".repeat(300)), "é".repeat(200) + "...");
        assert_eq!(one_line("a\n  at b\r\n\tc"), "a at b c");
    }

    #[test]
    fn positions_count_what_the_server_counts() {
        let line = "é😀 x";
        let x = line.find('x').unwrap();
        assert_eq!((x, to_character(line, x, true)), (7, 7));
        assert_eq!(to_character(line, x, false), 4);
        assert_eq!(to_column(line, 7, true), 4);
        assert_eq!(to_column(line, 4, false), 4);
        assert_eq!(to_column(line, 0, false), 1);
        // Within the pair of surrogates, and within the bytes, of one character.
        assert_eq!(to_column(line, 2, false), 2);
        assert_eq!(to_column(line, 4, true), 2);
        // Past the end.
        assert_eq!(to_column(line, 99, false), 5);
        assert_eq!(to_column("", 3, true), 1);
    }

    #[test]
    fn a_name_has_a_word() {
        for (name, word) in [
            ("a.b(int, c.d)", "b"),
            ("a::run!", "run"),
            ("~a", ""),
            ("(anonymous)", ""),
            ("été", "été"),
        ] {
            assert_eq!(word_of(name), word);
        }
    }

    #[test]
    fn a_text_has_an_end() {
        for (text, utf8, end) in [
            ("", false, Some((0, 0))),
            ("a\nb\n", false, Some((2, 0))),
            ("a\r\né😀", false, Some((1, 3))),
            ("a\r\né😀", true, Some((1, 6))),
            ("a\rb\n", false, None),
        ] {
            assert_eq!(end_of(text, utf8), end, "{text:?}");
        }
    }

    #[test]
    fn a_symbol_is_found_as_a_word_and_asked_for_in_its_last_part() {
        for (line, symbol, asked) in [
            ("let reader = read(x);", "read", Some(13 + 2)),
            ("let reader = 1;", "read", Some(4 + 2)),
            ("use a::bcd;", "a::bcd", Some(7 + 1)),
            ("x.abc.de(1)", "abc.de", Some(6 + 1)),
            ("x.go() + go", "go()", Some(2 + 1)),
            ("a == b", "==", Some(2)),
            ("été = tété", "été", Some(2)),
            ("tété été", "été", Some(9)),
            ("Vec<T>::new()", "Vec<T>::new", Some(8 + 1)),
            ("a.b.", "a.b.", Some(2)),
            ("one", "two", None),
            ("one", "", None),
        ] {
            let found = find_symbol(line, symbol, "");
            assert_eq!(found, asked, "{symbol:?} in {line:?}");
        }
        let line = "const user$ = of(user); $";
        for (symbol, marks, asked) in [
            ("user", "", 6 + 2),
            ("user", "$", 17 + 2),
            ("user$", "$", 6 + 2),
            ("$", "$", 24),
        ] {
            assert_eq!(find_symbol(line, symbol, marks), Some(asked), "{symbol}");
        }
        // More of the line leads to a later place of a name.
        let line = "self.timeout = timeout";
        assert_eq!(find_symbol(line, "timeout", ""), Some(5 + 3));
        assert_eq!(find_symbol(line, "= timeout", ""), Some(15 + 3));
    }
}
