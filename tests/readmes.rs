//! Every link between the Markdown pages of the repository leads somewhere: the file exists, and so
//! does the heading after the `#`. Links to `github.com/aryehlev/reins/blob/main/…`, which the pages
//! shown on package registries need, are looked up in this checkout.

use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

const REPOSITORY: &str = "https://github.com/aryehlev/reins/";

#[test]
fn every_link_of_every_page_leads_somewhere() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut pages = Vec::new();
    markdown_files(root, &mut pages);
    assert!(pages.len() > 20, "only {} pages", pages.len());
    let mut anchors: HashMap<PathBuf, Vec<String>> = HashMap::new();
    let mut checked = 0;
    let mut broken = Vec::new();
    for page in &pages {
        let text = fs::read_to_string(page).unwrap();
        for (line, link) in links(&text) {
            let (path, anchor) = link.split_once('#').unwrap_or((&link, ""));
            let target = if let Some(rest) = path.strip_prefix(REPOSITORY) {
                match rest.split_once("/main/").or(rest.split_once("/main")) {
                    Some(("blob" | "tree", path)) => root.join(path),
                    _ => continue,
                }
            } else if path.contains("://") || path.starts_with("mailto:") {
                continue;
            } else if path.is_empty() {
                page.clone()
            } else {
                page.parent().unwrap().join(path)
            };
            checked += 1;
            let target = normal(&target);
            let found = target.exists()
                && (anchor.is_empty()
                    || anchors
                        .entry(target.clone())
                        .or_insert_with(|| {
                            headings(&fs::read_to_string(&target).unwrap_or_default())
                        })
                        .iter()
                        .any(|heading| heading == anchor));
            if !found {
                let page = page.strip_prefix(root).unwrap().display();
                broken.push(format!("{page}:{line}: {link}"));
            }
        }
    }
    assert!(
        broken.is_empty(),
        "these links lead nowhere:\n{}",
        broken.join("\n")
    );
    assert!(checked > 100, "only {checked} links");
}

fn markdown_files(dir: &Path, found: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap())
        .collect();
    entries.sort_by_key(|entry| entry.path());
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        // Build output, installed packages and what tools keep for themselves.
        if name.starts_with('.') || ["target", "node_modules", "dist", "build"].contains(&&*name) {
            continue;
        }
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            markdown_files(&entry.path(), found);
        } else if kind.is_file() && name.ends_with(".md") {
            found.push(entry.path());
        }
    }
}

/// The lines outside fenced code blocks, with their numbers.
fn prose(text: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut fence: Option<&str> = None;
    text.lines().enumerate().filter_map(move |(index, line)| {
        let start = line.trim_start();
        match fence {
            Some(mark) if start.starts_with(mark) => fence = None,
            Some(_) => {}
            None if start.starts_with("```") => fence = Some("```"),
            None if start.starts_with("~~~") => fence = Some("~~~"),
            None => return Some((index + 1, line)),
        }
        None
    })
}

/// Line and target of every `[text](target)`, outside code. A link can be broken over two lines
/// only in its text, so its end, `](target)`, is on one.
fn links(text: &str) -> Vec<(usize, String)> {
    let mut links = Vec::new();
    for (number, line) in prose(text) {
        // The even parts between backquotes are text; a mark takes the place of the code, for a
        // link whose text ends with it.
        let plain: Vec<&str> = line.split('`').step_by(2).collect();
        for part in plain.join("\u{1}").split("](").skip(1) {
            let target = part.split([')', ' ']).next().unwrap_or_default();
            links.push((number, target.to_owned()));
        }
    }
    links
}

/// The anchors of a page: those GitHub gives its headings, and those it sets with `<a id="…">`.
fn headings(text: &str) -> Vec<String> {
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut anchors = Vec::new();
    for (_, line) in prose(text) {
        for id in line.split("<a id=\"").skip(1) {
            anchors.extend(id.split('"').next().map(str::to_owned));
        }
        let title = line.trim_start_matches('#');
        if title.len() == line.len() || !title.starts_with(' ') {
            continue;
        }
        let slug: String = title
            .trim()
            .to_lowercase()
            .chars()
            .filter(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | ' '))
            .map(|c| if c == ' ' { '-' } else { c })
            .collect();
        let count = seen.entry(slug.clone()).or_default();
        anchors.push(if *count == 0 {
            slug
        } else {
            format!("{slug}-{count}")
        });
        *count += 1;
    }
    anchors
}

/// `path` without `.` and `..`, which Windows does not resolve in every form of a path.
fn normal(path: &Path) -> PathBuf {
    let mut normal = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                normal.pop();
            }
            part => normal.push(part),
        }
    }
    normal
}

#[test]
fn links_and_headings_are_read_as_github_reads_them() {
    let page =
        "# A page: `code` & more\n## Same\n## Same\n```sh\n# not a heading [x](nowhere.md)\n```\n\
                See [`a`](a.md#b) and [two\nlines](c.md \"title\"), not `[d](d.md)`.\n<a id=\"here\"></a>**Text**\n";
    assert_eq!(
        headings(page),
        ["a-page-code--more", "same", "same-1", "here"]
    );
    let targets: Vec<String> = links(page).into_iter().map(|(_, link)| link).collect();
    assert_eq!(targets, ["a.md#b", "c.md"]);
}
