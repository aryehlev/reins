//! Lines and positions. The protocol counts lines from 0 and columns in UTF-16 units, or in bytes
//! when both sides chose UTF-8; the tools count both from 1 and columns in characters.
//!
//! A byte order mark is not part of the first line. Most servers think so too; one that counts it
//! is off by one in that line, which is why a symbol is asked for in its middle.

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
    let is_word = is_word(marks);
    let before = line[..byte].trim_end_matches(is_word).len();
    let after = line[byte..].trim_start_matches(is_word).len();
    &line[before..line.len() - after]
}

/// Whether `text` has `word` as a whole word.
pub(crate) fn has_word(text: &str, word: &str, marks: &str) -> bool {
    let is_word = is_word(marks);
    text.match_indices(word).any(|(at, _)| {
        !text[..at].ends_with(is_word) && !text[at + word.len()..].starts_with(is_word)
    })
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
        for (text, has) in [
            ("retry try", true),
            ("retry", false),
            ("try_", false),
            ("(try)", true),
        ] {
            assert_eq!(has_word(text, "try", ""), has, "{text}");
        }
        assert!(has_word("try$", "try", "") && !has_word("try$ $try", "try", "$"));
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
