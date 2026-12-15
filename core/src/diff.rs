//! Unified diffs: parsing, applying, reversing and producing them.
//!
//! The in-memory workspace applies and produces diffs with this module, and tools use
//! [`paths`] to tell the engine which files a patch touches (for policy rules with `paths`
//! and for the `base_hashes` an approval is bound to). Content is treated as UTF-8 text split
//! into lines; a missing line feed at the end of a file is kept track of with the usual
//! `\ No newline at end of file` marker.

use std::collections::BTreeMap;

use reins_protocol::common::{ChangeKind, FileChange};

/// Files by workspace-relative path.
pub type Files = BTreeMap<String, Vec<u8>>;

/// One line of a hunk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HunkLine {
    /// Present before and after.
    Context(String),
    /// Present only before.
    Removed(String),
    /// Present only after.
    Added(String),
}

/// One hunk of a file patch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hunk {
    /// First line of the old range, 1-based (0 for an empty range at the start).
    pub old_start: usize,
    /// First line of the new range, 1-based.
    pub new_start: usize,
    /// The lines.
    pub lines: Vec<HunkLine>,
    /// The old side ends without a line feed at the end of the file.
    pub old_no_newline: bool,
    /// The new side ends without a line feed at the end of the file.
    pub new_no_newline: bool,
}

/// The changes of one file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilePatch {
    /// The path before, `None` when the file is created.
    pub old_path: Option<String>,
    /// The path after, `None` when the file is deleted.
    pub new_path: Option<String>,
    /// The hunks, in order.
    pub hunks: Vec<Hunk>,
}

impl FilePatch {
    /// The path the patch is about: the new path, or the old one for a deletion.
    pub fn path(&self) -> &str {
        self.new_path
            .as_deref()
            .or(self.old_path.as_deref())
            .unwrap_or("")
    }

    /// What happens to the file.
    pub fn change(&self) -> FileChange {
        match (&self.old_path, &self.new_path) {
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
                path: self.path().to_owned(),
                change: ChangeKind::Modified,
                from: None,
            },
        }
    }
}

fn header_path(rest: &str) -> Option<String> {
    let path = rest.split('\t').next().unwrap_or(rest).trim_end();
    if path == "/dev/null" {
        return None;
    }
    let stripped = path
        .strip_prefix("a/")
        .or_else(|| path.strip_prefix("b/"))
        .unwrap_or(path);
    Some(stripped.to_owned())
}

fn range(text: &str) -> Result<(usize, usize), String> {
    let (start, length) = match text.split_once(',') {
        Some((start, length)) => (start, length),
        None => (text, "1"),
    };
    let start = start
        .parse()
        .map_err(|_| format!("bad hunk range {text:?}"))?;
    let length = length
        .parse()
        .map_err(|_| format!("bad hunk range {text:?}"))?;
    Ok((start, length))
}

/// Parse a unified diff. Lines outside file patches (`diff --git`, `index`, ...) are ignored.
pub fn parse(text: &str) -> Result<Vec<FilePatch>, String> {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut patches = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        let Some(old) = line.strip_prefix("--- ") else {
            index += 1;
            continue;
        };
        let new = lines
            .get(index + 1)
            .and_then(|next| next.strip_prefix("+++ "))
            .ok_or_else(|| format!("line {}: `---` is not followed by `+++`", index + 1))?;
        let mut patch = FilePatch {
            old_path: header_path(old),
            new_path: header_path(new),
            hunks: Vec::new(),
        };
        if patch.old_path.is_none() && patch.new_path.is_none() {
            return Err(format!("line {}: both paths are /dev/null", index + 1));
        }
        index += 2;
        while index < lines.len() {
            let Some(header) = lines[index].strip_prefix("@@ -") else {
                break;
            };
            let (ranges, _) = header
                .split_once(" @@")
                .ok_or_else(|| format!("line {}: bad hunk header", index + 1))?;
            let (old_range, new_range) = ranges
                .split_once(" +")
                .ok_or_else(|| format!("line {}: bad hunk header", index + 1))?;
            let (old_start, mut old_left) = range(old_range)?;
            let (new_start, mut new_left) = range(new_range)?;
            let mut hunk = Hunk {
                old_start,
                new_start,
                lines: Vec::new(),
                old_no_newline: false,
                new_no_newline: false,
            };
            index += 1;
            while index < lines.len()
                && (old_left > 0 || new_left > 0 || lines[index].starts_with('\\'))
            {
                let line = lines[index];
                if line.starts_with('\\') {
                    match hunk.lines.last() {
                        Some(HunkLine::Context(_)) => {
                            hunk.old_no_newline = true;
                            hunk.new_no_newline = true;
                        }
                        Some(HunkLine::Removed(_)) => hunk.old_no_newline = true,
                        Some(HunkLine::Added(_)) => hunk.new_no_newline = true,
                        None => return Err(format!("line {}: marker without a line", index + 1)),
                    }
                    index += 1;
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
                    _ => return Err(format!("line {}: unexpected line in hunk", index + 1)),
                }
                index += 1;
            }
            if old_left > 0 || new_left > 0 {
                return Err("a hunk is shorter than its header says".to_owned());
            }
            patch.hunks.push(hunk);
        }
        patches.push(patch);
    }
    if patches.is_empty() {
        return Err("the text contains no file patch".to_owned());
    }
    Ok(patches)
}

/// The workspace-relative paths a diff touches (both sides of a rename), or `None` when the
/// text is not a unified diff.
pub fn paths(text: &str) -> Option<Vec<String>> {
    let mut paths = Vec::new();
    for patch in parse(text).ok()? {
        for path in [&patch.old_path, &patch.new_path].into_iter().flatten() {
            if !paths.contains(path) {
                paths.push(path.clone());
            }
        }
    }
    Some(paths)
}

struct Lines {
    lines: Vec<String>,
    newline_at_end: bool,
}

fn split(content: &[u8]) -> Result<Lines, String> {
    let text = std::str::from_utf8(content).map_err(|_| "the file is not UTF-8 text".to_owned())?;
    if text.is_empty() {
        return Ok(Lines {
            lines: Vec::new(),
            newline_at_end: true,
        });
    }
    let newline_at_end = text.ends_with('\n');
    let body = text.strip_suffix('\n').unwrap_or(text);
    Ok(Lines {
        lines: body.split('\n').map(str::to_owned).collect(),
        newline_at_end,
    })
}

fn join(lines: &Lines) -> Vec<u8> {
    let mut text = lines.lines.join("\n");
    if !lines.lines.is_empty() && lines.newline_at_end {
        text.push('\n');
    }
    text.into_bytes()
}

fn apply_hunks(content: Option<&[u8]>, patch: &FilePatch) -> Result<Lines, String> {
    let mut file = match content {
        Some(content) => split(content)?,
        None => Lines {
            lines: Vec::new(),
            newline_at_end: true,
        },
    };
    let mut shift: isize = 0;
    for hunk in &patch.hunks {
        let old: Vec<&String> = hunk
            .lines
            .iter()
            .filter_map(|line| match line {
                HunkLine::Context(text) | HunkLine::Removed(text) => Some(text),
                HunkLine::Added(_) => None,
            })
            .collect();
        let new: Vec<String> = hunk
            .lines
            .iter()
            .filter_map(|line| match line {
                HunkLine::Context(text) | HunkLine::Added(text) => Some(text.clone()),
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
                && old.iter().zip(&file.lines[at..]).all(|(a, b)| *a == b)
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
            .ok_or_else(|| format!("a hunk of {} does not apply", patch.path()))?;
        let reaches_end = position + old.len() == file.lines.len();
        if reaches_end && !old.is_empty() && hunk.old_no_newline == file.newline_at_end {
            return Err(format!(
                "a hunk of {} disagrees about the line feed at the end",
                patch.path()
            ));
        }
        file.lines
            .splice(position..position + old.len(), new.iter().cloned());
        if reaches_end {
            file.newline_at_end = !hunk.new_no_newline;
        }
        shift += new.len() as isize - old.len() as isize;
    }
    Ok(file)
}

/// Apply `text` to `files`. Every hunk must apply exactly (a hunk may be found at another line
/// than its header says, but its context must match). Nothing is changed on failure.
pub fn apply(files: &Files, text: &str) -> Result<Files, String> {
    let mut result = files.clone();
    for patch in parse(text)? {
        match (&patch.old_path, &patch.new_path) {
            (None, Some(new)) => {
                if result.contains_key(new) {
                    return Err(format!("{new} already exists"));
                }
                let lines = apply_hunks(None, &patch)?;
                result.insert(new.clone(), join(&lines));
            }
            (Some(old), None) => {
                let content = result
                    .get(old)
                    .ok_or_else(|| format!("{old} does not exist"))?;
                let lines = apply_hunks(Some(content), &patch)?;
                if !lines.lines.is_empty() {
                    return Err(format!("the deletion of {old} leaves lines behind"));
                }
                result.remove(old);
            }
            (Some(old), Some(new)) => {
                let content = result
                    .get(old)
                    .ok_or_else(|| format!("{old} does not exist"))?;
                let lines = apply_hunks(Some(content), &patch)?;
                if old != new {
                    if result.contains_key(new) {
                        return Err(format!("{new} already exists"));
                    }
                    result.remove(old);
                }
                result.insert(new.clone(), join(&lines));
            }
            (None, None) => return Err("both paths are /dev/null".to_owned()),
        }
    }
    Ok(result)
}

/// The diff that undoes `text`.
pub fn reverse(text: &str) -> Result<String, String> {
    let mut out = String::new();
    for patch in parse(text)? {
        let reversed = FilePatch {
            old_path: patch.new_path.clone(),
            new_path: patch.old_path.clone(),
            hunks: patch
                .hunks
                .iter()
                .map(|hunk| Hunk {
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
                })
                .collect(),
        };
        out.push_str(&render(&reversed));
    }
    Ok(out)
}

fn render(patch: &FilePatch) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "--- {}\n",
        patch
            .old_path
            .as_ref()
            .map_or("/dev/null".to_owned(), |path| format!("a/{path}"))
    ));
    out.push_str(&format!(
        "+++ {}\n",
        patch
            .new_path
            .as_ref()
            .map_or("/dev/null".to_owned(), |path| format!("b/{path}"))
    ));
    for hunk in &patch.hunks {
        let old_len = hunk
            .lines
            .iter()
            .filter(|line| !matches!(line, HunkLine::Added(_)))
            .count();
        let new_len = hunk
            .lines
            .iter()
            .filter(|line| !matches!(line, HunkLine::Removed(_)))
            .count();
        out.push_str(&format!(
            "@@ -{},{} +{},{} @@\n",
            hunk.old_start, old_len, hunk.new_start, new_len
        ));
        let last_old = hunk
            .lines
            .iter()
            .rposition(|line| !matches!(line, HunkLine::Added(_)));
        let last_new = hunk
            .lines
            .iter()
            .rposition(|line| !matches!(line, HunkLine::Removed(_)));
        for (index, line) in hunk.lines.iter().enumerate() {
            let (prefix, text) = match line {
                HunkLine::Context(text) => (' ', text),
                HunkLine::Removed(text) => ('-', text),
                HunkLine::Added(text) => ('+', text),
            };
            out.push(prefix);
            out.push_str(text);
            out.push('\n');
            let ends_old = hunk.old_no_newline
                && Some(index) == last_old
                && !matches!(line, HunkLine::Added(_));
            let ends_new = hunk.new_no_newline
                && Some(index) == last_new
                && !matches!(line, HunkLine::Removed(_));
            if ends_old || ends_new {
                out.push_str("\\ No newline at end of file\n");
            }
        }
    }
    out
}

/// The longest common subsequence of two line lists, as pairs of indices.
fn common_lines(old: &[String], new: &[String]) -> Vec<(usize, usize)> {
    let (n, m) = (old.len(), new.len());
    if n.saturating_mul(m) > 25_000_000 {
        return Vec::new();
    }
    let mut table = vec![0u32; (n + 1) * (m + 1)];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            table[i * (m + 1) + j] = if old[i] == new[j] {
                table[(i + 1) * (m + 1) + j + 1] + 1
            } else {
                table[(i + 1) * (m + 1) + j].max(table[i * (m + 1) + j + 1])
            };
        }
    }
    let (mut i, mut j, mut pairs) = (0, 0, Vec::new());
    while i < n && j < m {
        if old[i] == new[j] {
            pairs.push((i, j));
            i += 1;
            j += 1;
        } else if table[(i + 1) * (m + 1) + j] >= table[i * (m + 1) + j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    pairs
}

const CONTEXT: usize = 3;

/// The patch of one file from `old` to `new` content (`None` for absent), or `None` when
/// nothing changed.
pub fn file_patch(
    path: &str,
    old: Option<&[u8]>,
    new: Option<&[u8]>,
) -> Result<Option<FilePatch>, String> {
    if old == new {
        return Ok(None);
    }
    let before = old.map(split).transpose()?.unwrap_or(Lines {
        lines: Vec::new(),
        newline_at_end: true,
    });
    let after = new.map(split).transpose()?.unwrap_or(Lines {
        lines: Vec::new(),
        newline_at_end: true,
    });
    // A changed final line feed changes the last line: compare it as different.
    let mut old_lines = before.lines.clone();
    let mut new_lines = after.lines.clone();
    if before.newline_at_end != after.newline_at_end {
        if let Some(last) = old_lines.last_mut() {
            last.push('\u{0}');
        }
    }
    let pairs = common_lines(&old_lines, &new_lines);
    if let Some(last) = old_lines.last_mut() {
        if last.ends_with('\u{0}') {
            last.pop();
        }
    }
    new_lines.truncate(after.lines.len());
    // Walk both files and collect operations.
    let mut ops: Vec<(char, usize, usize)> = Vec::new(); // (kind, old index, new index)
    let (mut i, mut j) = (0, 0);
    for (pi, pj) in pairs
        .iter()
        .copied()
        .chain(std::iter::once((old_lines.len(), new_lines.len())))
    {
        while i < pi {
            ops.push(('-', i, j));
            i += 1;
        }
        while j < pj {
            ops.push(('+', i, j));
            j += 1;
        }
        if pi < old_lines.len() && pj < new_lines.len() {
            ops.push((' ', i, j));
            i += 1;
            j += 1;
        }
    }
    let changed: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter(|(_, op)| op.0 != ' ')
        .map(|(index, _)| index)
        .collect();
    let mut hunks = Vec::new();
    let mut cursor = 0;
    while cursor < changed.len() {
        let start = changed[cursor].saturating_sub(CONTEXT);
        let mut end = changed[cursor];
        while cursor < changed.len() && changed[cursor] <= end + 2 * CONTEXT + 1 {
            end = changed[cursor];
            cursor += 1;
        }
        let end = (end + CONTEXT).min(ops.len() - 1);
        let slice = &ops[start..=end];
        let lines: Vec<HunkLine> = slice
            .iter()
            .map(|(kind, oi, nj)| match kind {
                '-' => HunkLine::Removed(old_lines[*oi].clone()),
                '+' => HunkLine::Added(new_lines[*nj].clone()),
                _ => HunkLine::Context(old_lines[*oi].clone()),
            })
            .collect();
        let old_count = lines
            .iter()
            .filter(|line| !matches!(line, HunkLine::Added(_)))
            .count();
        let new_count = lines
            .iter()
            .filter(|line| !matches!(line, HunkLine::Removed(_)))
            .count();
        let (first_old, first_new) = (slice[0].1, slice[0].2);
        let touches_old_end = first_old + old_count == old_lines.len();
        let touches_new_end = first_new + new_count == new_lines.len();
        hunks.push(Hunk {
            old_start: if old_count == 0 {
                first_old
            } else {
                first_old + 1
            },
            new_start: if new_count == 0 {
                first_new
            } else {
                first_new + 1
            },
            lines,
            old_no_newline: touches_old_end && old_count > 0 && !before.newline_at_end,
            new_no_newline: touches_new_end && new_count > 0 && !after.newline_at_end,
        });
    }
    Ok(Some(FilePatch {
        old_path: old.map(|_| path.to_owned()),
        new_path: new.map(|_| path.to_owned()),
        hunks,
    }))
}

/// The unified diff that turns `old` into `new`, and the files it touches.
pub fn diff_files(old: &Files, new: &Files) -> Result<(String, Vec<FileChange>), String> {
    let mut paths: Vec<&String> = old.keys().chain(new.keys()).collect();
    paths.sort();
    paths.dedup();
    let mut text = String::new();
    let mut changes = Vec::new();
    for path in paths {
        if let Some(patch) = file_patch(
            path,
            old.get(path).map(Vec::as_slice),
            new.get(path).map(Vec::as_slice),
        )? {
            text.push_str(&render(&patch));
            changes.push(patch.change());
        }
    }
    Ok((text, changes))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHOUT: &str = "def shout(text):\n    return text.upper() + \"!\"\n";
    const PATCH: &str = "--- a/shout.py\n+++ b/shout.py\n@@ -1,2 +1,4 @@\n def shout(text):\n+    if not text:\n+        return \"\"\n     return text.upper() + \"!\"\n";

    fn files(entries: &[(&str, &str)]) -> Files {
        entries
            .iter()
            .map(|(path, content)| ((*path).to_owned(), content.as_bytes().to_vec()))
            .collect()
    }

    #[test]
    fn the_example_patch_applies_and_reverses() {
        let before = files(&[("shout.py", SHOUT)]);
        let after = apply(&before, PATCH).unwrap();
        let text = String::from_utf8(after["shout.py"].clone()).unwrap();
        assert_eq!(text, "def shout(text):\n    if not text:\n        return \"\"\n    return text.upper() + \"!\"\n");
        assert_eq!(apply(&after, &reverse(PATCH).unwrap()).unwrap(), before);
        assert_eq!(paths(PATCH).unwrap(), vec!["shout.py"]);
        assert!(apply(&after, PATCH).is_err(), "applying twice must fail");
        assert!(paths("not a diff").is_none());
    }

    #[test]
    fn produced_diffs_round_trip() {
        let cases = [
            (
                vec![("a.txt", "one\ntwo\nthree\n")],
                vec![("a.txt", "one\n2\nthree\nfour\n")],
            ),
            (vec![("a.txt", "x\n")], vec![]),
            (vec![], vec![("new/b.txt", "hello")]),
            (vec![("c.txt", "a\nb")], vec![("c.txt", "a\nb\n")]),
            (
                vec![(
                    "d.txt",
                    "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n13\n14\n15\n",
                )],
                vec![(
                    "d.txt",
                    "1\nII\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n13\nXIV\n15\n",
                )],
            ),
            (
                vec![("e.txt", "שלום\nnaïve\n")],
                vec![("e.txt", "שלום\nnaïve!\n")],
            ),
        ];
        for (old, new) in cases {
            let (old, new) = (files(&old), files(&new));
            let (text, changes) = diff_files(&old, &new).unwrap();
            assert_eq!(apply(&old, &text).unwrap(), new, "{text}");
            assert_eq!(
                apply(&new, &reverse(&text).unwrap()).unwrap(),
                old,
                "{text}"
            );
            assert!(!changes.is_empty());
        }
        assert_eq!(
            diff_files(&files(&[("a", "1\n")]), &files(&[("a", "1\n")]))
                .unwrap()
                .0,
            ""
        );
    }

    #[test]
    fn change_kinds() {
        let (_, changes) = diff_files(
            &files(&[("gone", "x\n"), ("kept", "1\n")]),
            &files(&[("born", "y\n"), ("kept", "2\n")]),
        )
        .unwrap();
        let kinds: Vec<_> = changes
            .iter()
            .map(|change| (change.path.as_str(), change.change))
            .collect();
        assert_eq!(
            kinds,
            vec![
                ("born", ChangeKind::Added),
                ("gone", ChangeKind::Deleted),
                ("kept", ChangeKind::Modified)
            ]
        );
    }
}
