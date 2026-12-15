//! The Rust port of the Go package `example.com/ini` (`go/ini` in this repository).
//!
//! The dialect, line by line (lines end at LF; one CR before it is dropped; spaces and tabs
//! around a line are ignored): an empty line, or one that starts with `;` or `#`, is ignored;
//! `[name]` opens a section, and a section opened again continues where it was; `key = value`
//! sets a key of the current section, or of the unnamed section before the first header, and
//! setting a key again replaces its value and keeps its position; a value in double quotes may
//! use the escapes `\\ \" \n \t \r` and `\xHH` (ASCII only) and may be followed by a comment;
//! an unquoted value ends at ` ;` or ` #`. Parsing stops at the first error.

use std::fmt;

/// A parsed document: its sections in the order they first appear. Keys before the first
/// section header belong to the section named "".
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct File {
    /// The sections.
    pub sections: Vec<Section>,
}

/// A named list of keys in the order they first appear.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Section {
    /// The name; "" for the keys before the first header.
    pub name: String,
    /// The keys and their values.
    pub keys: Vec<(String, String)>,
}

/// A parse error with its 1-based line number.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    /// The line.
    pub line: usize,
    /// What is wrong.
    pub message: String,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

impl std::error::Error for Error {}

/// Parses an INI document and writes it in the canonical form of the Go command `inidump`, or
/// returns the parse error as `line N: message`.
pub fn render(data: &[u8]) -> Result<String, String> {
    parse(data)
        .map(|file| file.dump())
        .map_err(|error| error.to_string())
}

/// Parses a document.
pub fn parse(data: &[u8]) -> Result<File, Error> {
    let mut file = File::default();
    let mut current: Option<usize> = None;
    let mut lines: Vec<&[u8]> = data.split(|&byte| byte == b'\n').collect();
    if lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    for (index, raw) in lines.into_iter().enumerate() {
        let number = index + 1;
        let fail = |message: String| Error {
            line: number,
            message,
        };
        let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
        let text = std::str::from_utf8(raw).map_err(|_| fail("invalid UTF-8".to_owned()))?;
        let line = trim(text);
        if line.is_empty() || line.starts_with(';') || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            if !line.ends_with(']') || line.len() < 2 {
                return Err(fail("unterminated section header".to_owned()));
            }
            let name = trim(&line[1..line.len() - 1]);
            if name.is_empty() {
                return Err(fail("empty section name".to_owned()));
            }
            if !valid_name(name, true) {
                return Err(fail(format!("invalid section name {}", quote(name))));
            }
            current = Some(file.section(name));
            continue;
        }
        let Some(equals) = line.find('=') else {
            return Err(fail("expected key = value".to_owned()));
        };
        let name = trim(&line[..equals]);
        if name.is_empty() {
            return Err(fail("empty key".to_owned()));
        }
        if !valid_name(name, false) {
            return Err(fail(format!("invalid key {}", quote(name))));
        }
        let value = parse_value(trim(&line[equals + 1..])).map_err(fail)?;
        let section = match current {
            Some(section) => section,
            None => {
                let section = file.section("");
                current = Some(section);
                section
            }
        };
        let keys = &mut file.sections[section].keys;
        match keys.iter_mut().find(|(key, _)| key == name) {
            Some((_, existing)) => *existing = value,
            None => keys.push((name.to_owned(), value)),
        }
    }
    Ok(file)
}

fn trim(text: &str) -> &str {
    text.trim_matches(|c| c == ' ' || c == '\t')
}

fn valid_name(name: &str, section: bool) -> bool {
    name.bytes().all(|byte| {
        byte.is_ascii_alphanumeric()
            || byte == b'_'
            || byte == b'.'
            || byte == b'-'
            || (section && byte == b' ')
    })
}

fn parse_value(text: &str) -> Result<String, String> {
    let bytes = text.as_bytes();
    if !text.starts_with('"') {
        for i in 1..bytes.len() {
            if (bytes[i] == b';' || bytes[i] == b'#')
                && (bytes[i - 1] == b' ' || bytes[i - 1] == b'\t')
            {
                return Ok(text[..i].trim_end_matches([' ', '\t']).to_owned());
            }
        }
        return Ok(text.to_owned());
    }
    let mut value = Vec::new();
    let mut i = 1;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                let rest = text[i + 1..].trim_start_matches([' ', '\t']);
                if !rest.is_empty() && !rest.starts_with(';') && !rest.starts_with('#') {
                    return Err("unexpected text after string".to_owned());
                }
                // Only whole UTF-8 sequences and ASCII escapes were copied.
                return String::from_utf8(value).map_err(|_| "invalid UTF-8".to_owned());
            }
            b'\\' => {
                if i + 1 >= bytes.len() {
                    return Err("unterminated string".to_owned());
                }
                i += 1;
                match bytes[i] {
                    b'\\' | b'"' => value.push(bytes[i]),
                    b'n' => value.push(b'\n'),
                    b't' => value.push(b'\t'),
                    b'r' => value.push(b'\r'),
                    b'x' => {
                        let digits = (
                            bytes.get(i + 1).copied().and_then(hex),
                            bytes.get(i + 2).copied().and_then(hex),
                        );
                        let (Some(high), Some(low)) = digits else {
                            return Err("escape \\x needs two hexadecimal digits".to_owned());
                        };
                        let byte = high << 4 | low;
                        if byte >= 0x80 {
                            return Err(format!(
                                "escape \\x{}{} is not ASCII",
                                bytes[i + 1] as char,
                                bytes[i + 2] as char
                            ));
                        }
                        value.push(byte);
                        i += 2;
                    }
                    _ => {
                        // Go converts the byte after the backslash to a rune: a byte of a
                        // multi-byte sequence becomes the character with that code point.
                        let escape = format!("\\{}", char::from(bytes[i]));
                        return Err(format!("unknown escape {}", quote(&escape)));
                    }
                }
            }
            byte => value.push(byte),
        }
        i += 1;
    }
    Err("unterminated string".to_owned())
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

impl File {
    fn section(&mut self, name: &str) -> usize {
        if let Some(index) = self
            .sections
            .iter()
            .position(|section| section.name == name)
        {
            return index;
        }
        self.sections.push(Section {
            name: name.to_owned(),
            keys: Vec::new(),
        });
        self.sections.len() - 1
    }

    /// The canonical form: the unnamed section's keys first, then every named section as
    /// `[name]` followed by its keys, one `key = "value"` per line.
    pub fn dump(&self) -> String {
        let mut out = String::new();
        for section in &self.sections {
            if !section.name.is_empty() {
                out.push('[');
                out.push_str(&section.name);
                out.push_str("]\n");
            }
            for (key, value) in &section.keys {
                out.push_str(key);
                out.push_str(" = ");
                out.push_str(&quote(value));
                out.push('\n');
            }
        }
        out
    }
}

/// Writes `text` in double quotes exactly as the Go package's `Quote`: backslash, the double
/// quote, LF, CR and tab as `\\ \" \n \r \t`, every other byte below 0x20 and 0x7f as `\xHH`
/// (lowercase), everything else, UTF-8 included, as it is.
pub fn quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '\\' | '"' => {
                out.push('\\');
                out.push(c);
            }
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c == '\u{7f}' => {
                out.push_str(&format!("\\x{:02x}", c as u32))
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
