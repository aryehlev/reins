//! The names of one symbol. An import or an export can give it another one, as in
//! `from core import charge as pay`, and a server that is asked about one name does not always
//! list the uses of the others.

use std::collections::{BTreeMap, BTreeSet};

use tokio::time::Instant;

use crate::answer::{Lines, Spot};
use crate::ask::{Stop, Turn, INSTEAD, LATER};
use crate::preset::Projects;
use crate::text::{
    imported, middle, to_character, to_column, without_mark, word_at, word_start, Import, Mentions,
    Name, Rename,
};

/// How many names of one symbol are looked for.
const MAX_NAMES: usize = 6;
/// The ends of the files that only declare what is written elsewhere.
const DECLARATIONS: [&str; 3] = [".d.ts", ".d.mts", ".d.cts"];

/// Files with some names in their text; `None` for one that is too large to be read.
pub(crate) type Named<'a> = [(&'a String, Option<Mentions>)];

/// A name in the file `path`.
pub(crate) struct Asked<'a> {
    pub path: &'a str,
    pub name: Name,
}

/// Where the places of an answer are.
struct Places<'a>(BTreeMap<(&'a str, usize), Vec<usize>>);

impl<'a> Places<'a> {
    fn new(spots: &'a [Spot]) -> Self {
        let mut places: BTreeMap<_, Vec<usize>> = BTreeMap::new();
        for spot in spots {
            if let Some(place) = spot.inside() {
                places.entry(place).or_default().push(spot.character);
            }
        }
        Self(places)
    }

    /// Whether `name` in the file `path` is one of them. A place can be one character off: before
    /// the name for a quote, behind its start for a byte order mark that a server counts.
    fn has(&self, path: &str, name: &Name) -> bool {
        self.has_at(path, name.line, name.character)
    }

    fn has_at(&self, path: &str, line: usize, character: usize) -> bool {
        let near = character.saturating_sub(1)..=character + 1;
        let starts = self.0.get(&(path, line));
        starts.is_some_and(|starts| starts.iter().any(|start| near.contains(start)))
    }

    fn has_one_of(&self, path: &str, rename: &Rename) -> bool {
        self.has(path, &rename.from) || self.has(path, &rename.to)
    }
}

/// The import or export that gives a symbol the name that is asked about.
pub(crate) struct Origin {
    path: String,
    rename: Rename,
}

impl Origin {
    /// The note for an answer that has only the uses of this name.
    pub fn note(&self) -> String {
        let Rename { from, to } = &self.rename;
        let (what, there) = match &from.word[..] {
            "default" => (
                "a default export".to_owned(),
                "where that is defined".to_owned(),
            ),
            from => (format!("{from:?}"), format!("at {from:?} there")),
        };
        let (path, line) = (&self.path, to.line + 1);
        let word = &to.word;
        format!(
            "{word:?} is another name for {what}, given in {path}:{line}; ask {there} for all uses"
        )
    }
}

fn renames<'a>(named: &'a Named<'a>) -> impl Iterator<Item = (&'a str, &'a Rename)> + Clone {
    named.iter().flat_map(|(path, found)| {
        let renames = found.iter().flat_map(|found| &found.renames);
        renames.map(move |rename| (&path[..], rename))
    })
}

pub(crate) struct Names {
    /// The one that is asked about comes first.
    pub words: Vec<String>,
    /// Those that the symbol has where it is defined, as far as they are known. The server has
    /// listed the uses of these, so elsewhere they are mostly the names of something else.
    pub first: BTreeSet<String>,
}

impl Names {
    pub fn new(word: &str) -> Self {
        Self {
            words: vec![word.to_owned()],
            first: BTreeSet::new(),
        }
    }

    fn add(&mut self, name: &str) {
        let known = self.words.iter().any(|word| word == name);
        if name != "default" && !known && self.words.len() < MAX_NAMES {
            self.words.push(name.to_owned());
        }
    }

    /// What gives the symbol with the places `spots` the name that is asked about, if something
    /// does.
    pub fn origin(&self, named: &Named<'_>, spots: &[Spot]) -> Option<Origin> {
        let places = Places::new(spots);
        let mut renames = renames(named);
        let origin = renames.find(|(path, rename)| {
            rename.to.word == self.words[0] && places.has_one_of(path, rename)
        });
        origin.map(|(path, rename)| Origin {
            path: path.to_owned(),
            rename: rename.clone(),
        })
    }

    /// Add the names that imports and exports give the symbol with the places `spots`. `named` is
    /// where the known ones are in the text.
    pub fn follow(
        &mut self,
        named: &Named<'_>,
        spots: &[Spot],
        projects: Projects,
        asked: &Asked<'_>,
    ) {
        let places = Places::new(spots);
        // It counts only the uses of the name that is in the definition, whichever it is asked
        // about.
        let cargo = projects == Projects::Cargo;
        for (path, rename) in renames(named) {
            if places.has_one_of(path, rename) {
                if cargo {
                    self.first.insert(rename.from.word.clone());
                }
                self.add(&rename.from.word);
                self.add(&rename.to.word);
            }
        }
        if !matches!(projects, Projects::Cargo | Projects::Python) {
            return;
        }
        // The server does not list what gives another name a third one, so this is read from the
        // text alone. It does list every import of a first name: one that is missing is of
        // something else.
        let first = cargo && places.has(asked.path, &asked.name);
        let word = self.words[0].clone();
        let gives = |rename: &Rename| rename.to.word == word;
        let here = renames(named).any(|(path, rename)| path == asked.path && gives(rename));
        for (path, rename) in renames(named) {
            let (from, to) = (&rename.from.word, &rename.to.word);
            if self.words.contains(from) {
                if !(self.first.contains(from) || (first && *from == word)) {
                    self.add(to);
                }
            } else if cargo && !first && gives(rename) && (path == asked.path || !here) {
                self.add(from);
            }
        }
    }

    /// The lines that `found` has in the file `path` beside `places`, the lines of the answer.
    /// Those that have only a [first](Self::first) name come last; whether there are only such
    /// ones.
    pub fn beside(
        &self,
        path: &str,
        found: &Mentions,
        places: &BTreeSet<(&str, usize)>,
    ) -> (bool, Vec<usize>) {
        let mut lines: BTreeMap<usize, bool> = BTreeMap::new();
        for (line, word) in &found.lines {
            if !places.contains(&(path, *line)) {
                *lines.entry(*line).or_insert(true) &= self.first.contains(&self.words[*word]);
            }
        }
        let mut lines: Vec<(bool, usize)> =
            lines.iter().map(|(line, last)| (*last, *line)).collect();
        lines.sort_unstable();
        let last = lines.first().is_none_or(|(last, _)| *last);
        (last, lines.into_iter().map(|(_, line)| line).collect())
    }
}

/// What the definition of a symbol says about its uses.
#[derive(Default)]
pub(crate) struct Defined {
    /// The names it has there.
    pub first: Vec<String>,
    /// Whether that is all it stands for.
    pub all: bool,
    /// Why that could not be asked.
    pub trouble: Option<String>,
}

/// Add to `spots`, the references to a symbol, those that the server lists where the symbol is
/// defined. Asked about another name of it, a server can list only the uses of that name, or only
/// those of one project. `origin` is what gives it the name that is asked about.
pub(crate) async fn by_definition(
    turn: &Turn,
    asked: &Asked<'_>,
    marks: &str,
    origin: Option<&Origin>,
    spots: &mut Vec<Spot>,
) -> Result<Defined, Stop> {
    let projects = turn.session().server.traits.projects;
    let typescript = projects == Projects::TypeScript;
    let mut found = Defined {
        all: true,
        ..Defined::default()
    };
    match projects {
        // They find what a name stands for by themselves. The places of the first have the name
        // that is in the definition.
        Projects::Go => return Ok(found),
        Projects::Cargo => {
            let mut lines = Lines::new(turn);
            let other =
                |name: &String| !["", "self", "Self", "super", "crate"].contains(&&name[..]);
            if !Places::new(spots).has(asked.path, &asked.name) {
                for spot in &*spots {
                    if let Some(name) = lines.word(spot, marks).await?.filter(other) {
                        found.first.push(name);
                        break;
                    }
                }
            }
            return Ok(found);
        }
        Projects::TypeScript | Projects::Python => {}
        Projects::Root if origin.is_some() => {}
        Projects::Root => return Ok(found),
    }
    let word = &asked.name.word;
    // The server has answered the question itself, whatever it says to this.
    let trouble = |stop| {
        let name = &turn.session().server.name;
        let missing = "so uses under another name can be missing";
        match stop {
            Stop::Failed(_) if turn.session().end().is_none() => Ok(Some(format!(
                "{name} refused to say where {word:?} is defined, {missing}; {INSTEAD}"
            ))),
            Stop::Note(_) if Instant::now() >= turn.until => Ok(Some(format!(
                "{name} did not say in time where {word:?} is defined, {missing}; {LATER}"
            ))),
            // It never can.
            Stop::Note(_) => Ok(None),
            stop => Err(stop),
        }
    };
    let failed = |found: Defined, stop| {
        trouble(stop).map(|trouble| Defined {
            all: false,
            trouble,
            ..found
        })
    };
    // At a call the server for TypeScript gives only the function: in
    // `const charge = function run() {}` that is `run`, and nobody else uses this name.
    let (path, name) = match origin.filter(|_| typescript) {
        Some(origin) => (&origin.path[..], &origin.rename.to),
        None => (asked.path, &asked.name),
    };
    let utf8 = turn.session().link().utf8;
    let character = name.character + middle(&name.word, utf8);
    let defined = match turn.definition(path, name.line, character).await {
        Ok(defined) => defined,
        Err(stop) => return failed(found, stop),
    };
    // The others the server for TypeScript gives are signatures: a constructor, or the type of a
    // function.
    let most = if typescript { 1 } else { defined.len() };
    found.all = !defined.is_empty();
    let mut lines = Lines::new(turn);
    for range in &defined[..most.min(defined.len())] {
        let place = lines.defined(range, marks).await?;
        let (Some((line, character, name)), Some((path, _))) = (place, range.0.inside()) else {
            found.all = false;
            continue;
        };
        let listed = found.first.contains(&name);
        if (name == *word || listed) && spots.contains(&range.0) {
            // It has followed the name.
            if !listed {
                found.first.push(name);
            }
            continue;
        }
        // What is declared there can stand for many files: `declare module "*.css"`.
        if typescript && DECLARATIONS.iter().any(|end| path.ends_with(end)) {
            found.all = false;
            continue;
        }
        let more = match turn.references(path, line, character).await {
            Ok(more) => more,
            Err(stop) => return failed(found, stop),
        };
        // It can also give something else: for a member of `Record<"a", typeof run>` the function
        // `run`, and for a module its first statement.
        let places = Places::new(&more);
        let back = places.has(asked.path, &asked.name)
            || origin.is_some_and(|origin| places.has_one_of(&origin.path, &origin.rename));
        if more.is_empty() || (typescript && !back) {
            found.all = false;
            continue;
        }
        spots.extend(more);
        if !(listed || name.is_empty()) {
            found.first.push(name);
        }
    }
    Ok(found)
}

/// What a server that may refuse it says to a question: `None` when it does, or has no time.
fn some<T>(turn: &Turn, answer: Result<T, Stop>) -> Result<Option<T>, Stop> {
    match answer {
        Ok(answer) => Ok(Some(answer)),
        Err(Stop::Failed(_)) if turn.session().end().is_none() => Ok(None),
        Err(Stop::Note(_)) => Ok(None),
        Err(stop) => Err(stop),
    }
}

/// What is asked once in a question about uses in TypeScript.
#[derive(Default)]
pub(crate) struct Once {
    /// The files whose default export was asked about.
    defaults: BTreeSet<String>,
    /// How many places were checked.
    checked: usize,
    /// Whether what a module exports under a name is the symbol.
    exports: BTreeMap<(String, String), bool>,
}

impl Once {
    /// Add the uses of the default export, where that is only the name of a symbol with the places
    /// `spots`: for `export default charge;` the server lists `module.default` only when it is
    /// asked at the `default`.
    pub async fn add_defaults(
        &mut self,
        turn: &Turn,
        named: &Named<'_>,
        spots: &mut Vec<Spot>,
    ) -> Result<(), Stop> {
        let mut more = Vec::new();
        let places = Places::new(spots);
        for (path, Rename { from, to }) in renames(named) {
            let exports = to.word == "default" && places.has(path, from);
            if exports && self.defaults.len() < MAX_NAMES && self.defaults.insert(path.to_owned()) {
                let uses = turn.references(path, to.line, to.character).await;
                more.extend(some(turn, uses)?.unwrap_or_default());
            }
        }
        spots.extend(more);
        Ok(())
    }

    /// Take out of `spots` the uses of other symbols. When a module passes on all that another one
    /// has, but exports something else under one of the names, the server lists the uses of that
    /// too. It does know where each import leads to. Whether there was time for all of them.
    pub async fn leave_others(
        &mut self,
        turn: &Turn,
        marks: &str,
        asked: &Asked<'_>,
        spots: &mut Vec<Spot>,
    ) -> Result<bool, Stop> {
        if self.checked == spots.len() {
            return Ok(true);
        }
        let mut files: BTreeMap<&str, Vec<&Spot>> = BTreeMap::new();
        for spot in &*spots {
            if let Some((path, _)) = spot.inside() {
                files.entry(path).or_default().push(spot);
            }
        }
        let places = Places::new(spots);
        let mut others: BTreeSet<Spot> = BTreeSet::new();
        let mut in_time = true;
        for (path, here) in files {
            let Some(text) = turn.text(path).await? else {
                continue;
            };
            let text = Text::new(&text, turn.session().link().utf8);
            let here: Vec<(&Spot, usize)> = here
                .into_iter()
                .map(|spot| (spot, text.byte(spot)))
                .collect();
            for import in imported(text.text) {
                if !here.iter().any(|(_, byte)| import.at.contains(byte)) {
                    continue;
                }
                let export = (module(path, import.module), import.from.clone());
                let same = match self.exports.get(&export) {
                    Some(same) => *same,
                    None if Instant::now() >= turn.until => {
                        in_time = false;
                        continue;
                    }
                    None => {
                        let same = leads_to(turn, marks, path, &text, &import, &places).await?;
                        self.exports.insert(export, same);
                        same
                    }
                };
                let of = |byte: usize| {
                    let word = word_at(text.text, byte, marks);
                    import.at.contains(&byte) || import.to.as_deref() == Some(word)
                };
                if !same {
                    let of = here.iter().filter(|(_, byte)| of(*byte));
                    others.extend(of.map(|(spot, _)| (*spot).clone()));
                }
            }
        }
        // What is asked about is a use of itself.
        let others: Vec<Spot> = others.into_iter().collect();
        if !Places::new(&others).has(asked.path, &asked.name) {
            spots.retain(|spot| others.binary_search(spot).is_err());
        }
        self.checked = spots.len();
        Ok(in_time)
    }
}

/// Whether `import` in the file `path` leads to the symbol with these `places`. Yes when that is not
/// known.
async fn leads_to(
    turn: &Turn,
    marks: &str,
    path: &str,
    text: &Text<'_>,
    import: &Import<'_>,
    places: &Places<'_>,
) -> Result<bool, Stop> {
    // The last of its names is the one it has here.
    let start = word_start(text.text, import.at.end, marks);
    let name = &text.text[start..import.at.end];
    let (line, character) = text.place(start);
    let character = character + middle(name, text.utf8);
    let defined = turn.definition(path, line, character).await;
    let defined = some(turn, defined)?.unwrap_or_default();
    let mut lines = Lines::new(turn);
    for range in &defined {
        let Some((path, line)) = range.0.inside() else {
            return Ok(true);
        };
        let declares = DECLARATIONS.iter().any(|end| path.ends_with(end));
        if declares || places.has_at(path, line, range.0.character) {
            return Ok(true);
        }
        let Some((line, character, name)) = lines.defined(range, marks).await? else {
            return Ok(true);
        };
        if places.has_at(path, line, character - middle(&name, text.utf8)) {
            return Ok(true);
        }
    }
    Ok(defined.is_empty())
}

/// The module that `name` stands for in the file `path`. Only a relative one is the same in the
/// files of another directory.
fn module(path: &str, name: &str) -> String {
    let directory = path.rsplit_once('/').map_or("", |(directory, _)| directory);
    if !name.starts_with('.') {
        return format!("{directory}:{name}");
    }
    let mut parts: Vec<&str> = directory
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    for part in name.split('/') {
        match part {
            "" | "." => {}
            ".." if parts.last().is_some_and(|part| *part != "..") => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    parts.join("/")
}

/// A text and where its lines begin.
struct Text<'a> {
    text: &'a str,
    starts: Vec<usize>,
    utf8: bool,
}

impl<'a> Text<'a> {
    fn new(text: &'a str, utf8: bool) -> Self {
        let text = without_mark(text);
        let ends = text.match_indices('\n').map(|(at, _)| at + 1);
        Self {
            text,
            starts: std::iter::once(0).chain(ends).collect(),
            utf8,
        }
    }

    /// The byte that `spot` begins at.
    fn byte(&self, spot: &Spot) -> usize {
        let Some(start) = self.starts.get(spot.line) else {
            return self.text.len();
        };
        let line = self.text[*start..].split('\n').next().unwrap_or_default();
        let column = to_column(line, spot.character, self.utf8);
        let byte = line.char_indices().nth(column - 1);
        start + byte.map_or(line.len(), |(byte, _)| byte)
    }

    /// The line and the character of the byte `at`.
    fn place(&self, at: usize) -> (usize, usize) {
        let line = self.starts.partition_point(|start| *start <= at) - 1;
        let start = self.starts[line];
        (
            line,
            to_character(&self.text[start..], at - start, self.utf8),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_module_has_one_name_in_every_file() {
        for (path, name, same) in [
            ("src/a/b.ts", "../index", "src/index"),
            ("src/c.ts", "./index", "src/index"),
            ("src/a/b/c.ts", "../../index/", "src/index"),
            ("a.ts", ".", ""),
            ("a.ts", "../b", "../b"),
            ("a.ts", "../../b", "../../b"),
            ("src/a.ts", "b/c", "src:b/c"),
        ] {
            assert_eq!(module(path, name), same, "{name} in {path}");
        }
    }
}
