//! The four tools.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use reins_core::call::{CancelToken, ProgressSink};
use reins_core::error::errors;
use reins_core::tool::{Tool, ToolCall, ToolOutput};
use reins_core::workspace::Workspace;
use reins_protocol::common::{IsolationLevel, ToolSpec, WorkspaceKind};
use reins_protocol::ident::RevisionId;
use reins_protocol::{ErrorCode, ErrorObject};
use reins_tools::DirWorkspace;
use serde_json::{json, Map, Value};
use tokio::task::JoinSet;
use tokio::time::Instant;

use crate::answer::{beside, cut_to, outline, Answer, File, Lines, Problem, Spot, Symbol};
use crate::ask::{Stop, Turn, AGAIN, INSTEAD, LATER};
use crate::check::{Check, Joined};
use crate::config::{extension, Server, MAX_MS};
use crate::pool::{LanguageServers, Subject};
use crate::preset::{Diagnostics, Open, Projects};
use crate::spec::spec;
use crate::sync::{directory, Files, MAX_TEXT_BYTES};
use crate::text::{
    cut, find_symbol, last_part, lines, mentions, shown, to_character, word_at, Mentions,
};

const DEFAULT_LIMIT: usize = 100;
pub(crate) const MAX_LIMIT: u64 = 1000;
/// The last line there is in the protocol.
const MAX_LINE: u64 = i32::MAX as u64;
/// How many names of one symbol are looked for.
const MAX_NAMES: usize = 6;
/// The ends of the files that only declare what is written elsewhere.
const DECLARATIONS: [&str; 3] = [".d.ts", ".d.mts", ".d.cts"];
/// What is left of a call's deadline when the waiting ends, for the answer that says so.
const MARGIN: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Question {
    Definition,
    References,
    Symbols,
    Diagnostics,
}

struct CodeTool {
    servers: Arc<LanguageServers>,
    question: Question,
    spec: ToolSpec,
}

pub(crate) fn all(servers: &Arc<LanguageServers>) -> Vec<Arc<dyn Tool>> {
    use Question::{Definition, Diagnostics, References, Symbols};
    let tool = |question| -> Arc<dyn Tool> {
        Arc::new(CodeTool {
            servers: servers.clone(),
            question,
            spec: spec(question),
        })
    };
    [Definition, References, Symbols, Diagnostics]
        .map(tool)
        .into()
}

/// A file and a symbol on one of its lines.
struct Target<'a> {
    path: &'a str,
    line: usize,
    symbol: &'a str,
}

impl Target<'_> {
    /// Where the symbol is in `text`: the line from 0, its text, and a byte of it.
    fn find<'t>(&self, text: &'t str, marks: &str) -> Result<(usize, &'t str, usize), ErrorObject> {
        let lines = lines(text);
        let Some(line) = lines.get(self.line - 1) else {
            let count = text.lines().count();
            return Err(invalid_at(
                "line",
                format!("{} has {count} lines, not {}", self.path, self.line),
            ));
        };
        let Some(byte) = find_symbol(line, self.symbol, marks) else {
            let (symbol, number) = (cut(self.symbol, 100), self.line);
            return Err(invalid_at(
                "symbol",
                format!(
                    "{symbol:?} is not on line {number}, which is: {}",
                    shown(line)
                ),
            ));
        };
        Ok((self.line - 1, line, byte))
    }
}

/// What one server found for a question about the whole workspace.
struct Part {
    symbols: Vec<Symbol>,
    problems: Vec<(Problem, Value)>,
    note: Option<String>,
    revision: RevisionId,
}

#[async_trait]
impl Tool for CodeTool {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    fn contained(&self) -> Option<Vec<IsolationLevel>> {
        Some(vec![IsolationLevel::None, IsolationLevel::Process])
    }

    fn check(&self, args: &Map<String, Value>) -> Result<(), ErrorObject> {
        let given = |name: &str| args.get(name).is_some_and(|value| !value.is_null());
        if self.question == Question::Symbols && given("path") == given("query") {
            return Err(errors::validation_failed(
                "input",
                "give either path, for the symbols of a file, or query, for a search by name",
            ));
        }
        Ok(())
    }

    async fn invoke(
        &self,
        call: ToolCall,
        _progress: ProgressSink,
        cancel: CancelToken,
    ) -> Result<ToolOutput, ErrorObject> {
        self.check(&call.args)?;
        // Whatever is given up here leaves nothing half done: what a server is told is told by a
        // task, and requests in flight are cancelled when they are dropped.
        let answer = tokio::select! {
            answer = self.answer(&call) => answer?,
            () = cancel.cancelled() => return Err(errors::cancelled(self.spec.name.as_str())),
        };
        Ok(ToolOutput::new(answer.into_value()))
    }
}

impl CodeTool {
    async fn answer(&self, call: &ToolCall) -> Result<Answer, ErrorObject> {
        let subject = self.subject(call)?;
        let args = &call.args;
        let given = number(args, "limit", MAX_LIMIT)?;
        let limit = given.unwrap_or(DEFAULT_LIMIT);
        let path = match string(args, "path")? {
            Some(path) => Some(reins_tools::path::normalize(path).map_err(|reason| {
                let message = format!("the path {path:?} {reason}");
                errors::validation_failed("input", message).with_data("file", path)
            })?),
            None => None,
        };
        let answer = match (self.question, &path) {
            (Question::Definition | Question::References, path) => {
                let path = path.as_deref().ok_or_else(|| missing("path"))?;
                let target = Target {
                    path,
                    line: number(args, "line", MAX_LINE)?.ok_or_else(|| missing("line"))?,
                    symbol: string(args, "symbol")?.ok_or_else(|| missing("symbol"))?,
                };
                self.locations(&subject, &target, limit).await
            }
            (Question::Symbols, Some(path)) => {
                self.outline(&subject, path, given.unwrap_or(usize::MAX))
                    .await
            }
            (Question::Diagnostics, Some(path)) => self.problems(&subject, path, limit).await,
            (Question::Symbols, None) => {
                let query = string(args, "query")?.ok_or_else(|| missing("query"))?;
                self.everywhere(&subject, Some(query), limit).await
            }
            (Question::Diagnostics, None) => self.everywhere(&subject, None, limit).await,
        };
        let mut answer = match answer {
            Ok(answer) => answer,
            Err(Stop::Failed(mut error)) => {
                self.advise(&path, &mut error.message);
                return Err(error);
            }
            Err(Stop::Note(note)) => Answer {
                list: self.list(),
                items: Vec::new(),
                more: false,
                also_in: Vec::new(),
                note: Some(note),
                revision: subject.workspace.revision().await?,
            },
        };
        if let Some(note) = &mut answer.note {
            self.advise(&path, note);
        }
        Ok(answer)
    }

    /// Make the advice in `text` fit this question: a search by text finds no errors, and an
    /// outline needs no other file.
    fn advise(&self, path: &Option<String>, text: &mut String) {
        const SEARCH: [&str; 2] = ["use workspace.search instead", "use workspace.search"];
        let (instead, search) = match (self.question, path) {
            (Question::Diagnostics, _) => ("; only a check shows all errors", &SEARCH[..]),
            (Question::Symbols, Some(_)) => ("", &[][..]),
            _ => return,
        };
        *text = text.replace(LATER, "ask again later");
        for end in [INSTEAD, AGAIN].iter().chain(search) {
            *text = text.replace(&format!("; {end}"), instead);
        }
    }

    fn list(&self) -> &'static str {
        match self.question {
            Question::Definition | Question::References => "locations",
            Question::Symbols => "symbols",
            Question::Diagnostics => "diagnostics",
        }
    }

    fn subject(&self, call: &ToolCall) -> Result<Subject, ErrorObject> {
        let tool = &call.tool;
        let Some(workspace) = call.workspace.clone() else {
            let message = format!("{tool} needs a workspace and the run has none");
            return Err(ErrorObject::new(ErrorCode::ToolFailed, message));
        };
        let on_disk = workspace.as_any();
        let on_disk = on_disk.and_then(|any| any.downcast_ref::<DirWorkspace>());
        let (Some(directory), Some(root)) = (on_disk, workspace.root()) else {
            let what = "runs programs and needs a workspace on a directory (local or disposable)";
            return Err(ErrorObject::new(
                ErrorCode::ToolFailed,
                format!("{tool} {what}"),
            ));
        };
        let owner = (directory.kind() != WorkspaceKind::Local)
            .then(|| (directory.run().clone(), directory.id().clone()));
        let now = Instant::now();
        let deadline = Duration::from_millis(match call.deadline_ms {
            0 => MAX_MS,
            deadline => deadline,
        });
        let until = now + (deadline - MARGIN.min(deadline / 2));
        let wait = now + Duration::from_millis(self.servers.options().wait_ms);
        Ok(Subject {
            workspace,
            root,
            released: self.servers.released(owner.as_ref()),
            owner,
            asked: now,
            wait: wait.min(until),
            until,
        })
    }

    /// The server for the file `path`.
    fn server(&self, path: &str) -> Result<&Arc<Server>, ErrorObject> {
        let mut servers = self.servers.servers().iter();
        servers
            .find(|server| server.language(path).is_some())
            .ok_or_else(|| {
                let files = match extension(path) {
                    Some(extension) => format!(".{} files", cut(extension, 20)),
                    None => "files without an extension".to_owned(),
                };
                let message = format!(
                    "no language server handles {files} here; configured: {}; use workspace.search",
                    self.configured()
                );
                errors::validation_failed("input", message).with_data("file", path)
            })
    }

    /// The servers there are, for messages.
    fn configured(&self) -> String {
        let servers = self.servers.servers().iter();
        let servers: Vec<String> = servers.map(|server| server.describe()).collect();
        servers.join(", ")
    }

    async fn locations(
        &self,
        subject: &Subject,
        target: &Target<'_>,
        limit: usize,
    ) -> Result<Answer, Stop> {
        let path = target.path;
        let server = self.server(path)?;
        let marks = server.marks(path);
        // A mistake in the arguments is said at once, not after a server has loaded.
        let now = subject.workspace.read_limited(path, MAX_TEXT_BYTES).await?;
        let (bytes, size) = now.ok_or_else(|| errors::not_found("file", "file", path))?;
        if let (true, Ok(text)) = (bytes.len() as u64 == size, std::str::from_utf8(&bytes)) {
            target.find(text, marks)?;
        }
        let open = match server.traits.open {
            Open::Always => vec![path.to_owned()],
            _ => Vec::new(),
        };
        let wide = self.question == Question::References;
        let turn = self.servers.turn(server, subject, open, wide).await?;
        let content = turn.content(path).await?;
        let (line, text, byte) = target.find(&content, marks)?;
        let character = to_character(text, byte, turn.session().link().utf8);
        let mut params = json!({
            "textDocument": turn.document(path),
            "position": {"line": line, "character": character},
        });
        let method = if wide {
            params["context"] = json!({"includeDeclaration": true});
            "textDocument/references"
        } else {
            "textDocument/definition"
        };
        let word = word_at(text, byte, marks);
        let mut words = vec![word.to_owned()];
        let mut named = match wide && !word.is_empty() {
            true => turn.having(|text| mentions(text, &words, marks)).await?,
            false => Vec::new(),
        };
        let mut missed = turn.missed(named.iter().map(|(path, _)| *path)).await?;
        let answer = turn.ask(method, params.clone()).await;
        let spots = answer.as_ref().map(|answer| turn.locations(answer));
        let mut spots = spots.unwrap_or_default();

        let mut another = None;
        if wide && !word.is_empty() && !spots.is_empty() {
            let origin = names(&mut words.clone(), &named, &spots, None);
            let (names, all) =
                by_definition(&turn, word, params, marks, origin.is_some(), &mut spots).await?;
            words.extend(names.into_iter().filter(|name| name != word));
            // A server that lists what is outside of the workspace follows the name to there.
            let inside = spots.iter().all(|spot| spot.inside().is_some());
            another = origin
                .filter(|_| !all && inside)
                .map(|origin| origin.note(word));
        }
        // An import among the places can give one more name to look for.
        let counts_first_only = (server.traits.projects == Projects::Cargo).then_some(path);
        let mut known = 1;
        loop {
            if words.len() > known {
                known = words.len();
                let before: BTreeSet<&String> = named.iter().map(|(path, _)| *path).collect();
                named = turn.having(|text| mentions(text, &words, marks)).await?;
                let paths = named.iter().map(|(path, _)| *path);
                let new = paths.filter(|path| !before.contains(path));
                missed.extend(turn.missed(new).await?);
            }
            names(&mut words, &named, &spots, counts_first_only);
            if words.len() == known {
                break;
            }
        }
        let places: BTreeSet<_> = spots.iter().filter_map(Spot::inside).collect();
        let also_in = named.into_iter().filter_map(|(path, found)| {
            let Some(Mentions { mut lines, .. }) = found else {
                return Some(beside(path, None));
            };
            lines.retain(|line| !places.contains(&(path, *line)));
            (!lines.is_empty()).then(|| beside(path, Some(&lines)))
        });
        let also_in = also_in.collect();
        let mut before = lines(&content);
        before.truncate(line);
        before.push(&text[..byte]);
        let moved = moved(server, &before);
        let mut note = if spots.is_empty() && !turn.covers(path).await? {
            Some(turn.left_out(path))
        } else {
            match answer {
                // Its line may be shorter than the place that is asked about.
                Err(Stop::Failed(_)) if moved.is_some() && turn.session().end().is_none() => {}
                answer => drop(answer?),
            }
            turn.note(wide).or_else(|| turn.without(&missed))
        };
        if wide && note.is_none() {
            note = turn.apart(&spots);
        }
        if spots.is_empty() && note.is_none() && moved.is_none() {
            // It is a name of something, if only of itself.
            let (name, symbol) = (&server.name, cut(target.symbol, 100));
            let what = "finds nothing for";
            note = Some(format!(
                "{name} {what} {symbol:?} there; use workspace.search"
            ));
        }
        let notes: Vec<String> = [moved, another, note].into_iter().flatten().collect();
        let note = (!notes.is_empty()).then(|| notes.join(". "));

        let more = cut_to(&mut spots, limit, |spot| spot);
        let mut lines = Lines::new(&turn);
        let mut items = Vec::new();
        for spot in &spots {
            items.push(lines.location(spot).await?);
        }
        Ok(Answer {
            also_in,
            ..self.of(&turn, items, more, note)
        })
    }

    fn of(&self, turn: &Turn, items: Vec<Value>, more: bool, note: Option<String>) -> Answer {
        Answer {
            list: self.list(),
            items,
            more,
            also_in: Vec::new(),
            note,
            revision: turn.revision(),
        }
    }

    async fn outline(&self, subject: &Subject, path: &str, limit: usize) -> Result<Answer, Stop> {
        let server = self.server(path)?;
        let open = match server.traits.open {
            Open::Always => vec![path.to_owned()],
            _ => Vec::new(),
        };
        let turn = self.servers.turn(server, subject, open, false).await?;
        turn.content(path).await?;
        let params = json!({"textDocument": turn.document(path)});
        let answer = turn.ask("textDocument/documentSymbol", params).await?;
        let mut symbols = outline(&answer, path, &turn);
        let more = symbols.len() > limit;
        symbols.truncate(limit);
        let items = symbols.iter().filter_map(Symbol::to_value).collect();
        Ok(self.of(&turn, items, more, turn.note(false)))
    }

    /// The problems of one file.
    async fn problems(&self, subject: &Subject, path: &str, limit: usize) -> Result<Answer, Stop> {
        let server = self.server(path)?;
        let open = match server.traits.open {
            Open::Never | Open::Changed => Vec::new(),
            Open::ForDiagnostics | Open::Always => vec![path.to_owned()],
        };
        loop {
            let turn = self
                .servers
                .turn(server, subject, open.clone(), false)
                .await?;
            turn.content(path).await?;
            let found = turn.problems(path).await;
            let cargo = server.traits.diagnostics == Diagnostics::Flycheck;
            // Cargo has nothing to say of a file it does not build, and that looks like no errors.
            if (cargo || matches!(found, Err(Stop::Failed(_)))) && !turn.covers(path).await? {
                return Err(Stop::Note(turn.left_out(path)));
            }
            let mut found = found?;
            let silent = turn.is_silent(path).then(|| turn.silent(path));
            let note = silent.or_else(|| turn.note(false));
            let mut answer = self.of(&turn, Vec::new(), false, note);
            let mut problems = Vec::new();
            if cargo {
                // The compiler finds what the server does not: a use of what is gone.
                match Check::wait(turn, subject.wait, self.check_limit()).await? {
                    Joined::Changed => continue,
                    Joined::Late => {
                        let what = "the check with cargo is still running, and only what the \
                                    server finds by itself is listed; ask again later";
                        answer.note = Some(what.to_owned());
                    }
                    Joined::Done(report) => {
                        problems.extend(report.problems.iter().filter(|(problem, _)| {
                            matches!(&problem.spot.file, File::Inside(at) if at == path)
                        }).cloned());
                        let doubt = report.doubt(&mut found);
                        answer.note = report.note.clone().or(doubt).or(answer.note);
                    }
                }
            }
            // Both find some errors, in different words.
            let found = found.into_iter().filter(|(new, _)| {
                let same = |(old, _): &(Problem, Value)| {
                    old.spot.line == new.spot.line && old.code == new.code
                };
                new.code.is_none() || !problems.iter().any(same)
            });
            let found: Vec<_> = found.collect();
            problems.extend(found);
            answer.more = cut_to(&mut problems, limit, |(problem, _)| problem);
            answer.items = values(problems);
            return Ok(answer);
        }
    }

    /// How long a check may go on when nobody waits for it.
    fn check_limit(&self) -> Duration {
        Duration::from_millis(self.servers.options().idle_ms)
    }

    /// Ask every server that handles a file of the workspace: for the symbols whose name contains
    /// `query`, or for the problems.
    async fn everywhere(
        &self,
        subject: &Subject,
        query: Option<&str>,
        limit: usize,
    ) -> Result<Answer, Stop> {
        let (revision, files) = directory(&*subject.workspace)?.manifest().await?;
        let mut parts = JoinSet::new();
        for (index, server) in self.servers.servers().iter().enumerate() {
            if files.keys().any(|path| server.language(path).is_some()) {
                let (servers, server) = (self.servers.clone(), server.clone());
                let (subject, limit) = (subject.clone(), self.check_limit());
                // A name with its path is looked for by its last part.
                let query = query.map(|query| last_part(query).to_owned());
                parts.spawn(async move {
                    let part = match &query {
                        Some(query) => symbols(&servers, &server, &subject, query).await,
                        None => everything(&servers, &server, &subject, limit).await,
                    };
                    (index, server.name.clone(), part)
                });
            }
        }
        if parts.is_empty() {
            return Err(Stop::Note(format!(
                "no configured language server handles a file of this workspace; configured: {}; \
                 use workspace.search",
                self.configured()
            )));
        }
        let mut done = Vec::new();
        while let Some(part) = parts.join_next().await {
            done.push(part.map_err(|_| errors::internal("asking a language server failed"))?);
        }
        done.sort_by_key(|(index, ..)| *index);

        let (mut found, mut notes, mut errors) = (Vec::new(), Vec::new(), Vec::new());
        for (_, name, part) in done {
            match part {
                Ok(part) => {
                    notes.extend(part.note.clone());
                    found.push(part);
                }
                Err(Stop::Note(note)) => notes.push(note),
                Err(Stop::Failed(error)) => {
                    // One server that does not work leaves what the others found.
                    let message = &error.message;
                    errors.push((format!("{name} could not be asked: {message}"), error));
                }
            }
        }
        if found.is_empty() && notes.is_empty() {
            let (_, error) = errors.swap_remove(0);
            return Err(error.into());
        }
        notes.extend(errors.into_iter().map(|(note, _)| note));
        let revision = found.first().map_or(revision, |part| part.revision.clone());
        if found.iter().any(|part| part.revision != revision) {
            notes.push("the files changed while the servers were asked; ask again".to_owned());
        }
        let (items, more) = match query {
            Some(query) => {
                let symbols = found.into_iter().flat_map(|part| part.symbols);
                named(symbols.collect(), last_part(query), limit)
            }
            None => {
                notes.extend(self.unread(&files));
                let problems = found.into_iter().flat_map(|part| part.problems);
                let mut problems: Vec<_> = problems.collect();
                let more = cut_to(&mut problems, limit, |(problem, _)| problem);
                (values(problems), more)
            }
        };
        Ok(Answer {
            list: self.list(),
            items,
            more,
            also_in: Vec::new(),
            note: (!notes.is_empty()).then(|| notes.join(". ")),
            revision,
        })
    }

    /// For each server the note about the sources in `files` that it does not read and that no
    /// other one handles.
    fn unread<'a>(&'a self, files: &'a Files) -> impl Iterator<Item = String> + 'a {
        let servers = self.servers.servers();
        let here = |path: &str| servers.iter().any(|server| server.language(path).is_some());
        let paths: Vec<&String> = files.keys().filter(|path| !here(path)).collect();
        let used = servers.iter().filter(|server| {
            let mut paths = files.keys();
            paths.any(|path| server.language(path).is_some())
        });
        used.filter_map(move |server| {
            let unread = |path: &&&String| {
                extension(path).is_some_and(|name| server.traits.unread.contains(&name))
            };
            let first = paths.iter().find(unread)?;
            let (name, count) = (&server.name, paths.iter().filter(unread).count());
            let what = "sources with code in its language, such as";
            Some(format!(
                "{name} does not read {count} {what} {first}; only a check finds their errors"
            ))
        })
    }
}

/// The note for a symbol with a character in the lines `before` it at which only the server ends a
/// line.
fn moved(server: &Server, before: &[&str]) -> Option<String> {
    let ends: &[char] = match server.traits.projects {
        Projects::Python => &['\r'],
        Projects::TypeScript => &['\r', '\u{2028}', '\u{2029}'],
        _ => &[],
    };
    before.iter().any(|line| line.contains(ends)).then(|| {
        let name = &server.name;
        let what = "also ends a line at a character that is in this file before the symbol, so it \
                    may have been asked about something else";
        format!("{name} {what}; use workspace.search")
    })
}

/// The line of an import or an export that gives a symbol the name that is asked about.
struct Origin {
    path: String,
    line: usize,
    /// What it is called before: `default` for a default export.
    from: String,
}

impl Origin {
    /// The note for an answer that has only the uses of the name `word`.
    fn note(&self, word: &str) -> String {
        let (what, there) = match &self.from[..] {
            "default" => (
                "a default export".to_owned(),
                "where that is defined".to_owned(),
            ),
            from => (format!("{from:?}"), format!("at {from:?} there")),
        };
        let (path, line) = (&self.path, self.line + 1);
        format!(
            "{word:?} is another name for {what}, given in {path}:{line}; ask {there} for all uses"
        )
    }
}

/// Add to `words`, the names of a symbol, those that the imports and exports among its places
/// `spots` give it. `named` is where the words are in the text. Returned is what gives it the first
/// one.
///
/// `rust-analyzer` counts only the uses of the name that is in the definition, whichever it is asked
/// about. So with it, for a question about the file `asked`, the names are followed from the text
/// alone, and in both directions.
fn names(
    words: &mut Vec<String>,
    named: &[(&String, Option<Mentions>)],
    spots: &[Spot],
    asked: Option<&str>,
) -> Option<Origin> {
    let places: BTreeSet<_> = spots.iter().filter_map(Spot::inside).collect();
    let renames = named.iter().flat_map(|(path, found)| {
        let renames = found.iter().flat_map(|found| &found.renames);
        renames.map(move |(line, from, to)| (*path, *line, from, to))
    });
    let origin = renames.clone().find(|(path, line, _, to)| {
        **to == words[0] && (places.contains(&(*path, *line)) || asked == Some(&path[..]))
    });
    for (path, line, from, to) in renames {
        // The definition has another name than the first one, or none of the others.
        let given = match *from == words[0] {
            true => origin.is_some(),
            false => words.contains(from) || (*to == words[0] && asked == Some(&path[..])),
        };
        if !(places.contains(&(path, line)) || (asked.is_some() && given)) {
            continue;
        }
        let name = match asked.is_some() && words.contains(to) {
            true => from,
            false => to,
        };
        if words.len() < MAX_NAMES && !words.contains(name) {
            words.push(name.clone());
        }
    }
    origin.map(|(path, line, from, _)| Origin {
        path: path.clone(),
        line,
        from: from.clone(),
    })
}

/// Add to `spots`, the references to a symbol, those that the server lists where the symbol is
/// defined. Asked about another name of it, a server can list only the uses of that name, or only
/// those of one project. `renamed` is whether the text shows that it is another name, and `params`
/// where it is. Returned are the names it has there, and whether that is all it stands for.
async fn by_definition(
    turn: &Turn,
    word: &str,
    params: Value,
    marks: &str,
    renamed: bool,
    spots: &mut Vec<Spot>,
) -> Result<(Vec<String>, bool), Stop> {
    let projects = turn.session().server.traits.projects;
    let typescript = projects == Projects::TypeScript;
    match projects {
        // They find what a name stands for by themselves.
        Projects::Cargo | Projects::Go => return Ok((Vec::new(), true)),
        Projects::TypeScript | Projects::Python => {}
        Projects::Root if renamed => {}
        Projects::Root => return Ok((Vec::new(), true)),
    }
    // A server that cannot do this has still answered the question itself.
    let known = |stop| match stop {
        Stop::Failed(_) if turn.session().end().is_none() => Ok(()),
        Stop::Note(_) if Instant::now() < turn.until => Ok(()),
        stop => Err(stop),
    };
    let defined = match turn.ask("textDocument/definition", params).await {
        Ok(answer) => turn.ranges(&answer),
        Err(stop) => known(stop).map(|()| Vec::new())?,
    };
    // The others the server for TypeScript gives are signatures: a constructor, or the type of a
    // function.
    let most = if typescript { 1 } else { defined.len() };
    let (mut names, mut all) = (Vec::new(), !defined.is_empty());
    let mut lines = Lines::new(turn);
    for range in &defined[..most.min(defined.len())] {
        let place = lines.defined(range, marks).await?;
        let (Some((character, name)), Some((path, line))) = (place, range.0.inside()) else {
            all = false;
            continue;
        };
        if name == word && spots.contains(&range.0) {
            // It has followed the name.
            continue;
        }
        // What is declared there can stand for many files: `declare module "*.css"`.
        if typescript && DECLARATIONS.iter().any(|end| path.ends_with(end)) {
            all = false;
            continue;
        }
        let more = match turn.references(path, line, character).await {
            Ok(more) => more,
            Err(stop) => known(stop).map(|()| Vec::new())?,
        };
        all &= !more.is_empty();
        spots.extend(more);
        if !name.is_empty() && !names.contains(&name) {
            names.push(name);
        }
    }
    Ok((names, all))
}

/// The symbols one server finds for `query`.
async fn symbols(
    servers: &Arc<LanguageServers>,
    server: &Arc<Server>,
    subject: &Subject,
    query: &str,
) -> Result<Part, Stop> {
    let turn = servers.turn(server, subject, Vec::new(), true).await?;
    let folded = query.to_lowercase();
    let named = turn.having(|text| text.to_lowercase().contains(&folded).then_some(()));
    let named: Vec<&String> = named.await?.into_iter().map(|(path, _)| path).collect();
    let missed = turn.missed(named.iter().copied()).await?;
    let most = server.traits.symbol_limit;
    type Parse = fn(&Value, &Turn) -> Option<Symbol>;
    let (answer, parse): (_, Parse) = match server.traits.projects {
        // Through the protocol it searches only the project of the file used last.
        Projects::TypeScript => {
            let arguments = json!({"searchValue": query, "maxResultCount": most});
            let answer = turn.tsserver("navto", arguments).await?;
            (answer, Symbol::from_tsserver)
        }
        _ => {
            let params = json!({ "query": query });
            let answer = turn.ask("workspace/symbol", params).await?;
            (answer, Symbol::parse)
        }
    };
    let items = answer.as_array().map_or(&[][..], Vec::as_slice);
    let count = items.len();
    let symbols = items.iter().filter_map(|item| parse(item, &turn));
    let mut symbols: Vec<Symbol> = symbols.collect();
    if server.traits.unknown() {
        symbols = Lines::new(&turn).current(symbols).await?;
    }
    if server.traits.outlines {
        for path in named.iter().filter(|path| !missed.contains(path)) {
            let params = json!({"textDocument": turn.document(path)});
            let answer = turn.ask("textDocument/documentSymbol", params).await?;
            for mut symbol in outline(&answer, path, &turn) {
                // The search has the name without this.
                if let Some(name) = symbol.name.strip_prefix("r#") {
                    symbol.name = name.to_owned();
                }
                // `impl A for B`, `extern "C"` and a region are no names.
                if !["object", "namespace"].contains(&&symbol.kind[..]) {
                    symbols.push(symbol);
                }
            }
        }
    }
    let capped = (count >= most).then(|| {
        let name = &server.name;
        format!("{name} lists at most {most} symbols for a name; ask with more of the name")
    });
    Ok(Part {
        symbols,
        problems: Vec::new(),
        note: capped
            .or_else(|| turn.note(true))
            .or_else(|| turn.without(&missed)),
        revision: turn.revision(),
    })
}

/// Everything one server has to say about the workspace.
async fn everything(
    servers: &Arc<LanguageServers>,
    server: &Arc<Server>,
    subject: &Subject,
    limit: Duration,
) -> Result<Part, Stop> {
    loop {
        let turn = servers.turn(server, subject, Vec::new(), true).await?;
        let revision = turn.revision();
        match Check::wait(turn, subject.wait, limit).await? {
            Joined::Changed => {}
            Joined::Late => {
                let name = &server.name;
                let what = "is still checking the code; ask again later";
                return Err(Stop::Note(format!("{name} {what}")));
            }
            Joined::Done(report) => {
                return Ok(Part {
                    symbols: Vec::new(),
                    problems: report.problems.clone(),
                    note: report.note.clone().or_else(|| report.left_out.clone()),
                    revision,
                })
            }
        }
    }
}

/// The symbols whose name contains `query`, ignoring case; those it is the name of come first.
/// Servers also find names that only resemble it.
fn named(symbols: Vec<Symbol>, query: &str, limit: usize) -> (Vec<Value>, bool) {
    let folded = query.to_lowercase();
    let mut found = Vec::new();
    for symbol in symbols {
        let name = last_part(&symbol.name);
        let (exact, same) = (name == query, name.to_lowercase() == folded);
        if symbol.name.to_lowercase().contains(&folded) {
            if let Some(value) = symbol.to_value() {
                found.push(((!exact, !same, symbol.spot, symbol.name), value));
            }
        }
    }
    let more = cut_to(&mut found, limit, |(key, _)| key);
    (values(found), more)
}

/// What an answer shows of items with what they are ordered by.
fn values<K>(items: Vec<(K, Value)>) -> Vec<Value> {
    items.into_iter().map(|(_, value)| value).collect()
}

fn string<'a>(args: &'a Map<String, Value>, name: &str) -> Result<Option<&'a str>, ErrorObject> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if !text.is_empty() => Ok(Some(text)),
        Some(_) => Err(invalid_at(
            name,
            "it must be a string that is not empty".to_owned(),
        )),
    }
}

/// A whole number from 1 to `most`. For a JSON schema `2.0` is one too.
fn number(args: &Map<String, Value>, name: &str, most: u64) -> Result<Option<usize>, ErrorObject> {
    let Some(value) = args.get(name).filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let whole = value.as_f64().filter(|number| number.fract() == 0.0);
    match whole.map(|number| number as u64) {
        Some(number) if (1..=most).contains(&number) => Ok(Some(number as usize)),
        _ => Err(invalid_at(
            name,
            format!("it must be a whole number from 1 to {most}"),
        )),
    }
}

fn missing(name: &str) -> ErrorObject {
    invalid_at(name, "it is required".to_owned())
}

fn invalid_at(name: &str, reason: String) -> ErrorObject {
    errors::validation_failed_at("input", &format!("/{name}"), format!("{name}: {reason}"))
}

#[cfg(test)]
mod tests {
    use reins_protocol::common::EffectClass;

    use super::*;

    #[test]
    fn a_symbol_that_is_not_on_the_line_is_answered_with_the_line() {
        let target = |line, symbol| Target {
            path: "a.rs",
            line,
            symbol,
        };
        let text = "fn a() {}\n  fn b() {}\n";
        let found = target(2, "b").find(text, "").unwrap();
        assert_eq!(found, (1, "  fn b() {}", 5));
        let error = target(2, "a").find(text, "").unwrap_err();
        assert_eq!(error.code, ErrorCode::ValidationFailed);
        assert_eq!(error.data_member("path"), Some(&json!("/symbol")));
        assert!(error.message.ends_with("which is: fn b() {}"), "{error:?}");
        let error = target(9, "a").find(text, "").unwrap_err();
        assert!(
            error.message.contains("a.rs has 2 lines, not 9"),
            "{error:?}"
        );
    }

    #[test]
    fn a_search_keeps_the_names_that_contain_the_query() {
        let symbol = |name: &str, line| Symbol {
            name: name.to_owned(),
            kind: "function".to_owned(),
            container: None,
            spot: crate::answer::Spot {
                file: File::Inside("a".to_owned()),
                line,
                character: 0,
            },
            end_line: None,
        };
        let symbols = vec![
            symbol("reader", 0),
            symbol("Read", 1),
            symbol("r_e_a_d", 2),
            symbol("pkg.read", 3),
            symbol("pkg.read", 3),
        ];
        let (items, more) = named(symbols, last_part("x::read"), 10);
        let names: Vec<&str> = items
            .iter()
            .map(|item| item["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["pkg.read", "Read", "reader"]);
        assert!(!more);
        assert_eq!(last_part("a.b::"), "a.b::");
    }

    #[test]
    fn the_declarations_are_valid() {
        use Question::{Definition, Diagnostics, References, Symbols};
        for question in [Definition, References, Symbols, Diagnostics] {
            let spec = crate::spec::spec(question);
            assert!(spec.idempotent && spec.output_schema.is_some());
            assert_eq!(spec.effects, [EffectClass::FsRead, EffectClass::Exec]);
            assert_eq!(spec.isolation, Some(IsolationLevel::Process));
        }
    }
}
