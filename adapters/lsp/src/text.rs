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
    let after = line[byte..].trim_start_matches(is_word(marks)).len();
    &line[word_start(line, byte, marks)..line.len() - after]
}

/// Where the word around the byte `byte` of `line` starts.
pub(crate) fn word_start(line: &str, byte: usize, marks: &str) -> usize {
    line[..byte].trim_end_matches(is_word(marks)).len()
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
        for (at, _) in text.match_indices(word) {
            let end = at + word.len();
            let (before, after) = (&text[..at], &text[end..]);
            if before.ends_with(is_word) || after.starts_with(is_word) {
                continue;
            }
            line += text[counted..at].matches('\n').count();
            counted = at;
            found.lines.push((line, index));
            let from = before_as(before).map(|before| {
                let start = before.trim_end_matches(is_word).len();
                start..before.len()
            });
            let to = behind_as(after).map(|after| {
                let start = text.len() - after.len();
                start..text.len() - after.trim_start_matches(is_word).len()
            });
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
            let alone = before.ends_with("import ") || before.ends_with("import type ");
            let ends = [" from ", ", {", ", *"];
            let default = alone && ends.iter().any(|end| after.starts_with(end));
            let default = default.then(|| Rename {
                from: Name {
                    word: "default".to_owned(),
                    ..name(at..end)
                },
                to: name(at..end),
            });
            let pairs = [(from, Some(at..end)), (Some(at..end), to)];
            let pairs = pairs.into_iter().filter_map(|(from, to)| {
                let (from, to) = (from?, to?);
                let (first, second) = (&text[from.clone()], &text[to.clone()]);
                let named =
                    !["", "self"].contains(&first) && !["", "_", "default"].contains(&second);
                (named && first != second && imports(before)).then(|| Rename {
                    from: name(from),
                    to: name(to),
                })
            });
            found.renames.extend(default.into_iter().chain(pairs));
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

/// `text` without the `as` that it ends with.
fn before_as(text: &str) -> Option<&str> {
    let text = text.strip_suffix(is_gap)?.trim_end_matches(is_gap);
    let text = text.strip_suffix("as")?;
    Some(text.strip_suffix(is_gap)?.trim_end_matches(is_gap))
}

/// `text` without the `as` that it begins with.
fn behind_as(text: &str) -> Option<&str> {
    let text = text.strip_prefix(is_gap)?.trim_start_matches(is_gap);
    let text = text.strip_prefix("as")?;
    Some(text.strip_prefix(is_gap)?.trim_start_matches(is_gap))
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

/// Whether the end of `before` is in an import or an export. Only there does `as` give a name:
/// elsewhere it is a cast, or the name of an exception.
fn imports(before: &str) -> bool {
    const HEADS: [&str; 5] = ["import ", "from ", "use ", "export {", "export type {"];
    // It goes on in the next line only within brackets, or behind a `\`.
    let mut within = false;
    for (above, line) in before.rsplit('\n').take(1000).enumerate() {
        let comment = ["//", "#"]
            .iter()
            .filter_map(|start| line.find(start))
            .min();
        let line = &line[..comment.filter(|_| above > 0).unwrap_or(line.len())];
        // A colon ends what is before it in `try: import a as b`.
        let end = line.rfind([';', '=', ')']).max(line.rfind(": "));
        let line = line[end.map_or(0, |at| at + 1)..].trim_start();
        let line = line.strip_prefix("pub ").unwrap_or(line);
        within |= above > 0 && (line.contains(['{', '(']) || line.ends_with('\\'));
        let head = HEADS.iter().any(|head| line.starts_with(head));
        let import = head && (above == 0 || within);
        if import || end.is_some() {
            return import;
        }
    }
    false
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
            // The other name says nothing, or is no other one.
            ("export { a as default };", &[]),
            ("use m::a as _;", &[]),
            ("use m::a::{self as b, self as a};", &[]),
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
