//! What the tools return: places, symbols and problems, sorted, without duplicates, and short
//! enough for a model.

use std::collections::{BTreeMap, BTreeSet};

use reins_protocol::ident::RevisionId;
use reins_protocol::ErrorObject;
use reins_tools::objects::Kind;
use serde_json::{json, Value};

use crate::ask::Turn;
use crate::text::{
    cut, default_at, lines, middle, shown, to_character, to_column, without_mark, word_at, word_of,
};

/// The most the lists of an answer may take, as JSON. The rest of it stays below 6 KiB.
const MAX_ITEMS_BYTES: usize = 54 * 1024;
/// How many files with the name are listed beside the places, how many lines of each, and the most
/// they may take of that.
const MAX_ALSO_IN: usize = 20;
const MAX_ALSO_IN_LINES: usize = 10;
const MAX_ALSO_IN_BYTES: usize = 8 * 1024;
const MAX_MESSAGE_CHARS: usize = 1000;
const MAX_NAME_CHARS: usize = 200;
const MAX_NOTE_CHARS: usize = 1000;

/// A file a server names. The files of the workspace come first in every answer.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum File {
    /// By its path in the workspace.
    Inside(String),
    /// By its absolute path: another project, a library, an ignored file. It is never read.
    Outside(String),
}

/// A place in a file as a server has it: from 0, the character in the units of its encoding.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Spot {
    pub file: File,
    pub line: usize,
    pub character: usize,
}

fn number(value: &Value) -> usize {
    let number = value.as_u64().unwrap_or(0);
    usize::try_from(number)
        .unwrap_or(usize::MAX)
        .min(usize::MAX - 1)
}

impl Spot {
    /// `start` is a position of the protocol.
    pub fn new(file: File, start: &Value) -> Self {
        Self {
            file,
            line: number(&start["line"]),
            character: number(&start["character"]),
        }
    }

    /// The file, when it is one of the workspace, and the line.
    pub fn inside(&self) -> Option<(&str, usize)> {
        match &self.file {
            File::Inside(path) => Some((path, self.line)),
            File::Outside(_) => None,
        }
    }

    /// `start` is a position of the TypeScript server, which counts from 1.
    pub fn from_one(file: File, start: &Value) -> Self {
        Self {
            file,
            line: number(&start["line"]).saturating_sub(1),
            character: number(&start["offset"]).saturating_sub(1),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Symbol {
    pub name: String,
    pub kind: String,
    pub container: Option<String>,
    pub spot: Spot,
    /// Counted from 0 too.
    pub end_line: Option<usize>,
}

/// An error or a warning.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Problem {
    /// Errors come first.
    pub warning: bool,
    pub spot: Spot,
    pub message: String,
    pub code: Option<String>,
    pub source: Option<String>,
}

/// An answer before it is JSON.
pub(crate) struct Answer {
    /// The name of the list.
    pub list: &'static str,
    pub items: Vec<Value>,
    pub more: bool,
    /// The files with lines that have the name and are no place: see [`beside`]. Those with `true`
    /// are left out first.
    pub also_in: Vec<(bool, Value)>,
    /// Why it is not complete.
    pub note: Option<String>,
    pub revision: RevisionId,
}

impl Answer {
    pub fn into_value(mut self) -> Value {
        let mut size = 0;
        let mut order: Vec<usize> = (0..self.also_in.len()).collect();
        order.sort_by_key(|index| self.also_in[*index].0);
        let listed = order.into_iter().take(MAX_ALSO_IN).take_while(|index| {
            size += self.also_in[*index].1.to_string().len() + 1;
            size <= MAX_ALSO_IN_BYTES
        });
        let listed: BTreeSet<usize> = listed.collect();
        let also_in: Vec<&Value> = listed.iter().map(|index| &self.also_in[*index].1).collect();
        size = size.min(MAX_ALSO_IN_BYTES);
        let fitting = self.items.iter().take_while(|item| {
            size += item.to_string().len() + 1;
            size <= MAX_ITEMS_BYTES
        });
        let fitting = fitting.count();
        self.more |= fitting < self.items.len();
        self.items.truncate(fitting);
        let mut value = json!({
            self.list: self.items,
            "complete": self.note.is_none(),
            "revision": self.revision,
        });
        if let Some(note) = self.note {
            value["note"] = cut(&note, MAX_NOTE_CHARS).into();
        }
        if self.more {
            value["more"] = true.into();
        }
        if !self.also_in.is_empty() {
            value["also_in"] = json!(also_in);
        }
        if also_in.len() < self.also_in.len() {
            value["also_in_count"] = self.also_in.len().into();
        }
        value
    }
}

/// The file `path` with the name on `lines`, which count from 0, the most important ones first.
/// `None` when it is too large to be read.
pub(crate) fn beside(path: &str, lines: Option<&[usize]>) -> Value {
    let all = lines.unwrap_or_default().iter().map(|line| line + 1);
    let mut listed: Vec<usize> = all.clone().take(MAX_ALSO_IN_LINES).collect();
    listed.sort_unstable();
    let more = lines.is_none() || all.len() > listed.len();
    let mut value = json!({"path": path, "lines": listed});
    if more {
        value["more"] = true.into();
    }
    value
}

/// Sort `items` by `key`, keep each key once and `limit` of them; whether there were more.
pub(crate) fn cut_to<T, K: Ord>(items: &mut Vec<T>, limit: usize, key: impl Fn(&T) -> &K) -> bool {
    items.sort_by(|a, b| key(a).cmp(key(b)));
    items.dedup_by(|a, b| key(a) == key(b));
    let more = items.len() > limit;
    items.truncate(limit);
    more
}

/// The lines of the files an answer names, each file read once.
pub(crate) struct Lines<'a> {
    turn: &'a Turn,
    read: BTreeMap<String, Option<String>>,
    /// Whether a file has no such line as the server says: it has read another text.
    pub moved: bool,
}

impl<'a> Lines<'a> {
    pub fn new(turn: &'a Turn) -> Self {
        Self {
            turn,
            read: BTreeMap::new(),
            moved: false,
        }
    }

    async fn text(&mut self, path: &str) -> Result<&str, ErrorObject> {
        if !self.read.contains_key(path) {
            let text = self.turn.text(path).await?;
            self.read.insert(path.to_owned(), text);
        }
        Ok(self.read[path].as_deref().unwrap_or_default())
    }

    /// `symbols` without those that are no longer where the server has them: it may still know a
    /// file as it was before a change.
    pub async fn current(&mut self, symbols: Vec<Symbol>) -> Result<Vec<Symbol>, ErrorObject> {
        let mut current = Vec::new();
        for symbol in symbols {
            if let File::Inside(path) = &symbol.spot.file {
                if self.turn.synced.changed.contains(path) {
                    let text = lines(self.text(path).await?);
                    let first = symbol.spot.line.min(text.len());
                    let last = symbol.end_line.map_or(text.len(), |line| line + 1);
                    let last = last.clamp(first, text.len());
                    let word = word_of(&symbol.name);
                    if !text[first..last].iter().any(|line| line.contains(word)) {
                        continue;
                    }
                }
            }
            current.push(symbol);
        }
        Ok(current)
    }

    /// The column of `spot`, from 1 and in characters, and the text of its line.
    async fn at(&mut self, path: &str, spot: &Spot) -> Result<(usize, String), ErrorObject> {
        let utf8 = self.turn.session().link().utf8;
        let text = self.text(path).await?;
        Ok(match lines(text).get(spot.line) {
            Some(line) => (to_column(line, spot.character, utf8), shown(line)),
            None => {
                // The server can end a line where nobody else does. It also reads a file that is
                // no UTF-8, and what a link leads to; here that is only the link.
                let ends = ['\r', '\u{2028}', '\u{2029}'];
                let same = lines(text).iter().all(|line| !line.contains(ends));
                let kind = self.turn.synced.files.get(path).map(|(kind, _)| *kind);
                let known = self.read[path].is_some() && kind != Some(Kind::Link);
                self.moved |= same && known;
                (spot.character + 1, String::new())
            }
        })
    }

    /// The word that begins at `spot`; `None` outside of the workspace.
    pub async fn word(&mut self, spot: &Spot, marks: &str) -> Result<Option<String>, ErrorObject> {
        let utf8 = self.turn.session().link().utf8;
        let Some((path, number)) = spot.inside() else {
            return Ok(None);
        };
        let text = self.text(path).await?;
        Ok(lines(text).get(number).map(|line| {
            let column = to_column(line, spot.character, utf8);
            let byte = line.char_indices().nth(column - 1);
            word_at(line, byte.map_or(line.len(), |(byte, _)| byte), marks).to_owned()
        }))
    }

    /// Where to ask a server about what is defined from `start` to `end`: the line and the
    /// character, and the name that is there. A default export without a name is known at its
    /// `default`. `None` for a place outside of the workspace, a whole file and other code without
    /// a name.
    pub async fn defined(
        &mut self,
        (start, end): &(Spot, Spot),
        marks: &str,
    ) -> Result<Option<(usize, usize, String)>, ErrorObject> {
        let utf8 = self.turn.session().link().utf8;
        let Some((path, number)) = start.inside() else {
            return Ok(None);
        };
        let text = without_mark(self.text(path).await?);
        let first: usize = text
            .split('\n')
            .take(number)
            .map(|line| line.len() + 1)
            .sum();
        let first = first.min(text.len());
        let line = lines(&text[first..])[0];
        let column = to_column(line, start.character, utf8);
        let byte = line.char_indices().nth(column - 1);
        let byte = byte.map_or(line.len(), |(byte, _)| byte);
        let word = word_at(line, byte, marks);
        let length = end.character.checked_sub(start.character);
        let whole = length == Some(to_character(word, word.len(), utf8));
        if start.line == end.line && !word.is_empty() && whole {
            // In its middle, as every symbol.
            let character = start.character + middle(word, utf8);
            return Ok(Some((number, character, word.to_owned())));
        }
        let default = default_at(text, first + byte).filter(|_| start < end);
        Ok(default.map(|at| {
            let start = text[..at].rfind('\n').map_or(0, |at| at + 1);
            let line = text[..at].matches('\n').count();
            let character = to_character(&text[start..], at - start, utf8);
            (line, character, String::new())
        }))
    }

    pub async fn location(&mut self, spot: &Spot) -> Result<Value, ErrorObject> {
        Ok(match &spot.file {
            File::Outside(path) => json!({"external": path, "line": spot.line + 1}),
            File::Inside(path) => {
                let (column, text) = self.at(path, spot).await?;
                json!({"path": path, "line": spot.line + 1, "column": column, "text": text})
            }
        })
    }

    /// `None` for a problem outside of the workspace.
    pub async fn problem(&mut self, problem: &Problem) -> Result<Option<Value>, ErrorObject> {
        let File::Inside(path) = &problem.spot.file else {
            return Ok(None);
        };
        let (column, _) = self.at(path, &problem.spot).await?;
        let mut value = json!({
            "path": path,
            "line": problem.spot.line + 1,
            "column": column,
            "severity": if problem.warning { "warning" } else { "error" },
            "message": cut(&problem.message, MAX_MESSAGE_CHARS),
        });
        for (name, member) in [("code", &problem.code), ("source", &problem.source)] {
            if let Some(member) = member {
                value[name] = cut(member, MAX_NAME_CHARS).into();
            }
        }
        Ok(Some(value))
    }
}

impl Symbol {
    /// `None` for a symbol outside of the workspace.
    pub fn to_value(&self) -> Option<Value> {
        let File::Inside(path) = &self.spot.file else {
            return None;
        };
        let mut value = json!({
            "name": cut(&self.name, MAX_NAME_CHARS),
            "kind": self.kind,
            "path": path,
            "line": self.spot.line + 1,
        });
        if let Some(container) = &self.container {
            value["container"] = cut(container, MAX_NAME_CHARS).into();
        }
        if let Some(end) = self.end_line {
            value["end_line"] = (end + 1).into();
        }
        Some(value)
    }

    /// `SymbolInformation` or `WorkspaceSymbol`.
    pub fn parse(item: &Value, turn: &Turn) -> Option<Self> {
        let location = &item["location"];
        let file = turn.file(location["uri"].as_str()?);
        let range = &location["range"];
        let container = item["containerName"].as_str();
        Some(Self {
            name: item["name"].as_str()?.to_owned(),
            kind: kind(&item["kind"]),
            container: container.filter(|name| !name.is_empty()).map(str::to_owned),
            spot: Spot::new(file, &range["start"]),
            end_line: range["end"]
                .is_object()
                .then(|| number(&range["end"]["line"])),
        })
    }

    /// An item of the TypeScript server's search.
    pub fn from_tsserver(item: &Value, turn: &Turn) -> Option<Self> {
        let container = item["containerName"].as_str();
        Some(Self {
            name: item["name"].as_str()?.to_owned(),
            kind: item["kind"].as_str().unwrap_or("symbol").to_owned(),
            container: container.map(str::to_owned),
            spot: Spot::from_one(turn.file_at(item["file"].as_str()?), &item["start"]),
            end_line: Some(number(&item["end"]["line"]).saturating_sub(1)),
        })
    }
}

/// The symbols of an outline, `DocumentSymbol[]` or `SymbolInformation[]`, without the tree.
pub(crate) fn outline(answer: &Value, path: &str, turn: &Turn) -> Vec<Symbol> {
    let mut symbols = Vec::new();
    let mut open: Vec<(&Value, Option<&str>)> = Vec::new();
    open.extend(
        answer
            .as_array()
            .into_iter()
            .flatten()
            .map(|item| (item, None)),
    );
    while let Some((item, container)) = open.pop() {
        if item["location"].is_object() {
            symbols.extend(Symbol::parse(item, turn));
            continue;
        }
        let Some(name) = item["name"].as_str() else {
            continue;
        };
        let file = File::Inside(path.to_owned());
        symbols.push(Symbol {
            name: name.to_owned(),
            kind: kind(&item["kind"]),
            container: container.map(str::to_owned),
            spot: Spot::new(file, &item["selectionRange"]["start"]),
            end_line: Some(number(&item["range"]["end"]["line"])),
        });
        let children = item["children"].as_array().into_iter().flatten();
        open.extend(children.map(|child| (child, Some(name))));
    }
    symbols.sort_by(|a, b| (&a.spot, &a.name).cmp(&(&b.spot, &b.name)));
    symbols
}

/// The name of a `SymbolKind`.
fn kind(value: &Value) -> String {
    const KINDS: [&str; 26] = [
        "file",
        "module",
        "namespace",
        "package",
        "class",
        "method",
        "property",
        "field",
        "constructor",
        "enum",
        "interface",
        "function",
        "variable",
        "constant",
        "string",
        "number",
        "boolean",
        "array",
        "object",
        "key",
        "null",
        "enum member",
        "struct",
        "event",
        "operator",
        "type parameter",
    ];
    let name = number(value).checked_sub(1).and_then(|at| KINDS.get(at));
    name.map_or("symbol", |name| *name).to_owned()
}

fn text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

impl Problem {
    /// A `Diagnostic` of the protocol.
    pub fn parse(item: &Value, file: File) -> Self {
        Self {
            warning: item["severity"] == 2,
            spot: Spot::new(file, &item["range"]["start"]),
            message: item["message"].as_str().unwrap_or_default().to_owned(),
            code: text(&item["code"]),
            source: text(&item["source"]),
        }
    }

    /// An item of the TypeScript server; `None` for what is neither an error nor a warning.
    pub fn from_tsserver(item: &Value, file: File) -> Option<Self> {
        let category = item["category"].as_str().unwrap_or("error");
        ["error", "warning"].contains(&category).then(|| Self {
            warning: category == "warning",
            spot: Spot::from_one(file, &item["start"]),
            message: item["text"].as_str().unwrap_or_default().to_owned(),
            code: text(&item["code"]),
            source: Some("typescript".to_owned()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_can_be_counted_from_one_wherever_it_is() {
        let far = json!({"line": u64::MAX, "character": 0});
        let spot = Spot::new(File::Outside("/a".to_owned()), &far);
        assert_eq!(spot.line + 1, usize::MAX);
    }

    fn spot(file: File, line: usize) -> Spot {
        Spot {
            file,
            line,
            character: 0,
        }
    }

    #[test]
    fn an_answer_is_sorted_without_duplicates_and_cut() {
        let inside = |path: &str, line| spot(File::Inside(path.to_owned()), line);
        let outside = spot(File::Outside("/a".to_owned()), 0);
        let mut spots = vec![
            outside.clone(),
            inside("b", 2),
            inside("b", 10),
            inside("a", 3),
            inside("b", 2),
        ];
        assert!(!cut_to(&mut spots, 4, |spot| spot));
        assert_eq!(
            spots,
            [inside("a", 3), inside("b", 2), inside("b", 10), outside]
        );
        assert!(cut_to(&mut spots, 1, |spot| spot));
        assert_eq!(spots, [inside("a", 3)]);
    }

    #[test]
    fn an_answer_stays_below_the_size_a_model_is_shown() {
        let answer = |count: usize, also_in: Vec<(bool, Value)>| {
            Answer {
                list: "locations",
                items: vec![json!({"text": "\"é".repeat(100)}); count],
                more: false,
                also_in,
                note: Some("é".repeat(5000)),
                revision: RevisionId::new("rev").unwrap(),
            }
            .into_value()
        };
        let small = answer(3, Vec::new());
        assert_eq!(small["locations"].as_array().unwrap().len(), 3);
        assert_eq!(small["complete"], false);
        assert!(small.get("more").is_none() && small.get("also_in").is_none());
        for (length, listed) in [(100, 20), (3900, 2)] {
            let file = beside(&"\"".repeat(length / 2), Some(&[1_000_000; 11]));
            assert_eq!(file["lines"], json!(vec![1_000_001; 10]));
            assert_eq!(file["more"], true);
            let large = answer(1000, vec![(true, file); 21]);
            assert_eq!(large["more"], true);
            assert!(large.to_string().len() < 60 * 1024);
            assert!(large["locations"].as_array().unwrap().len() > 100);
            assert_eq!(large["also_in"].as_array().unwrap().len(), listed);
            assert_eq!(large["also_in_count"], 21);
        }
        let few = answer(1, vec![(false, beside("a", Some(&[0, 2]))); 20]);
        assert_eq!(few["also_in"][19], json!({"path": "a", "lines": [1, 3]}));
        assert_eq!(few["also_in"].as_array().unwrap().len(), 20);
        assert!(few.get("also_in_count").is_none());

        // What matters more is kept, and the order stays.
        let file = |path: usize, last| (last, beside(&path.to_string(), Some(&[0])));
        let files = (0..30).map(|path| file(path, path % 10 != 9)).collect();
        let kept = answer(1, files);
        let paths = kept["also_in"].as_array().unwrap().iter();
        let paths: Vec<&str> = paths.map(|file| file["path"].as_str().unwrap()).collect();
        let expected: Vec<String> = (0..18)
            .chain([19, 29])
            .map(|path| path.to_string())
            .collect();
        assert_eq!(paths, expected);
        let lines = [30, 20, 10, 1, 2, 3, 4, 5, 6, 7, 8];
        let listed = json!([2, 3, 4, 5, 6, 7, 8, 11, 21, 31]);
        assert_eq!(beside("a", Some(&lines))["lines"], listed);
    }

    #[test]
    fn errors_come_before_warnings() {
        let item = |severity: u64, line: u64| json!({"severity": severity, "message": "m", "code": 1, "range": {"start": {"line": line}}});
        let file = File::Inside("a".to_owned());
        let mut problems: Vec<Problem> = [item(2, 0), item(1, 5), item(1, 1)]
            .iter()
            .map(|item| Problem::parse(item, file.clone()))
            .collect();
        cut_to(&mut problems, 10, |problem| problem);
        let lines: Vec<usize> = problems.iter().map(|problem| problem.spot.line).collect();
        assert_eq!(lines, [1, 5, 0]);
        assert_eq!(problems[0].code.as_deref(), Some("1"));
        let hint = json!({"category": "suggestion", "start": {"line": 1, "offset": 1}});
        assert_eq!(Problem::from_tsserver(&hint, file), None);
    }

    #[test]
    fn kinds_have_names() {
        for (number, name) in [
            (1, "file"),
            (12, "function"),
            (26, "type parameter"),
            (0, "symbol"),
            (27, "symbol"),
        ] {
            assert_eq!(kind(&json!(number)), name);
        }
    }
}
