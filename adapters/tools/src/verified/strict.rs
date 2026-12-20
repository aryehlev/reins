//! The format and the apply algorithm of specification section 5.6, exactly: a verified diff is
//! read strictly (steps 1 to 3), and applied to a tree only at exactly the stated hunk positions
//! (steps 4 to 8). Plain diffs (`workspace.apply_patch`) are read by the lenient
//! [`crate::vdiff`] instead.

use std::collections::{BTreeMap, HashSet};
use std::fmt;

use reins_protocol::{ErrorCode, ErrorObject};
use serde::de::{self, Deserialize, Deserializer, MapAccess, Visitor};
use serde_json::Value;

use crate::fsutil;
use crate::objects::Kind;
use crate::vdiff::Node;

/// The largest binary literal (format rule 5).
const MAX_LITERAL: usize = 1 << 30;
const NO_NEWLINE: &str = "\\ No newline at end of file";
const BASE85: &[u8] =
    b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz!#$%&()*+-;<=>?@^_`{|}~";
/// The SHA-256 of no bytes.
const EMPTY_HEX: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

// ----------------------------------------------------------------------------------------
// Refusals
// ----------------------------------------------------------------------------------------

fn refusal(reason: &str, why: impl fmt::Display, file: Option<&str>) -> ErrorObject {
    let error = ErrorObject::new(
        ErrorCode::ValidationFailed,
        format!("input validation failed: {why}"),
    )
    .with_data("stage", "input")
    .with_data("reason", reason);
    match file {
        Some(file) => error.with_data("file", file),
        None => error,
    }
}

/// `validation_failed`, `data.reason` `bad_format`.
pub(crate) fn bad_format(why: impl fmt::Display) -> ErrorObject {
    refusal("bad_format", format!("not a verified diff: {why}"), None)
}

/// `validation_failed`, `data.reason` `bad_path`, `data.file`.
pub(crate) fn bad_path(path: &str, why: impl fmt::Display) -> ErrorObject {
    refusal("bad_path", format!("the path {path:?} {why}"), Some(path))
}

/// `validation_failed`, `data.reason` `not_regular`, `data.file`.
pub(crate) fn not_regular(path: &str) -> ErrorObject {
    refusal(
        "not_regular",
        format!("the path {path:?} is not a regular file, a directory or a symbolic link"),
        Some(path),
    )
}

/// `validation_failed`, `data.reason` `digest_mismatch`, `data.file`.
fn digest_mismatch(path: &str) -> ErrorObject {
    refusal(
        "digest_mismatch",
        format!(
            "the diff does not give {path:?} the content and mode its verification line states"
        ),
        Some(path),
    )
}

/// `stale_revision` with `data.paths` and `data.expected`.
pub(crate) fn stale(paths: Vec<String>, expected: &str) -> ErrorObject {
    ErrorObject::new(
        ErrorCode::StaleRevision,
        format!(
            "the content differs from the base of the diff: {}",
            paths.join(", ")
        ),
    )
    .with_data(
        "paths",
        paths.into_iter().map(Value::from).collect::<Vec<_>>(),
    )
    .with_data("expected", expected)
}

// ----------------------------------------------------------------------------------------
// The parsed form
// ----------------------------------------------------------------------------------------

/// One side of a `reins-file` line: the digest (hexadecimal) and the kind of the mode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Side {
    pub(crate) hex: String,
    pub(crate) kind: Kind,
}

/// What a section does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Create(Kind),
    Delete(Kind),
    Modify(Kind, Kind),
}

/// One hunk of a text patch: `@@ -a,b +c,d @@`, its lines (tag and bytes) and whether each side
/// carries a `\ No newline at end of file` marker.
#[derive(Clone, Debug)]
struct Hunk {
    old_start: usize,
    old_count: usize,
    new_start: usize,
    new_count: usize,
    lines: Vec<(u8, Vec<u8>)>,
    old_end: bool,
    new_end: bool,
}

/// The content part of a section.
#[derive(Clone, Debug)]
enum Body {
    Text(Vec<Hunk>),
    Binary { after: Vec<u8>, before: Vec<u8> },
}

#[derive(Clone, Debug)]
struct Section {
    op: Op,
    body: Option<Body>,
}

/// One changed path: its `reins-file` line and its sections.
#[derive(Clone, Debug)]
pub(crate) struct File {
    pub(crate) path: String,
    pub(crate) base: Option<Side>,
    pub(crate) result: Option<Side>,
    sections: Vec<Section>,
}

/// A verified diff read by steps 1 to 3 of the apply algorithm.
#[derive(Clone, Debug)]
pub(crate) struct Strict {
    pub(crate) base_revision: String,
    pub(crate) revision: String,
    pub(crate) files: Vec<File>,
}

// ----------------------------------------------------------------------------------------
// Steps 1 to 3: reading
// ----------------------------------------------------------------------------------------

/// A JSON object whose members are not repeated.
struct Members(BTreeMap<String, Value>);

impl<'de> Deserialize<'de> for Members {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Object;
        impl<'de> Visitor<'de> for Object {
            type Value = Members;
            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Members, A::Error> {
                let mut members = BTreeMap::new();
                while let Some((name, value)) = map.next_entry::<String, Value>()? {
                    if members.insert(name.clone(), value).is_some() {
                        return Err(de::Error::custom(format!("the member {name} is repeated")));
                    }
                }
                Ok(Members(members))
            }
        }
        deserializer.deserialize_map(Object)
    }
}

/// A verification line's object, which must have exactly `members`.
fn json_line(text: &str, members: &[&str]) -> Result<BTreeMap<String, Value>, ErrorObject> {
    let Members(object) = serde_json::from_str(text).map_err(|problem| {
        bad_format(format!(
            "a verification line is not a JSON object: {problem}"
        ))
    })?;
    let mut wanted: Vec<&str> = members.to_vec();
    wanted.sort_unstable();
    if !object.keys().map(String::as_str).eq(wanted.iter().copied()) {
        return Err(bad_format(format!(
            "a verification line does not have exactly the members {}",
            members.join(", ")
        )));
    }
    Ok(object)
}

fn kind_of_mode(mode: &str) -> Option<Kind> {
    match mode {
        "100644" => Some(Kind::File),
        "100755" => Some(Kind::Exec),
        "120000" => Some(Kind::Link),
        _ => None,
    }
}

fn is_hex(text: &str, length: usize) -> bool {
    text.len() == length
        && text
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// A digest and a mode, or `None` when both are null.
fn side(
    entry: &BTreeMap<String, Value>,
    digest: &str,
    mode: &str,
) -> Result<Option<Side>, ErrorObject> {
    match (&entry[digest], &entry[mode]) {
        (Value::Null, Value::Null) => Ok(None),
        (Value::String(value), Value::String(kind)) => {
            let hex = value.strip_prefix("sha256:").filter(|hex| is_hex(hex, 64));
            match (hex, kind_of_mode(kind)) {
                (Some(hex), Some(kind)) => Ok(Some(Side {
                    hex: hex.to_owned(),
                    kind,
                })),
                _ => Err(bad_format(format!(
                    "{digest} and {mode} are not a digest and a mode"
                ))),
            }
        }
        _ => Err(bad_format(format!(
            "{digest} and {mode} are not a digest and a mode, or both null"
        ))),
    }
}

/// Why `path` breaks the rules of step 2, `None` when it does not.
pub(crate) fn path_problem(path: &str) -> Option<&'static str> {
    let mut chars = path.chars();
    let Some(first) = chars.next() else {
        return Some("is empty");
    };
    if first == '/' || (first.is_ascii_alphabetic() && chars.next() == Some(':')) {
        return Some("is absolute");
    }
    if path
        .chars()
        .any(|c| c.is_control() || c == '\u{2028}' || c == '\u{2029}' || c == '\\')
    {
        return Some("contains a control character, a line or paragraph separator or a backslash");
    }
    if path.chars().next_back().is_some_and(char::is_whitespace) {
        return Some("ends with white space");
    }
    for segment in path.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Some("has an empty, `.` or `..` segment");
        }
        if crate::path::is_git_alias(segment) {
            return Some("has a `.git` segment, or one that NTFS or HFS+ reads as `.git`");
        }
    }
    None
}

/// The lines of the body, read in order.
struct Reader<'a> {
    lines: &'a [&'a str],
    at: usize,
}

impl<'a> Reader<'a> {
    fn peek(&self) -> Option<&'a str> {
        self.lines.get(self.at).copied()
    }

    fn take(&mut self) -> Result<&'a str, ErrorObject> {
        let line = self
            .peek()
            .ok_or_else(|| bad_format("the diff ends early"))?;
        self.at += 1;
        Ok(line)
    }

    fn expect(&mut self, expected: &str) -> Result<(), ErrorObject> {
        let line = self.take()?;
        if line == expected {
            Ok(())
        } else {
            Err(bad_format(format!("expected {expected:?}, found {line:?}")))
        }
    }

    fn literal(&mut self) -> Result<Vec<u8>, ErrorObject> {
        let line = self.take()?;
        let size = line
            .strip_prefix("literal ")
            .and_then(decimal)
            .ok_or_else(|| bad_format(format!("expected a `literal <n>` line, found {line:?}")))?;
        if size > MAX_LITERAL {
            return Err(bad_format("a binary literal is larger than 1 GiB"));
        }
        let mut stream = Vec::new();
        loop {
            let line = self.take()?;
            if line.is_empty() {
                break;
            }
            base85_line(line, &mut stream)?;
            if stream.len() > MAX_LITERAL + MAX_LITERAL / 8 {
                return Err(bad_format("a binary literal is larger than 1 GiB"));
            }
        }
        let content = inflate_stored(&stream)?;
        if content.len() != size {
            return Err(bad_format(
                "a binary literal does not hold the number of bytes its header states",
            ));
        }
        Ok(content)
    }

    fn hunks(&mut self) -> Result<Vec<Hunk>, ErrorObject> {
        let mut hunks = Vec::new();
        while let Some(line) = self.peek().filter(|line| line.starts_with("@@ ")) {
            self.at += 1;
            let [old_start, old_count, new_start, new_count] = hunk_header(line)
                .ok_or_else(|| bad_format(format!("a bad hunk header {line:?}")))?;
            if old_count > 0 && old_start == 0 {
                return Err(bad_format(
                    "a hunk that removes or keeps lines starts at line 0",
                ));
            }
            let mut hunk = Hunk {
                old_start,
                old_count,
                new_start,
                new_count,
                lines: Vec::new(),
                old_end: false,
                new_end: false,
            };
            let (mut old_left, mut new_left) = (old_count, new_count);
            while old_left > 0 || new_left > 0 || self.peek() == Some(NO_NEWLINE) {
                let text = self.take()?;
                if text == NO_NEWLINE {
                    let Some(&(tag, _)) = hunk.lines.last() else {
                        return Err(bad_format("a no-newline marker without a line before it"));
                    };
                    let (old, new) = (tag != b'+', tag != b'-');
                    if (old && hunk.old_end) || (new && hunk.new_end) {
                        return Err(bad_format("two no-newline markers for one side of a hunk"));
                    }
                    hunk.old_end |= old;
                    hunk.new_end |= new;
                    continue;
                }
                let tag = text.as_bytes().first().copied();
                let (old, new) = (
                    matches!(tag, Some(b' ' | b'-')),
                    matches!(tag, Some(b' ' | b'+')),
                );
                if (old && hunk.old_end) || (new && hunk.new_end) {
                    return Err(bad_format(
                        "a line follows the no-newline marker of its side",
                    ));
                }
                match tag {
                    Some(b' ') if old_left > 0 && new_left > 0 => {
                        old_left -= 1;
                        new_left -= 1;
                    }
                    Some(b'-') if old_left > 0 => old_left -= 1,
                    Some(b'+') if new_left > 0 => new_left -= 1,
                    _ => {
                        return Err(bad_format(format!(
                            "a hunk line {text:?} that does not fit its header"
                        )))
                    }
                }
                hunk.lines
                    .push((tag.unwrap_or_default(), text.as_bytes()[1..].to_vec()));
            }
            hunks.push(hunk);
        }
        if hunks.is_empty() {
            return Err(bad_format("a text patch without hunks"));
        }
        Ok(hunks)
    }
}

/// A decimal number without leading zeros.
fn decimal(text: &str) -> Option<usize> {
    let valid = !text.is_empty()
        && text.bytes().all(|byte| byte.is_ascii_digit())
        && (text == "0" || !text.starts_with('0'));
    valid.then(|| text.parse().ok()).flatten()
}

/// The four numbers of `@@ -a,b +c,d @@`.
fn hunk_header(line: &str) -> Option<[usize; 4]> {
    let ranges = line.strip_prefix("@@ -")?.strip_suffix(" @@")?;
    let (old, new) = ranges.split_once(" +")?;
    let (a, b) = old.split_once(',')?;
    let (c, d) = new.split_once(',')?;
    Some([decimal(a)?, decimal(b)?, decimal(c)?, decimal(d)?])
}

/// Decode one line of git's base85 onto `out`.
fn base85_line(line: &str, out: &mut Vec<u8>) -> Result<(), ErrorObject> {
    let bytes = line.as_bytes();
    let length = match bytes[0] {
        first @ b'A'..=b'Z' => usize::from(first - b'A') + 1,
        first @ b'a'..=b'z' => usize::from(first - b'a') + 27,
        _ => {
            return Err(bad_format(
                "a base85 line does not start with a length character",
            ))
        }
    };
    let body = &bytes[1..];
    if body.len() != length.div_ceil(4) * 5 {
        return Err(bad_format("a base85 line has the wrong length"));
    }
    let mut decoded = Vec::with_capacity(body.len() / 5 * 4);
    for group in body.chunks(5) {
        let mut value: u64 = 0;
        for symbol in group {
            let digit = BASE85
                .iter()
                .position(|candidate| candidate == symbol)
                .ok_or_else(|| bad_format("a base85 line has a character outside the alphabet"))?;
            value = value * 85 + digit as u64;
        }
        let value = u32::try_from(value)
            .map_err(|_| bad_format("a base85 group is larger than four bytes"))?;
        decoded.extend_from_slice(&value.to_be_bytes());
    }
    out.extend_from_slice(&decoded[..length]);
    Ok(())
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for chunk in data.chunks(5552) {
        for byte in chunk {
            a += u32::from(*byte);
            b += a;
        }
        a %= 65521;
        b %= 65521;
    }
    (b << 16) | a
}

/// The content of a zlib stream made of stored blocks only (format rule 5).
fn inflate_stored(stream: &[u8]) -> Result<Vec<u8>, ErrorObject> {
    let [cmf, flg, ..] = *stream else {
        return Err(bad_format("a zlib stream is too short"));
    };
    if cmf & 0x0F != 8 || (u32::from(cmf) * 256 + u32::from(flg)) % 31 != 0 || flg & 0x20 != 0 {
        return Err(bad_format("a binary literal is not a zlib stream"));
    }
    let short = || bad_format("a zlib stream ends early");
    let (mut position, mut out) = (2usize, Vec::new());
    loop {
        let header = *stream.get(position).ok_or_else(short)?;
        let lengths = stream.get(position + 1..position + 5).ok_or_else(short)?;
        if (header >> 1) & 3 != 0 {
            return Err(bad_format(
                "a binary literal has a compressed block; only stored blocks are allowed",
            ));
        }
        let length = u16::from_le_bytes([lengths[0], lengths[1]]);
        if u16::from_le_bytes([lengths[2], lengths[3]]) != !length {
            return Err(bad_format(
                "a stored block's length and its complement disagree",
            ));
        }
        let start = position + 5;
        let block = stream
            .get(start..start + usize::from(length))
            .ok_or_else(short)?;
        out.extend_from_slice(block);
        position = start + usize::from(length);
        if header & 1 == 1 {
            break;
        }
    }
    let checksum = stream
        .get(position..)
        .filter(|rest| rest.len() == 4)
        .ok_or_else(|| bad_format("a zlib stream lacks its checksum or has bytes after it"))?;
    if u32::from_be_bytes([checksum[0], checksum[1], checksum[2], checksum[3]]) != adler32(&out) {
        return Err(bad_format(
            "a zlib stream's Adler-32 checksum does not match",
        ));
    }
    Ok(out)
}

/// `index H1..H2` with the mode `same` after it, or none.
fn index_line(line: &str, same: Option<Kind>) -> bool {
    let Some(rest) = line.strip_prefix("index ") else {
        return false;
    };
    let (hashes, mode) = match rest.split_once(' ') {
        Some((hashes, mode)) => (hashes, Some(mode)),
        None => (rest, None),
    };
    let Some((from, to)) = hashes.split_once("..") else {
        return false;
    };
    is_hex(from, 40) && is_hex(to, 40) && mode == same.map(Kind::mode)
}

/// Whether `text` is a revision identifier (printable ASCII, 1 to 200 characters).
fn is_revision(value: &Value) -> bool {
    value.as_str().is_some_and(|text| {
        (1..=200).contains(&text.len()) && text.bytes().all(|b| (b'!'..=b'~').contains(&b))
    })
}

/// Steps 1 to 3: read a non-empty verified diff.
pub(crate) fn parse(text: &str) -> Result<Strict, ErrorObject> {
    let Some(body) = text.strip_suffix('\n') else {
        return Err(bad_format("the text does not end with a line feed"));
    };
    let lines: Vec<&str> = body.split('\n').collect();
    let header = lines[0]
        .strip_prefix("reins-diff: ")
        .ok_or_else(|| bad_format("the first line is not a reins-diff line"))?;
    let header = json_line(header, &["version", "base_revision", "revision"])?;
    if header["version"].as_u64() != Some(1) || !header["version"].is_u64() {
        return Err(bad_format("the reins-diff version is not 1"));
    }
    if !is_revision(&header["base_revision"]) || !is_revision(&header["revision"]) {
        return Err(bad_format(
            "base_revision and revision are not revision identifiers",
        ));
    }
    let mut files: Vec<File> = Vec::new();
    let mut at = 1;
    while let Some(line) = lines
        .get(at)
        .and_then(|line| line.strip_prefix("reins-file: "))
    {
        let entry = json_line(
            line,
            &["path", "base", "result", "base_mode", "result_mode"],
        )?;
        let Some(path) = entry["path"].as_str() else {
            return Err(bad_format("a reins-file path is not a string"));
        };
        let base = side(&entry, "base", "base_mode")?;
        let result = side(&entry, "result", "result_mode")?;
        if base.is_none() && result.is_none() {
            return Err(bad_format(
                "a reins-file line with neither a base nor a result",
            ));
        }
        if base == result {
            return Err(bad_format("a reins-file line that changes nothing"));
        }
        if files.last().is_some_and(|last| last.path.as_str() >= path) {
            return Err(bad_format(
                "the reins-file paths are not in strictly increasing byte order",
            ));
        }
        files.push(File {
            path: path.to_owned(),
            base,
            result,
            sections: Vec::new(),
        });
        at += 1;
    }
    if files.is_empty() {
        return Err(bad_format("no reins-file line"));
    }
    if lines.get(at) != Some(&"") {
        return Err(bad_format(
            "the reins-file lines are not followed by one empty line",
        ));
    }
    for file in &files {
        if let Some(problem) = path_problem(&file.path) {
            return Err(bad_path(&file.path, problem));
        }
    }
    let mut reader = Reader {
        lines: &lines,
        at: at + 1,
    };
    for file in &mut files {
        let changed = |side: &Side| side.hex != EMPTY_HEX;
        let plan = match (&file.base, &file.result) {
            (None, Some(result)) => vec![(Op::Create(result.kind), changed(result))],
            (Some(base), None) => vec![(Op::Delete(base.kind), changed(base))],
            (Some(base), Some(result))
                if (base.kind == Kind::Link) != (result.kind == Kind::Link) =>
            {
                vec![
                    (Op::Delete(base.kind), changed(base)),
                    (Op::Create(result.kind), changed(result)),
                ]
            }
            (Some(base), Some(result)) => {
                vec![(Op::Modify(base.kind, result.kind), base.hex != result.hex)]
            }
            (None, None) => unreachable!("checked above"),
        };
        let path = &file.path;
        for (op, has_content) in plan {
            reader.expect(&format!("diff --git a/{path} b/{path}"))?;
            match op {
                Op::Create(kind) => reader.expect(&format!("new file mode {}", kind.mode()))?,
                Op::Delete(kind) => reader.expect(&format!("deleted file mode {}", kind.mode()))?,
                Op::Modify(from, to) if from != to => {
                    reader.expect(&format!("old mode {}", from.mode()))?;
                    reader.expect(&format!("new mode {}", to.mode()))?;
                }
                Op::Modify(..) => {}
            }
            let body = match reader.peek() {
                Some(line) if line.starts_with("--- ") => {
                    reader.expect(&match op {
                        Op::Create(_) => "--- /dev/null".to_owned(),
                        _ => format!("--- a/{path}"),
                    })?;
                    reader.expect(&match op {
                        Op::Delete(_) => "+++ /dev/null".to_owned(),
                        _ => format!("+++ b/{path}"),
                    })?;
                    Some(Body::Text(reader.hunks()?))
                }
                Some(line) if line.starts_with("index ") => {
                    let same = match op {
                        Op::Modify(from, to) if from == to => Some(from),
                        _ => None,
                    };
                    if !index_line(line, same) {
                        return Err(bad_format(format!("a bad index line for {path:?}")));
                    }
                    reader.at += 1;
                    reader.expect("GIT binary patch")?;
                    let after = reader.literal()?;
                    let before = reader.literal()?;
                    Some(Body::Binary { after, before })
                }
                _ => None,
            };
            if has_content != body.is_some() {
                return Err(bad_format(format!(
                    "the section of {path:?} {} a content part",
                    if has_content { "lacks" } else { "has" }
                )));
            }
            file.sections.push(Section { op, body });
        }
    }
    if reader.peek().is_some() {
        return Err(bad_format(
            "the body has lines after the last section, or a section of a path no reins-file \
             line lists",
        ));
    }
    Ok(Strict {
        base_revision: header["base_revision"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        revision: header["revision"].as_str().unwrap_or_default().to_owned(),
        files,
    })
}

// ----------------------------------------------------------------------------------------
// Steps 5 to 8: checks and application in memory
// ----------------------------------------------------------------------------------------

/// The state of a path: its digest and kind, or `None` when it is absent.
fn state(node: Option<&Node>) -> Option<Side> {
    node.map(|node| Side {
        hex: fsutil::sha256_hex(&node.content),
        kind: node.kind,
    })
}

/// Content split into lines at line feeds, and whether it ends with one.
fn split(content: &[u8]) -> (Vec<&[u8]>, bool) {
    if content.is_empty() {
        return (Vec::new(), true);
    }
    let newline = content.ends_with(b"\n");
    let body = if newline {
        &content[..content.len() - 1]
    } else {
        content
    };
    (body.split(|byte| *byte == b'\n').collect(), newline)
}

fn join(lines: &[&[u8]], newline: bool) -> Vec<u8> {
    if lines.is_empty() {
        return Vec::new();
    }
    let mut out = lines.join(&b'\n');
    if newline {
        out.push(b'\n');
    }
    out
}

/// Step 6 for a text patch: hunks at exactly their stated positions, no fuzz, no offset.
fn patch_text(old: &[u8], hunks: &[Hunk]) -> Result<Vec<u8>, ErrorObject> {
    let (lines, mut newline) = split(old);
    let mut out: Vec<&[u8]> = Vec::new();
    let mut done = 0;
    for hunk in hunks {
        let start = if hunk.old_count > 0 {
            hunk.old_start - 1
        } else {
            hunk.old_start
        };
        if start < done || start + hunk.old_count > lines.len() {
            return Err(bad_format(
                "a hunk overlaps the one before it or lies beyond the end of the file",
            ));
        }
        let expected = hunk
            .lines
            .iter()
            .filter(|(tag, _)| *tag != b'+')
            .map(|(_, text)| text.as_slice());
        if !lines[start..start + hunk.old_count]
            .iter()
            .copied()
            .eq(expected)
        {
            return Err(bad_format(
                "a hunk's context or removed lines do not match at its stated position",
            ));
        }
        let reaches_end = start + hunk.old_count == lines.len();
        if hunk.old_end && !(reaches_end && hunk.old_count > 0) {
            return Err(bad_format(
                "a no-newline marker on a line that is not the last line of the old content",
            ));
        }
        if reaches_end && hunk.old_count > 0 && hunk.old_end == newline {
            return Err(bad_format(
                "a hunk disagrees with the old content about its final line feed",
            ));
        }
        if hunk.new_end && !reaches_end {
            return Err(bad_format(
                "a no-newline marker on a line that is not the last line of the new content",
            ));
        }
        out.extend_from_slice(&lines[done..start]);
        out.extend(
            hunk.lines
                .iter()
                .filter(|(tag, _)| *tag != b'-')
                .map(|(_, text)| text.as_slice()),
        );
        done = start + hunk.old_count;
        if reaches_end {
            newline = !hunk.new_end;
        }
    }
    out.extend_from_slice(&lines[done..]);
    Ok(join(&out, newline))
}

/// Step 6 for one path, from its current state (already checked against its base).
fn apply_sections(
    mut node: Option<Node>,
    sections: &[Section],
) -> Result<Option<Node>, ErrorObject> {
    for section in sections {
        let old = node
            .as_ref()
            .map_or(&[][..], |node| node.content.as_slice());
        let new = match &section.body {
            None => old.to_vec(),
            Some(Body::Text(hunks)) => patch_text(old, hunks)?,
            Some(Body::Binary { after, before }) => {
                if before.as_slice() != old {
                    return Err(bad_format(
                        "the reverse binary literal is not the content before",
                    ));
                }
                after.clone()
            }
        };
        node = match section.op {
            Op::Delete(_) if !new.is_empty() => {
                return Err(bad_format("a deletion leaves content behind"))
            }
            Op::Delete(_) => None,
            Op::Create(kind) | Op::Modify(_, kind) => Some(Node { kind, content: new }),
        };
    }
    Ok(node)
}

/// Why the target of a link the diff writes at `path` leaves the root or names `.git` or one of
/// its aliases (step 8).
fn link_problem(path: &str, target: &[u8]) -> Option<&'static str> {
    let Ok(text) = std::str::from_utf8(target) else {
        return Some("would become a link whose target is not UTF-8");
    };
    if text.contains('\0') {
        return Some("would become a link whose target contains a NUL byte");
    }
    if text.is_empty() || text.starts_with('/') {
        return Some("would become a link with an empty or absolute target");
    }
    let mut depth = path.split('/').count() - 1;
    for segment in text.split('/') {
        match segment {
            "" | "." => {}
            ".." if depth == 0 => {
                return Some("would become a link that leads outside the directory")
            }
            ".." => depth -= 1,
            _ if crate::path::is_git_alias(segment) => {
                return Some("would become a link into .git")
            }
            _ => depth += 1,
        }
    }
    None
}

impl Strict {
    /// The same diff in reverse: from the result back to the base.
    pub(crate) fn reversed(&self) -> Result<Strict, ErrorObject> {
        let mut files = Vec::with_capacity(self.files.len());
        for file in &self.files {
            let mut sections = Vec::with_capacity(file.sections.len());
            for section in file.sections.iter().rev() {
                let op = match section.op {
                    Op::Create(kind) => Op::Delete(kind),
                    Op::Delete(kind) => Op::Create(kind),
                    Op::Modify(from, to) => Op::Modify(to, from),
                };
                let body = match &section.body {
                    None => None,
                    Some(Body::Binary { after, before }) => Some(Body::Binary {
                        after: before.clone(),
                        before: after.clone(),
                    }),
                    Some(Body::Text(hunks)) => {
                        let mut reversed = Vec::with_capacity(hunks.len());
                        for hunk in hunks {
                            if hunk.new_count > 0 && hunk.new_start == 0 {
                                return Err(bad_format(
                                    "a hunk that adds or keeps lines starts at line 0",
                                ));
                            }
                            reversed.push(Hunk {
                                old_start: hunk.new_start,
                                old_count: hunk.new_count,
                                new_start: hunk.old_start,
                                new_count: hunk.old_count,
                                lines: hunk
                                    .lines
                                    .iter()
                                    .map(|(tag, text)| {
                                        let tag = match tag {
                                            b'-' => b'+',
                                            b'+' => b'-',
                                            other => *other,
                                        };
                                        (tag, text.clone())
                                    })
                                    .collect(),
                                old_end: hunk.new_end,
                                new_end: hunk.old_end,
                            });
                        }
                        Some(Body::Text(reversed))
                    }
                };
                sections.push(Section { op, body });
            }
            files.push(File {
                path: file.path.clone(),
                base: file.result.clone(),
                result: file.base.clone(),
                sections,
            });
        }
        Ok(Strict {
            base_revision: self.revision.clone(),
            revision: self.base_revision.clone(),
            files,
        })
    }

    /// Step 5: `stale_revision` listing every path whose state is not its base.
    pub(crate) fn check_base(
        &self,
        current: &BTreeMap<String, Option<Node>>,
    ) -> Result<(), ErrorObject> {
        let differ: Vec<String> = self
            .files
            .iter()
            .filter(|file| state(current.get(&file.path).and_then(Option::as_ref)) != file.base)
            .map(|file| file.path.clone())
            .collect();
        if differ.is_empty() {
            Ok(())
        } else {
            Err(stale(differ, &self.base_revision))
        }
    }

    /// Steps 6 to 8: the new state of every path, from the current states (read by step 4 and
    /// checked by step 5).
    pub(crate) fn apply(
        &self,
        current: &BTreeMap<String, Option<Node>>,
    ) -> Result<BTreeMap<String, Option<Node>>, ErrorObject> {
        let mut new = BTreeMap::new();
        for file in &self.files {
            let before = current.get(&file.path).cloned().flatten();
            new.insert(file.path.clone(), apply_sections(before, &file.sections)?);
        }
        for file in &self.files {
            if state(new[&file.path].as_ref()) != file.result {
                return Err(digest_mismatch(&file.path));
            }
        }
        // Step 8. The current tree has no file or link above a path of the diff (step 4), so a
        // prefix of the after-tree that is one comes from the diff itself.
        let written: HashSet<&str> = new
            .iter()
            .filter(|(_, node)| node.is_some())
            .map(|(path, _)| path.as_str())
            .collect();
        for (path, node) in &new {
            let Some(node) = node else { continue };
            let mut prefix = path.as_str();
            while let Some((parent, _)) = prefix.rsplit_once('/') {
                if written.contains(parent) {
                    return Err(bad_path(
                        path,
                        "lies beneath a file or a link of the result",
                    ));
                }
                prefix = parent;
            }
            if node.kind == Kind::Link {
                if let Some(problem) = link_problem(path, &node.content) {
                    return Err(bad_path(path, problem));
                }
            }
        }
        Ok(new)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_follow_step_2() {
        for good in [
            "a",
            "a/b.txt",
            "dir/.gitignore",
            "na\u{ef}ve",
            "a b/c",
            ".github/x",
        ] {
            assert_eq!(path_problem(good), None, "{good}");
        }
        for bad in [
            "",
            "/a",
            "C:x",
            "a\\b",
            "a\tb",
            "a\u{85}",
            "a\u{2028}b",
            "a ",
            "a\u{3000}",
            "a//b",
            "./a",
            "a/..",
            "a/.",
            ".git/x",
            "x/.GIT",
            "a/",
        ] {
            assert!(path_problem(bad).is_some(), "{bad:?}");
        }
    }

    /// Review finding S8P2-SPEC-01: every name a walk lets into a tree
    /// ([`crate::path::representable`], with `.git` aliases left out by the walk) passes step 2,
    /// so the producer never writes a path that the appliers refuse with `bad_path`.
    #[test]
    fn representable_names_pass_step_2() {
        for name in [
            "a",
            "c:notes.txt",
            "Z:",
            "c:dir/x",
            "dir/c:x",
            "ab:c",
            "a\\b",
            "a\u{85}",
            "a\u{2028}",
            "a\u{3000}",
            "a ",
            "na\u{ef}ve/\u{65e5}.txt",
        ] {
            if crate::path::representable(name) && !crate::path::in_git_dir(name) {
                assert_eq!(path_problem(name), None, "{name:?}");
            }
        }
        assert!(!crate::path::representable("c:notes.txt"));
    }

    #[test]
    fn link_targets_stay_inside() {
        assert_eq!(link_problem("a/b", b"../c"), None);
        assert_eq!(link_problem("a/b", b"./../c/./d"), None);
        assert!(link_problem("a/b", b"../../c").is_some());
        assert!(link_problem("a", b"/etc").is_some());
        assert!(link_problem("a", b"").is_some());
        assert!(link_problem("a", b"x/.Git/config").is_some());
        assert!(link_problem("a", &[0xff]).is_some());
    }

    /// Every form of a `.git` alias (section 5.6, step 2, revision 1.4).
    const GIT_ALIASES: [&str; 12] = [
        ".git",
        ".GIT",
        ".git.",
        ".git. .",
        ".git ",
        ".git:x",
        ".GiT::$INDEX_ALLOCATION",
        "git~1",
        "GIT~12",
        ".g\u{200c}it",
        "\u{feff}.git",
        "\u{206a}.Gi\u{202e}t\u{200f}",
    ];

    /// Names that are not aliases of `.git`.
    const NOT_ALIASES: [&str; 9] = [
        ".github",
        ".gitignore",
        "git",
        "git~",
        "git~a",
        "git~1x",
        "x.git",
        "a:.git",
        ".g\u{200b}it",
    ];

    /// Step 2 refuses a segment that is `.git` or an alias of it, in any position of the path,
    /// with its own reason; other names pass.
    #[test]
    fn paths_with_a_git_alias_break_step_2() {
        for alias in GIT_ALIASES {
            for path in [
                alias.to_owned(),
                format!("{alias}/config"),
                format!("sub/{alias}/hooks/x"),
            ] {
                if path.ends_with(' ') {
                    assert_eq!(path_problem(&path), Some("ends with white space"));
                    continue;
                }
                assert_eq!(
                    path_problem(&path),
                    Some("has a `.git` segment, or one that NTFS or HFS+ reads as `.git`"),
                    "{path:?}"
                );
            }
        }
        for name in NOT_ALIASES {
            assert_eq!(path_problem(&format!("sub/{name}/x")), None, "{name:?}");
        }
    }

    /// Step 8 refuses a link whose target has a segment that is `.git` or an alias of it, and a
    /// target that holds a NUL byte.
    #[test]
    fn link_targets_with_a_git_alias_or_a_nul_break_step_8() {
        for alias in GIT_ALIASES {
            for target in [
                alias.to_owned(),
                format!("{alias}/config"),
                format!("../{alias}/hooks"),
                format!("x/./{alias}"),
            ] {
                assert_eq!(
                    link_problem("dir/lnk", target.as_bytes()),
                    Some("would become a link into .git"),
                    "{target:?}"
                );
            }
        }
        for name in NOT_ALIASES {
            assert_eq!(link_problem("dir/lnk", name.as_bytes()), None, "{name:?}");
        }
        for target in [&b"a\0b"[..], b"\0", b"x/\0/y", b"../\0"] {
            assert_eq!(
                link_problem("dir/lnk", target),
                Some("would become a link whose target contains a NUL byte"),
                "{target:?}"
            );
        }
    }

    /// The diff that turns `old` into `new`, as the producer writes it.
    fn produced(old: &[(&str, Kind, &[u8])], new: &[(&str, Kind, &[u8])]) -> String {
        let tree = |files: &[(&str, Kind, &[u8])]| {
            files
                .iter()
                .map(|(path, kind, content)| {
                    (
                        (*path).to_owned(),
                        Node {
                            kind: *kind,
                            content: content.to_vec(),
                        },
                    )
                })
                .collect::<BTreeMap<String, Node>>()
        };
        crate::vdiff::produce(&tree(old), &tree(new), Some("rev_a"), Some("rev_b"))
            .unwrap()
            .0
    }

    /// The reason and `data.file` of a refusal.
    fn refused(error: &ErrorObject) -> (&str, &str) {
        assert_eq!(error.code, ErrorCode::ValidationFailed, "{error:?}");
        assert_eq!(error.data_member("stage"), Some(&Value::from("input")));
        (
            error
                .data_member("reason")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            error
                .data_member("file")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        )
    }

    /// A path with a `.git` alias is refused while the diff is read (step 2), with `bad_path`
    /// and the path: before its sections are read (a body that breaks step 3 does not matter)
    /// and before any state is read, so a stale base never shows.
    #[test]
    fn a_path_with_a_git_alias_is_refused_while_the_diff_is_read() {
        for alias in GIT_ALIASES.iter().filter(|alias| !alias.ends_with(' ')) {
            let path = format!("{alias}/hooks/pre-commit");
            let text = produced(
                &[("README.md", Kind::File, b"a\n")],
                &[
                    ("README.md", Kind::File, b"a\n"),
                    (path.as_str(), Kind::Exec, b"#!/bin/sh\n"),
                ],
            );
            let error = parse(&text).unwrap_err();
            assert_eq!(refused(&error), ("bad_path", path.as_str()), "{text}");
            // Without its body, the same diff still fails at step 2, not at step 3.
            let head = &text[..text.find("\n\n").unwrap() + 2];
            let error = parse(head).unwrap_err();
            assert_eq!(refused(&error), ("bad_path", path.as_str()), "{head:?}");
        }
        // The first path that breaks step 2 is named, in order.
        let text = produced(
            &[],
            &[
                ("GIT~1/x", Kind::File, b"x\n"),
                (".git./y", Kind::File, b"y\n"),
            ],
        );
        assert_eq!(refused(&parse(&text).unwrap_err()), ("bad_path", ".git./y"));
    }

    /// A link whose target is or passes through a `.git` alias, or holds a NUL byte, is refused
    /// at step 8, with `bad_path` and the link's path, after its content was computed (steps 6
    /// and 7) and before anything is written.
    #[test]
    fn a_link_into_a_git_alias_or_with_a_nul_is_refused_at_step_8() {
        let mut targets: Vec<Vec<u8>> = GIT_ALIASES
            .iter()
            .map(|alias| format!("../{alias}/hooks").into_bytes())
            .collect();
        targets.push(b"README\0.md".to_vec());
        for target in targets {
            let text = produced(
                &[("README.md", Kind::File, b"a\n")],
                &[
                    ("README.md", Kind::File, b"a\n"),
                    ("dir/lnk", Kind::Link, &target),
                ],
            );
            let strict = parse(&text).unwrap();
            let current: BTreeMap<String, Option<Node>> =
                [("dir/lnk".to_owned(), None)].into_iter().collect();
            strict.check_base(&current).unwrap();
            let error = strict.apply(&current).unwrap_err();
            assert_eq!(refused(&error), ("bad_path", "dir/lnk"), "{target:?}");
        }
    }

    #[test]
    fn json_lines_refuse_repeated_and_missing_members() {
        assert!(json_line(r#"{"a":1,"b":2}"#, &["b", "a"]).is_ok());
        assert!(json_line(r#"{"a":1,"a":2}"#, &["a"]).is_err());
        assert!(json_line(r#"{"a":1}"#, &["a", "b"]).is_err());
        assert!(json_line(r#"[1]"#, &["a"]).is_err());
        assert!(json_line(r#"{"a":1} x"#, &["a"]).is_err());
    }

    #[test]
    fn hunk_headers_need_all_four_numbers() {
        assert_eq!(hunk_header("@@ -1,2 +3,4 @@"), Some([1, 2, 3, 4]));
        assert_eq!(hunk_header("@@ -1 +1 @@"), None);
        assert_eq!(hunk_header("@@ -01,2 +3,4 @@"), None);
        assert_eq!(hunk_header("@@ -1,2 +3,4 @@ fn"), None);
    }

    #[test]
    fn adler32_matches_the_reference() {
        assert_eq!(adler32(b"Wikipedia"), 0x11E6_0398);
        let long = vec![0xffu8; 100_000];
        let (mut a, mut b) = (1u64, 0u64);
        for byte in &long {
            a = (a + u64::from(*byte)) % 65521;
            b = (b + a) % 65521;
        }
        assert_eq!(u64::from(adler32(&long)), (b << 16) | a);
    }
}
