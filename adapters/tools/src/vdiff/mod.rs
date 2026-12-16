//! Unified diffs in git's format: parsing, applying, reversing and producing them, including
//! file modes, symbolic links and binary files.
//!
//! Text hunks follow the same rules as `reins_core::diff` (exact context, a hunk may be found at
//! another line than its header says, `\ No newline at end of file`), but work on bytes, so a
//! file that is not entirely UTF-8 can still be patched where the patch's lines match. Binary
//! content travels as git binary patches (base85 of uncompressed zlib streams). A diff produced
//! by this crate starts with *verification lines* that git, `patch` and `reins_core::diff` all
//! ignore:
//!
//! ```text
//! reins-diff: {"version":1,"base_revision":"rev_…","revision":"rev_…"}
//! reins-file: {"path":"src/lib.rs","base":"sha256:…","result":"sha256:…","base_mode":"100644","result_mode":"100644"}
//! ```
//!
//! one `reins-file` line per path: the digest the path must have before (`null`: must not
//! exist) and the digest it has after, and its git modes. They make the diff *verified*: it can
//! be applied only where every base digest holds, and the result is checked digest by digest.

pub(crate) mod encode;

use std::collections::BTreeMap;

use reins_core::diff::{Hunk, HunkLine};
use reins_protocol::common::{ChangeKind, FileChange};
use serde_json::{json, Value};

use crate::fsutil::{is_text, sha256_hex};
use crate::objects::Kind;
use crate::path::normalize;

/// One file's content as a diff sees it: its kind and bytes (the target, for a link).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Node {
    /// File, executable file or link.
    pub kind: Kind,
    /// The bytes.
    pub content: Vec<u8>,
}

/// Paths a diff touches, with their state: `None` for absent.
pub type Tree = BTreeMap<String, Option<Node>>;

/// The change of one section.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Body {
    /// No content change (a mode change, or an empty file created or deleted).
    Empty,
    /// Text hunks.
    Text(Vec<Hunk>),
    /// The complete new content, and the complete old content when the diff carries it.
    Binary {
        /// Content after.
        forward: Vec<u8>,
        /// Content before.
        reverse: Option<Vec<u8>>,
    },
}

/// One file section of a diff.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Section {
    /// The path before; `None` when the file is created.
    pub old_path: Option<String>,
    /// The path after; `None` when the file is deleted.
    pub new_path: Option<String>,
    /// The mode before, when the diff states it.
    pub old_kind: Option<Kind>,
    /// The mode after, when the diff states it.
    pub new_kind: Option<Kind>,
    /// The content change.
    pub body: Body,
}

impl Section {
    /// The path the section is about: the new one, or the old one for a deletion.
    pub fn path(&self) -> &str {
        self.new_path
            .as_deref()
            .or(self.old_path.as_deref())
            .unwrap_or("")
    }
}

/// A verification line for one path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileMeta {
    /// The path.
    pub path: String,
    /// SHA-256 (hexadecimal) before; `None`: must not exist.
    pub base: Option<String>,
    /// SHA-256 (hexadecimal) after; `None`: does not exist after.
    pub result: Option<String>,
    /// Kind before.
    pub base_kind: Option<Kind>,
    /// Kind after.
    pub result_kind: Option<Kind>,
}

/// The verification lines of a diff.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Meta {
    /// Revision the diff starts from.
    pub base_revision: Option<String>,
    /// Revision it leads to.
    pub revision: Option<String>,
    /// One entry per path.
    pub files: Vec<FileMeta>,
}

/// A parsed diff.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Parsed {
    /// The verification lines, when the diff has them.
    pub meta: Option<Meta>,
    /// The file sections, in order.
    pub sections: Vec<Section>,
}

impl Parsed {
    /// Every path the diff touches (both sides of a rename), in order of appearance.
    pub fn paths(&self) -> Vec<String> {
        let mut paths: Vec<String> = Vec::new();
        for section in &self.sections {
            for path in [&section.old_path, &section.new_path].into_iter().flatten() {
                if !paths.contains(path) {
                    paths.push(path.clone());
                }
            }
        }
        paths
    }

    /// The diff that undoes this one. Binary sections need their reverse content.
    pub fn reversed(&self) -> Result<Parsed, String> {
        let mut sections = Vec::new();
        for section in self.sections.iter().rev() {
            let body = match &section.body {
                Body::Empty => Body::Empty,
                Body::Text(hunks) => Body::Text(hunks.iter().map(reverse_hunk).collect()),
                Body::Binary { forward, reverse } => Body::Binary {
                    forward: reverse.clone().ok_or_else(|| {
                        format!(
                            "the binary change of {} does not carry the old content",
                            section.path()
                        )
                    })?,
                    reverse: Some(forward.clone()),
                },
            };
            sections.push(Section {
                old_path: section.new_path.clone(),
                new_path: section.old_path.clone(),
                old_kind: section.new_kind,
                new_kind: section.old_kind,
                body,
            });
        }
        let meta = self.meta.as_ref().map(|meta| Meta {
            base_revision: meta.revision.clone(),
            revision: meta.base_revision.clone(),
            files: meta
                .files
                .iter()
                .map(|file| FileMeta {
                    path: file.path.clone(),
                    base: file.result.clone(),
                    result: file.base.clone(),
                    base_kind: file.result_kind,
                    result_kind: file.base_kind,
                })
                .collect(),
        });
        Ok(Parsed { meta, sections })
    }

    /// The files the diff touches, as the protocol lists them.
    pub fn changes(&self) -> Vec<FileChange> {
        let mut changes: Vec<FileChange> = Vec::new();
        for section in &self.sections {
            let change = match (&section.old_path, &section.new_path) {
                (None, Some(new)) => FileChange {
                    path: new.clone(),
                    change: ChangeKind::Added,
                    from: None,
                },
                (Some(old), None) => FileChange {
                    path: old.clone(),
                    change: ChangeKind::Deleted,
                    from: None,
                },
                (Some(old), Some(new)) if old != new => FileChange {
                    path: new.clone(),
                    change: ChangeKind::Renamed,
                    from: Some(old.clone()),
                },
                _ => FileChange {
                    path: section.path().to_owned(),
                    change: ChangeKind::Modified,
                    from: None,
                },
            };
            // A type change is two sections of one path: report it once, as a modification.
            if let Some(existing) = changes.iter_mut().find(|known| known.path == change.path) {
                existing.change = ChangeKind::Modified;
                existing.from = None;
                continue;
            }
            changes.push(change);
        }
        changes
    }
}

fn reverse_hunk(hunk: &Hunk) -> Hunk {
    Hunk {
        old_start: hunk.new_start,
        new_start: hunk.old_start,
        lines: hunk
            .lines
            .iter()
            .map(|line| match line {
                HunkLine::Context(text) => HunkLine::Context(text.clone()),
                HunkLine::Removed(text) => HunkLine::Added(text.clone()),
                HunkLine::Added(text) => HunkLine::Removed(text.clone()),
            })
            .collect(),
        old_no_newline: hunk.new_no_newline,
        new_no_newline: hunk.old_no_newline,
    }
}

// ----------------------------------------------------------------------------------------
// Parsing
// ----------------------------------------------------------------------------------------

/// A name in double quotes as git writes names with unusual characters (C escapes, octal
/// bytes): the unquoted name and the text after the closing quote. `None` when `text` does not
/// start with a well-formed quoted name.
fn quoted(text: &str) -> Option<(String, &str)> {
    let bytes = text.as_bytes();
    if bytes.first() != Some(&b'"') {
        return None;
    }
    let mut out = Vec::new();
    let mut index = 1;
    while index < bytes.len() {
        match bytes[index] {
            b'"' => {
                let name = String::from_utf8(out).ok()?;
                return Some((name, &text[index + 1..]));
            }
            b'\\' => {
                index += 1;
                let escaped = *bytes.get(index)?;
                let byte = match escaped {
                    b'a' => 0x07,
                    b'b' => 0x08,
                    b't' => b'\t',
                    b'n' => b'\n',
                    b'v' => 0x0b,
                    b'f' => 0x0c,
                    b'r' => b'\r',
                    b'"' | b'\\' => escaped,
                    b'0'..=b'3' => {
                        let digits = text.get(index..index + 3)?;
                        index += 2;
                        u8::from_str_radix(digits, 8).ok()?
                    }
                    _ => return None,
                };
                out.push(byte);
            }
            byte => out.push(byte),
        }
        index += 1;
    }
    None
}

/// A name of a `---`/`+++`/`rename` line: plain, or quoted.
fn unquote(raw: &str) -> Result<String, String> {
    if raw.starts_with('"') {
        return quoted(raw)
            .map(|(name, _)| name)
            .ok_or_else(|| format!("bad quoted path name {raw}"));
    }
    Ok(raw.to_owned())
}

fn path_of(raw: &str) -> Result<Option<String>, String> {
    let raw = if raw.starts_with('"') {
        unquote(raw)?
    } else {
        raw.split('\t').next().unwrap_or(raw).trim_end().to_owned()
    };
    if raw == "/dev/null" {
        return Ok(None);
    }
    let stripped = raw
        .strip_prefix("a/")
        .or_else(|| raw.strip_prefix("b/"))
        .unwrap_or(&raw);
    normalize(stripped)
        .map(Some)
        .map_err(|reason| format!("the path {stripped:?} {reason}"))
}

fn plain_path(raw: &str) -> Result<String, String> {
    let raw = unquote(raw)?;
    normalize(&raw).map_err(|reason| format!("the path {raw:?} {reason}"))
}

/// `a/P b/P` of a `diff --git` line, when both names are equal.
fn git_names(rest: &str) -> Option<String> {
    if rest.contains('"') {
        // Either name may be quoted.
        let (first, second) = match quoted(rest) {
            Some((first, remainder)) => (first, remainder.strip_prefix(' ')?.to_owned()),
            None => {
                let at = rest.find(" \"")?;
                (rest[..at].to_owned(), rest[at + 1..].to_owned())
            }
        };
        let second = match quoted(&second) {
            Some((name, "")) => name,
            Some(_) => return None,
            None => second,
        };
        let (first, second) = (first.strip_prefix("a/")?, second.strip_prefix("b/")?);
        return (first == second).then(|| first.to_owned());
    }
    let length = rest.len();
    if length < 7 || !(length - 5).is_multiple_of(2) || !rest.starts_with("a/") {
        return None;
    }
    let half = (length - 5) / 2;
    let (first, second) = (rest.get(2..2 + half)?, rest.get(2 + half + 3..)?);
    (rest.get(2 + half..2 + half + 3)? == " b/" && first == second).then(|| first.to_owned())
}

fn mode(text: &str) -> Result<Kind, String> {
    Kind::from_mode(text.trim()).ok_or_else(|| format!("the file mode {text:?} is not supported"))
}

fn range(text: &str) -> Result<(usize, usize), String> {
    let (start, length) = text.split_once(',').unwrap_or((text, "1"));
    let parse = |value: &str| {
        value
            .parse::<usize>()
            .map_err(|_| format!("bad hunk range {text:?}"))
    };
    Ok((parse(start)?, parse(length)?))
}

fn parse_hunks(lines: &[&str], index: &mut usize) -> Result<Vec<Hunk>, String> {
    let mut hunks = Vec::new();
    while *index < lines.len() {
        let Some(header) = lines[*index].strip_prefix("@@ -") else {
            break;
        };
        let (ranges, _) = header
            .split_once(" @@")
            .ok_or_else(|| format!("line {}: bad hunk header", *index + 1))?;
        let (old_range, new_range) = ranges
            .split_once(" +")
            .ok_or_else(|| format!("line {}: bad hunk header", *index + 1))?;
        let (old_start, mut old_left) = range(old_range)?;
        let (new_start, mut new_left) = range(new_range)?;
        let mut hunk = Hunk {
            old_start,
            new_start,
            lines: Vec::new(),
            old_no_newline: false,
            new_no_newline: false,
        };
        *index += 1;
        while *index < lines.len()
            && (old_left > 0 || new_left > 0 || lines[*index].starts_with('\\'))
        {
            let line = lines[*index];
            if line.starts_with('\\') {
                match hunk.lines.last() {
                    Some(HunkLine::Context(_)) => {
                        hunk.old_no_newline = true;
                        hunk.new_no_newline = true;
                    }
                    Some(HunkLine::Removed(_)) => hunk.old_no_newline = true,
                    Some(HunkLine::Added(_)) => hunk.new_no_newline = true,
                    None => return Err(format!("line {}: marker without a line", *index + 1)),
                }
                *index += 1;
                continue;
            }
            let (kind, content) = line.split_at(line.len().min(1));
            match kind {
                " " | "" if old_left > 0 && new_left > 0 => {
                    hunk.lines.push(HunkLine::Context(content.to_owned()));
                    old_left -= 1;
                    new_left -= 1;
                }
                "-" if old_left > 0 => {
                    hunk.lines.push(HunkLine::Removed(content.to_owned()));
                    old_left -= 1;
                }
                "+" if new_left > 0 => {
                    hunk.lines.push(HunkLine::Added(content.to_owned()));
                    new_left -= 1;
                }
                _ => return Err(format!("line {}: unexpected line in hunk", *index + 1)),
            }
            *index += 1;
        }
        if old_left > 0 || new_left > 0 {
            return Err("a hunk is shorter than its header says".to_owned());
        }
        hunks.push(hunk);
    }
    Ok(hunks)
}

fn parse_binary_hunk(lines: &[&str], index: &mut usize) -> Result<Vec<u8>, String> {
    let header = lines.get(*index).copied().unwrap_or("");
    let size = if let Some(size) = header.strip_prefix("literal ") {
        size
    } else if header.starts_with("delta ") {
        return Err("binary delta hunks are not supported; only literal hunks".to_owned());
    } else {
        return Err(format!("line {}: expected a binary hunk", *index + 1));
    };
    let size: usize = size
        .trim()
        .parse()
        .map_err(|_| format!("line {}: bad binary size", *index + 1))?;
    *index += 1;
    let mut stream = Vec::new();
    while *index < lines.len() && !lines[*index].is_empty() {
        stream.extend(encode::base85_line(lines[*index])?);
        *index += 1;
    }
    // The empty line that ends the hunk.
    *index += 1;
    let data = encode::zlib_unstored(&stream)?;
    if data.len() != size {
        return Err(format!(
            "a binary hunk holds {} bytes, its header says {size}",
            data.len()
        ));
    }
    Ok(data)
}

fn file_meta(text: &str) -> Result<FileMeta, String> {
    let value: Value =
        serde_json::from_str(text).map_err(|error| format!("bad reins-file line: {error}"))?;
    let digest = |member: &str| -> Result<Option<String>, String> {
        match &value[member] {
            Value::Null => Ok(None),
            Value::String(text) => text
                .strip_prefix("sha256:")
                .filter(|hex| hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
                .map(|hex| Some(hex.to_ascii_lowercase()))
                .ok_or_else(|| format!("bad digest {text:?} in a reins-file line")),
            _ => Err(format!("bad {member} in a reins-file line")),
        }
    };
    let kind = |member: &str| -> Result<Option<Kind>, String> {
        match &value[member] {
            Value::Null => Ok(None),
            Value::String(text) => mode(text).map(Some),
            _ => Err(format!("bad {member} in a reins-file line")),
        }
    };
    let path = value["path"]
        .as_str()
        .ok_or("a reins-file line has no path")?;
    Ok(FileMeta {
        path: plain_path(path)?,
        base: digest("base")?,
        result: digest("result")?,
        base_kind: kind("base_mode")?,
        result_kind: kind("result_mode")?,
    })
}

/// Parse a unified diff (plain, git-extended, or produced by this crate). Lines outside file
/// sections are ignored. Paths are normalized and must stay inside a workspace.
pub fn parse(text: &str) -> Result<Parsed, String> {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut parsed = Parsed::default();
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index].strip_suffix('\r').unwrap_or(lines[index]);
        if let Some(rest) = line.strip_prefix("reins-diff: ") {
            let value: Value = serde_json::from_str(rest)
                .map_err(|error| format!("bad reins-diff line: {error}"))?;
            if value["version"] != json!(1) {
                return Err("unsupported reins-diff version".to_owned());
            }
            let meta = parsed.meta.get_or_insert_with(Meta::default);
            meta.base_revision = value["base_revision"].as_str().map(str::to_owned);
            meta.revision = value["revision"].as_str().map(str::to_owned);
            index += 1;
        } else if let Some(rest) = line.strip_prefix("reins-file: ") {
            let file = file_meta(rest)?;
            parsed
                .meta
                .get_or_insert_with(Meta::default)
                .files
                .push(file);
            index += 1;
        } else if let Some(rest) = line.strip_prefix("diff --git ") {
            index += 1;
            let section = git_section(rest, &lines, &mut index)?;
            parsed.sections.push(section);
        } else if line.starts_with("--- ")
            && lines
                .get(index + 1)
                .is_some_and(|next| next.starts_with("+++ "))
        {
            let old_path = path_of(&lines[index][4..])?;
            let new_path = path_of(&lines[index + 1][4..])?;
            if old_path.is_none() && new_path.is_none() {
                return Err(format!("line {}: both paths are /dev/null", index + 1));
            }
            index += 2;
            let hunks = parse_hunks(&lines, &mut index)?;
            parsed.sections.push(Section {
                old_path,
                new_path,
                old_kind: None,
                new_kind: None,
                body: Body::Text(hunks),
            });
        } else {
            index += 1;
        }
    }
    if parsed.sections.is_empty()
        && parsed
            .meta
            .as_ref()
            .is_none_or(|meta| meta.files.is_empty())
    {
        return Err("the text contains no file change".to_owned());
    }
    if let Some(meta) = &parsed.meta {
        for path in parsed.paths() {
            if !meta.files.iter().any(|file| file.path == path) {
                return Err(format!(
                    "the diff changes {path}, which its reins-file lines do not list"
                ));
            }
        }
    }
    Ok(parsed)
}

fn git_section(names: &str, lines: &[&str], index: &mut usize) -> Result<Section, String> {
    let same = git_names(names);
    let (mut old_kind, mut new_kind) = (None, None);
    let (mut created, mut deleted) = (false, false);
    let (mut rename_from, mut rename_to) = (None, None);
    let mut body = Body::Empty;
    let mut headers: Option<(Option<String>, Option<String>)> = None;
    while *index < lines.len() {
        let line = lines[*index];
        if let Some(text) = line.strip_prefix("old mode ") {
            old_kind = Some(mode(text)?);
        } else if let Some(text) = line.strip_prefix("new mode ") {
            new_kind = Some(mode(text)?);
        } else if let Some(text) = line.strip_prefix("deleted file mode ") {
            old_kind = Some(mode(text)?);
            deleted = true;
        } else if let Some(text) = line.strip_prefix("new file mode ") {
            new_kind = Some(mode(text)?);
            created = true;
        } else if let Some(text) = line.strip_prefix("index ") {
            if let Some((_, kind)) = text.split_once(' ') {
                let kind = mode(kind)?;
                old_kind.get_or_insert(kind);
                new_kind.get_or_insert(kind);
            }
        } else if line.starts_with("similarity index ") || line.starts_with("dissimilarity index ")
        {
        } else if let Some(path) = line.strip_prefix("rename from ") {
            rename_from = Some(plain_path(path)?);
        } else if let Some(path) = line.strip_prefix("rename to ") {
            rename_to = Some(plain_path(path)?);
        } else if line.starts_with("copy from ") || line.starts_with("copy to ") {
            return Err("copies are not supported".to_owned());
        } else if line.starts_with("Binary files ") {
            return Err(format!(
                "line {}: the diff leaves out the content of a binary file",
                *index + 1
            ));
        } else if line == "GIT binary patch" {
            *index += 1;
            let forward = parse_binary_hunk(lines, index)?;
            let reverse = match lines.get(*index) {
                Some(next) if next.starts_with("literal ") || next.starts_with("delta ") => {
                    Some(parse_binary_hunk(lines, index)?)
                }
                _ => None,
            };
            body = Body::Binary { forward, reverse };
            break;
        } else if line.starts_with("--- ")
            && lines
                .get(*index + 1)
                .is_some_and(|next| next.starts_with("+++ "))
        {
            headers = Some((path_of(&line[4..])?, path_of(&lines[*index + 1][4..])?));
            *index += 2;
            body = Body::Text(parse_hunks(lines, index)?);
            break;
        } else {
            break;
        }
        *index += 1;
    }
    let named = |what: &str| -> Result<String, String> {
        match &same {
            Some(path) => plain_path(path),
            None => Err(format!(
                "cannot tell the {what} file name from \"diff --git {names}\""
            )),
        }
    };
    let (old_path, new_path) = match headers {
        Some((old, new)) => (old, new),
        None if rename_from.is_some() || rename_to.is_some() => (
            Some(rename_from.ok_or("a rename without `rename from`")?),
            Some(rename_to.ok_or("a rename without `rename to`")?),
        ),
        None if created => (None, Some(named("new")?)),
        None if deleted => (Some(named("old")?), None),
        None => {
            let path = named("changed")?;
            (Some(path.clone()), Some(path))
        }
    };
    if old_path.is_none() && new_path.is_none() {
        return Err("both paths are /dev/null".to_owned());
    }
    Ok(Section {
        old_path,
        new_path,
        old_kind,
        new_kind,
        body,
    })
}

// ----------------------------------------------------------------------------------------
// Applying
// ----------------------------------------------------------------------------------------

struct Lines {
    lines: Vec<Vec<u8>>,
    newline_at_end: bool,
}

fn split(content: &[u8]) -> Lines {
    if content.is_empty() {
        return Lines {
            lines: Vec::new(),
            newline_at_end: true,
        };
    }
    let newline_at_end = content.ends_with(b"\n");
    let body = if newline_at_end {
        &content[..content.len() - 1]
    } else {
        content
    };
    Lines {
        lines: body
            .split(|byte| *byte == b'\n')
            .map(<[u8]>::to_vec)
            .collect(),
        newline_at_end,
    }
}

fn join(lines: &Lines) -> Vec<u8> {
    let mut out = lines.lines.join(&b'\n');
    if !lines.lines.is_empty() && lines.newline_at_end {
        out.push(b'\n');
    }
    out
}

/// Apply text hunks to `content` (`None`: the file does not exist yet).
pub fn apply_hunks(content: Option<&[u8]>, hunks: &[Hunk], path: &str) -> Result<Vec<u8>, String> {
    let mut file = match content {
        Some(content) => split(content),
        None => Lines {
            lines: Vec::new(),
            newline_at_end: true,
        },
    };
    let mut shift: isize = 0;
    for hunk in hunks {
        let old: Vec<&[u8]> = hunk
            .lines
            .iter()
            .filter_map(|line| match line {
                HunkLine::Context(text) | HunkLine::Removed(text) => Some(text.as_bytes()),
                HunkLine::Added(_) => None,
            })
            .collect();
        let new: Vec<Vec<u8>> = hunk
            .lines
            .iter()
            .filter_map(|line| match line {
                HunkLine::Context(text) | HunkLine::Added(text) => Some(text.as_bytes().to_vec()),
                HunkLine::Removed(_) => None,
            })
            .collect();
        let expected = if old.is_empty() {
            hunk.old_start
        } else {
            hunk.old_start.saturating_sub(1)
        };
        let expected = (expected as isize + shift).max(0) as usize;
        let matches_at = |at: usize| {
            at + old.len() <= file.lines.len()
                && old
                    .iter()
                    .zip(&file.lines[at..])
                    .all(|(a, b)| *a == b.as_slice())
        };
        let limit = file.lines.len();
        let position = (0..=limit)
            .flat_map(|distance| {
                [
                    expected.checked_add(distance),
                    expected.checked_sub(distance),
                ]
            })
            .flatten()
            .find(|at| *at <= limit && matches_at(*at))
            .ok_or_else(|| format!("a hunk of {path} does not apply"))?;
        let reaches_end = position + old.len() == file.lines.len();
        if reaches_end && !old.is_empty() && hunk.old_no_newline == file.newline_at_end {
            return Err(format!(
                "a hunk of {path} disagrees about the line feed at the end"
            ));
        }
        file.lines
            .splice(position..position + old.len(), new.iter().cloned());
        if reaches_end {
            file.newline_at_end = !hunk.new_no_newline;
        }
        shift += new.len() as isize - old.len() as isize;
    }
    Ok(join(&file))
}

fn apply_body(body: &Body, old: Option<&[u8]>, path: &str) -> Result<Vec<u8>, String> {
    match body {
        Body::Empty => Ok(old.unwrap_or_default().to_vec()),
        Body::Text(hunks) => apply_hunks(old, hunks, path),
        Body::Binary { forward, reverse } => {
            if let (Some(reverse), Some(old)) = (reverse, old) {
                if reverse.as_slice() != old {
                    return Err(format!(
                        "the binary change of {path} is based on other content"
                    ));
                }
            }
            Ok(forward.clone())
        }
    }
}

fn same_type(a: Kind, b: Kind) -> bool {
    (a == Kind::Link) == (b == Kind::Link)
}

/// Apply every section to `tree`, which must hold an entry (possibly `None`) for every path
/// the diff touches. Nothing outside `tree` is read or changed; on failure `tree` may be
/// partly changed, so callers apply to a copy.
pub fn apply(parsed: &Parsed, tree: &mut Tree) -> Result<(), String> {
    for section in &parsed.sections {
        apply_section(section, tree)?;
    }
    Ok(())
}

fn apply_section(section: &Section, tree: &mut Tree) -> Result<(), String> {
    let get = |tree: &Tree, path: &str| -> Result<Option<Node>, String> {
        tree.get(path)
            .cloned()
            .ok_or_else(|| format!("{path} is not part of the change"))
    };
    match (&section.old_path, &section.new_path) {
        (None, Some(new)) => {
            if get(tree, new)?.is_some() {
                return Err(format!("{new} already exists"));
            }
            let content = apply_body(&section.body, None, new)?;
            let kind = section.new_kind.unwrap_or(Kind::File);
            tree.insert(new.clone(), Some(Node { kind, content }));
        }
        (Some(old), None) => {
            let node = get(tree, old)?.ok_or_else(|| format!("{old} does not exist"))?;
            if let Some(kind) = section.old_kind {
                if !same_type(kind, node.kind) {
                    return Err(format!("{old} is not of the type the diff deletes"));
                }
            }
            let left = apply_body(&section.body, Some(&node.content), old)?;
            if !left.is_empty() {
                return Err(format!("the deletion of {old} leaves content behind"));
            }
            tree.insert(old.clone(), None);
        }
        (Some(old), Some(new)) => {
            let node = get(tree, old)?.ok_or_else(|| format!("{old} does not exist"))?;
            if let Some(kind) = section.old_kind {
                if !same_type(kind, node.kind) {
                    return Err(format!("{old} is not of the type the diff changes"));
                }
            }
            let content = apply_body(&section.body, Some(&node.content), old)?;
            // A mode the diff states as unchanged (an `index` line) keeps the file's own mode.
            let kind = match section.new_kind {
                Some(kind) if section.old_kind != Some(kind) => kind,
                _ => node.kind,
            };
            if old != new {
                if get(tree, new)?.is_some() {
                    return Err(format!("{new} already exists"));
                }
                tree.insert(old.clone(), None);
            }
            tree.insert(new.clone(), Some(Node { kind, content }));
        }
        (None, None) => return Err("both paths are /dev/null".to_owned()),
    }
    Ok(())
}

// ----------------------------------------------------------------------------------------
// Producing
// ----------------------------------------------------------------------------------------

fn digest_json(node: Option<&Node>) -> Value {
    node.map_or(Value::Null, |node| {
        Value::from(format!("sha256:{}", sha256_hex(&node.content)))
    })
}

fn mode_json(node: Option<&Node>) -> Value {
    node.map_or(Value::Null, |node| Value::from(node.kind.mode()))
}

fn literal(content: &[u8]) -> String {
    let stream = encode::zlib_stored(content);
    format!(
        "literal {}\n{}\n",
        content.len(),
        encode::base85_lines(&stream)
    )
}

fn section_text(path: &str, old: Option<&Node>, new: Option<&Node>) -> Result<String, String> {
    if let (Some(before), Some(after)) = (old, new) {
        if !same_type(before.kind, after.kind) {
            // A file became a link or the reverse: git writes a deletion and a creation.
            let mut out = section_text(path, old, None)?;
            out.push_str(&section_text(path, None, new)?);
            return Ok(out);
        }
    }
    let mut out = format!("diff --git a/{path} b/{path}\n");
    match (old, new) {
        (None, Some(after)) => out.push_str(&format!("new file mode {}\n", after.kind.mode())),
        (Some(before), None) => {
            out.push_str(&format!("deleted file mode {}\n", before.kind.mode()))
        }
        (Some(before), Some(after)) if before.kind != after.kind => out.push_str(&format!(
            "old mode {}\nnew mode {}\n",
            before.kind.mode(),
            after.kind.mode()
        )),
        _ => {}
    }
    let old_content = old.map(|node| node.content.as_slice());
    let new_content = new.map(|node| node.content.as_slice());
    if let (Some(before), Some(after)) = (old_content, new_content) {
        if before == after {
            return Ok(out);
        }
    }
    let text = old_content.is_none_or(is_text) && new_content.is_none_or(is_text);
    if text {
        let mut before = reins_core::diff::Files::new();
        let mut after = reins_core::diff::Files::new();
        if let Some(content) = old_content {
            before.insert(path.to_owned(), content.to_vec());
        }
        if let Some(content) = new_content {
            after.insert(path.to_owned(), content.to_vec());
        }
        let (body, _) = reins_core::diff::diff_files(&before, &after)?;
        if body.contains("\n@@ ") {
            out.push_str(&body);
        }
    } else {
        let id = |content: Option<&[u8]>| {
            content.map_or_else(|| encode::NULL_ID.to_owned(), encode::git_blob_id)
        };
        out.push_str(&format!("index {}..{}", id(old_content), id(new_content)));
        if let (Some(before), Some(after)) = (old, new) {
            if before.kind == after.kind {
                out.push_str(&format!(" {}", after.kind.mode()));
            }
        }
        out.push('\n');
        out.push_str("GIT binary patch\n");
        out.push_str(&literal(new_content.unwrap_or_default()));
        out.push_str(&literal(old_content.unwrap_or_default()));
    }
    Ok(out)
}

/// The verified diff that turns `old` into `new` (paths missing from a side are absent there),
/// with its verification lines, and the files it touches.
pub fn produce(
    old: &BTreeMap<String, Node>,
    new: &BTreeMap<String, Node>,
    base_revision: Option<&str>,
    revision: Option<&str>,
) -> Result<(String, Vec<FileChange>), String> {
    let mut paths: Vec<&String> = old.keys().chain(new.keys()).collect();
    paths.sort();
    paths.dedup();
    let mut header = String::new();
    let mut body = String::new();
    let mut changes = Vec::new();
    for path in paths {
        let (before, after) = (old.get(path), new.get(path));
        if before == after {
            continue;
        }
        let line = json!({
            "path": path,
            "base": digest_json(before),
            "result": digest_json(after),
            "base_mode": mode_json(before),
            "result_mode": mode_json(after),
        });
        header.push_str(&format!("reins-file: {line}\n"));
        body.push_str(&section_text(path, before, after)?);
        changes.push(FileChange {
            path: path.clone(),
            change: match (before, after) {
                (None, _) => ChangeKind::Added,
                (_, None) => ChangeKind::Deleted,
                _ => ChangeKind::Modified,
            },
            from: None,
        });
    }
    if changes.is_empty() {
        return Ok((String::new(), changes));
    }
    let first = json!({"version": 1, "base_revision": base_revision, "revision": revision});
    Ok((format!("reins-diff: {first}\n{header}\n{body}"), changes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(kind: Kind, content: &[u8]) -> Node {
        Node {
            kind,
            content: content.to_vec(),
        }
    }

    fn tree_of(files: &BTreeMap<String, Node>, paths: &[String]) -> Tree {
        paths
            .iter()
            .map(|path| (path.clone(), files.get(path).cloned()))
            .collect()
    }

    #[test]
    fn produced_diffs_parse_apply_and_reverse() {
        let mut old = BTreeMap::new();
        old.insert("a.txt".to_owned(), node(Kind::File, b"one\ntwo\nthree\n"));
        old.insert("gone.txt".to_owned(), node(Kind::File, b"bye\n"));
        old.insert("run.sh".to_owned(), node(Kind::File, b"echo hi\n"));
        old.insert("img.bin".to_owned(), node(Kind::File, &[0, 1, 2, 255]));
        old.insert("link".to_owned(), node(Kind::Link, b"a.txt"));
        old.insert("empty".to_owned(), node(Kind::File, b""));
        let mut new = old.clone();
        new.insert("a.txt".to_owned(), node(Kind::File, b"one\n2\nthree"));
        new.remove("gone.txt");
        new.insert("run.sh".to_owned(), node(Kind::Exec, b"echo hi\n"));
        new.insert("img.bin".to_owned(), node(Kind::File, &[9, 0, 9]));
        new.insert("link".to_owned(), node(Kind::Link, b"run.sh"));
        new.insert(
            "new/שלום.txt".to_owned(),
            node(Kind::File, "naïve\n".as_bytes()),
        );
        new.insert("new/empty".to_owned(), node(Kind::File, b""));
        new.remove("empty");
        new.insert("empty".to_owned(), node(Kind::Link, b"a.txt"));
        let (text, changes) = produce(&old, &new, Some("rev_a"), Some("rev_b")).unwrap();
        assert!(text.starts_with("reins-diff: "), "{text}");
        assert_eq!(changes.len(), 8, "{changes:?}");
        // Core's parser sees the text sections and ignores the rest.
        assert!(reins_core::diff::parse(&text).is_ok());
        let parsed = parse(&text).unwrap();
        let meta = parsed.meta.clone().unwrap();
        assert_eq!(meta.base_revision.as_deref(), Some("rev_a"));
        assert_eq!(meta.files.len(), 8);
        let paths = parsed.paths();
        let mut tree = tree_of(&old, &paths);
        apply(&parsed, &mut tree).unwrap();
        assert_eq!(tree, tree_of(&new, &paths));
        let reversed = parsed.reversed().unwrap();
        apply(&reversed, &mut tree).unwrap();
        assert_eq!(tree, tree_of(&old, &paths));
        // Applying twice fails: the base no longer matches.
        let mut twice = tree_of(&new, &paths);
        assert!(apply(&parsed, &mut twice).is_err());
    }

    #[test]
    fn quoted_names_as_git_writes_them() {
        assert_eq!(
            quoted("\"a/caf\\303\\251 \\\"x\\\".txt\" rest"),
            Some(("a/café \"x\".txt".to_owned(), " rest"))
        );
        assert_eq!(quoted("\"unterminated"), None);
        let text = "diff --git \"a/caf\\303\\251.txt\" \"b/caf\\303\\251.txt\"\nold mode 100644\nnew mode 100755\ndiff --git a/x.txt b/x.txt\n--- \"a/x.txt\"\n+++ \"b/x.txt\"\n@@ -1 +1 @@\n-a\n+b\n";
        let parsed = parse(text).unwrap();
        assert_eq!(
            parsed.paths(),
            vec!["café.txt".to_owned(), "x.txt".to_owned()]
        );
        let renamed = "diff --git a/old b/new\nsimilarity index 100%\nrename from \"\\303\\274.txt\"\nrename to \"new.txt\"\n";
        assert_eq!(
            parse(renamed).unwrap().paths(),
            vec!["ü.txt".to_owned(), "new.txt".to_owned()]
        );
    }

    #[test]
    fn plain_model_patches_parse() {
        let patch = "Some explanation first.\n--- a/shout.py\n+++ b/shout.py\n@@ -1,2 +1,4 @@\n def shout(text):\n+    if not text:\n+        return \"\"\n     return text.upper() + \"!\"\n";
        let parsed = parse(patch).unwrap();
        assert_eq!(parsed.paths(), vec!["shout.py"]);
        let mut tree = Tree::new();
        tree.insert(
            "shout.py".into(),
            Some(node(
                Kind::File,
                b"def shout(text):\n    return text.upper() + \"!\"\n",
            )),
        );
        apply(&parsed, &mut tree).unwrap();
        assert!(
            String::from_utf8_lossy(&tree["shout.py"].as_ref().unwrap().content)
                .contains("if not text")
        );
        for bad in [
            "--- a/../x\n+++ b/../x\n@@ -1 +1 @@\n-a\n+b\n",
            "--- /etc/passwd\n+++ /etc/passwd\n@@ -1 +1 @@\n-a\n+b\n",
            "diff --git a/x b/x\nBinary files a/x and b/x differ\n",
            "nothing here",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        let rename = "diff --git a/old.txt b/new.txt\nsimilarity index 100%\nrename from old.txt\nrename to new.txt\n";
        let parsed = parse(rename).unwrap();
        assert_eq!(parsed.paths(), vec!["old.txt", "new.txt"]);
        assert_eq!(parsed.changes()[0].change, ChangeKind::Renamed);
    }

    #[test]
    fn bytes_that_are_not_utf8_survive_a_text_patch() {
        let content = b"caf\xe9\nline\n".to_vec();
        let patch = "--- a/x\n+++ b/x\n@@ -2 +2 @@\n-line\n+LINE\n";
        let parsed = parse(patch).unwrap();
        let mut tree = Tree::new();
        tree.insert("x".into(), Some(node(Kind::File, &content)));
        apply(&parsed, &mut tree).unwrap();
        assert_eq!(tree["x"].as_ref().unwrap().content, b"caf\xe9\nLINE\n");
    }
}
