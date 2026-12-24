//! One question to one server that is ready: asking until there is an answer, and saying what the
//! answer leaves out.

use std::collections::{BTreeMap, BTreeSet};
use std::future::{poll_fn, Future};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use reins_core::error::errors;
use reins_core::workspace::Workspace;
use reins_protocol::ident::RevisionId;
use reins_protocol::{ErrorCode, ErrorObject};
use reins_tools::objects::Kind;
use serde_json::{json, Value};
use tokio::time::Instant;

use crate::answer::{File, Spot};
use crate::config::extension;
use crate::connection::{End, Failure};
use crate::pool::Lease;
use crate::preset::{Projects, Traits};
use crate::projects::{nearest, parent, representatives};
use crate::session::{lock, Session};
use crate::sync::{bytes_at, text_at, Held, UNREADABLE};
use crate::uri;

/// How many files are opened for the projects and because no project that is loaded has them.
const MAX_LOOSE: usize = 70;
/// About how many files a server is asked at once.
const AT_ONCE: usize = 32;
/// What a note ends with. The tools put something else there where a search by text is no help.
pub(crate) const INSTEAD: &str = "use workspace.search for a full answer";
/// The end of the note about a server that may only need more time.
pub(crate) const AGAIN: &str = "ask again in a moment, or use workspace.search";
/// The end of a note without an answer from a server that needs more time.
pub(crate) const LATER: &str = "use workspace.search now, or ask again later";

/// Why a question has no full answer.
#[derive(Clone, Debug)]
pub(crate) enum Stop {
    /// It could not be answered in time or at all: the note of an answer that is not complete.
    Note(String),
    Failed(ErrorObject),
}

impl From<ErrorObject> for Stop {
    fn from(error: ErrorObject) -> Self {
        Stop::Failed(error)
    }
}

/// A server that was told everything, held for one question.
pub(crate) struct Turn {
    /// Before the lease: it is let go first.
    pub synced: Held,
    pub lease: Lease,
    pub workspace: Arc<dyn Workspace>,
    /// How long something is waited for that the server may never say.
    pub wait: Instant,
    pub until: Instant,
}

/// What a TypeScript server has of the workspace.
#[derive(Clone, Debug, Default)]
pub(crate) struct Coverage {
    /// Of which [`changes`](crate::sync::Synced::changes).
    changes: u64,
    /// Files in no project it has loaded.
    loose: BTreeSet<String>,
    /// Files that were opened because they were loose: it has them, or their projects, only as long
    /// as they are open.
    open: BTreeSet<String>,
    /// Projects it does not analyse because they are too large.
    disabled: Option<String>,
}

/// The results of `tasks`, which run at the same time.
async fn all<T>(tasks: impl Iterator<Item = impl Future<Output = T>>) -> Vec<T> {
    let mut results: Vec<Option<T>> = Vec::new();
    let mut tasks: Vec<_> = tasks.map(Box::pin).collect();
    results.resize_with(tasks.len(), || None);
    poll_fn(|context| {
        for (task, result) in tasks.iter_mut().zip(&mut results) {
            if result.is_none() {
                if let Poll::Ready(done) = task.as_mut().poll(context) {
                    *result = Some(done);
                }
            }
        }
        match results.iter().all(Option::is_some) {
            true => Poll::Ready(()),
            false => Poll::Pending,
        }
    })
    .await;
    results.into_iter().flatten().collect()
}

/// The capability a server without a preset has when it answers `method`, and what that is for.
fn ability(method: &str) -> Option<(&'static str, &'static str)> {
    Some(match method {
        "textDocument/definition" => ("definitionProvider", "find definitions"),
        "textDocument/references" => ("referencesProvider", "find references"),
        "textDocument/documentSymbol" => ("documentSymbolProvider", "list the symbols of a file"),
        "workspace/symbol" => ("workspaceSymbolProvider", "find symbols by name"),
        _ => return None,
    })
}

impl Turn {
    pub fn session(&self) -> &Arc<Session> {
        &self.lease.session
    }

    /// Ask, and ask again when the server says that something changed meanwhile.
    pub async fn ask(&self, method: &str, params: Value) -> Result<Value, Stop> {
        let session = self.session();
        let name = &session.server.name;
        let ability = ability(method).filter(|_| session.server.traits.unknown());
        let unable = |what: &str| Stop::Note(format!("{name} cannot {what}; use workspace.search"));
        if let Some((_, what)) = ability.filter(|(member, _)| !session.offers(method, member)) {
            return Err(unable(what));
        }
        let mut pause = Duration::from_millis(20);
        loop {
            let request = session.link().connection.request(method, params.clone());
            match tokio::time::timeout_at(self.until, request).await {
                Ok(Ok(answer)) => {
                    session.answered.store(true, Ordering::Relaxed);
                    return Ok(answer);
                }
                // The content was modified, or the server gave the request up for that reason.
                Ok(Err(Failure::Refused {
                    code: -32801 | -32802,
                    ..
                })) => {
                    tokio::time::sleep_until(self.until.min(Instant::now() + pause)).await;
                    pause = (pause * 2).min(Duration::from_millis(500));
                    session.ready(self.until).await?;
                }
                Ok(Err(Failure::Refused { code, message })) => {
                    if let (-32601, Some((_, what))) = (code, ability) {
                        return Err(unable(what));
                    }
                    let mut message = format!("{name} answered: {message}");
                    if let Some(trouble) = session.trouble() {
                        message = format!("{message}. It reports a problem ({trouble})");
                    }
                    return Err(ErrorObject::new(ErrorCode::ToolFailed, message).into());
                }
                Ok(Err(Failure::Over(end))) => return Err(end.into_error(name).into()),
                Err(_) => {
                    let what = "did not answer in time";
                    return Err(Stop::Note(format!("{name} {what}; {LATER}")));
                }
            }
        }
    }

    /// A command of the TypeScript server behind the language server.
    pub async fn tsserver(&self, command: &str, arguments: Value) -> Result<Value, Stop> {
        let params = json!({
            "command": "typescript.tsserverRequest",
            "arguments": [command, arguments],
        });
        let mut answer = self.ask("workspace/executeCommand", params).await?;
        Ok(answer["body"].take())
    }

    /// `textDocument` of the file `path`.
    pub fn document(&self, path: &str) -> Value {
        json!({"uri": self.session().uri(path)})
    }

    /// The absolute path of the file `path`, as the TypeScript server has it.
    pub fn absolute(&self, path: &str) -> String {
        format!("{}/{path}", self.session().root.replace('\\', "/"))
    }

    /// The text of a file of the revision, `None` when a server is not asked about it.
    pub async fn text(&self, path: &str) -> Result<Option<String>, ErrorObject> {
        let Some((_, digest)) = self.synced.files.get(path) else {
            return Ok(None);
        };
        text_at(&*self.workspace, &self.revision(), path, digest).await
    }

    /// The text of the file `path` a question is about.
    pub async fn content(&self, path: &str) -> Result<String, Stop> {
        let refused = |reason: &str| {
            let message = format!("the path {path:?} {reason}");
            errors::validation_failed("input", message).with_data("file", path)
        };
        match self.synced.files.get(path) {
            None if Path::new(&self.session().root).join(path).exists() => Err(refused(
                "is ignored or not a file, so it is not content of the workspace; language \
                 servers are asked about its content only",
            )
            .into()),
            None => Err(errors::not_found("file", "file", path).into()),
            Some((Kind::Link, _)) => {
                Err(refused("is a symbolic link; ask about the file it leads to").into())
            }
            Some(_) => self.text(path).await?.ok_or_else(|| {
                let name = &self.session().server.name;
                Stop::Note(format!(
                    "{path} {UNREADABLE}, so {name} is not asked about it; use workspace.search"
                ))
            }),
        }
    }

    /// Whether the server has the code of the file `path` in its answers. One that no module
    /// declares, or that is for another system, is left out without a sign.
    pub async fn covers(&self, path: &str) -> Result<bool, Stop> {
        let uri = self.session().uri(path);
        let some = |list: &Value| list.as_array().is_some_and(|list| !list.is_empty());
        let is_open = self.synced.is_open(path);
        match self.session().server.traits.projects {
            Projects::Root => Ok(true),
            // Past the end of a file there is nothing to complete: a list without items, but null
            // for one that is not open and that it does not read.
            Projects::Python if is_open => Ok(true),
            Projects::Python => {
                let end = json!({"line": i32::MAX, "character": 0});
                let params = json!({"textDocument": {"uri": uri}, "position": end});
                match self.ask("textDocument/completion", params).await {
                    Err(Stop::Failed(_)) if self.session().end().is_none() => Ok(true),
                    list => Ok(!list?.is_null()),
                }
            }
            Projects::TypeScript => {
                Ok(is_open || !lock(&self.session().coverage).loose.contains(path))
            }
            Projects::Cargo => {
                let start = json!({"line": 0, "character": 0});
                let params = json!({"textDocument": {"uri": uri}, "position": start});
                let modules = self.try_to("experimental/parentModule", params).await?;
                if some(&modules) {
                    return Ok(true);
                }
                // It is silent about a package that is only used by its path.
                let params = json!({"textDocument": {"uri": uri}});
                let status = self.try_to("rust-analyzer/analyzerStatus", params).await?;
                Ok(status
                    .as_str()
                    .is_some_and(|text| text.contains("\nCrate: ")))
            }
            Projects::Go => {
                // A file beside a package it is no part of is refused by the first. One that is
                // alone is a package to the first, but not one of the module.
                let command = |name: &str, argument: Value| {
                    let params = json!({"command": name, "arguments": [argument]});
                    self.try_to("workspace/executeCommand", params)
                };
                let imports = command("gopls.list_imports", json!({"URI": uri})).await?;
                let packages = command("gopls.packages", json!({"Files": [uri]})).await?;
                Ok(!imports.is_null() && some(&packages["Packages"]))
            }
        }
    }

    /// Ask what the server may refuse: null when it does.
    pub async fn try_to(&self, method: &'static str, params: Value) -> Result<Value, Stop> {
        match self.ask(method, params).await {
            Err(Stop::Failed(_)) if self.session().end().is_none() => Ok(Value::Null),
            answer => answer,
        }
    }

    /// The note for `what` the server [does not cover](Self::covers).
    pub fn left_out(&self, what: &str) -> String {
        let session = self.session();
        let why = match session.server.traits.projects {
            Projects::Cargo => {
                "nothing in the build includes it, or it is for another system or feature"
            }
            Projects::Go => {
                "nothing in the build includes it, it is for another system or tag, or it is below \
                 a directory named vendor"
            }
            Projects::TypeScript => "no project it has loaded includes it",
            Projects::Root | Projects::Python => "its configuration does not include it",
        };
        let trouble = session.trouble();
        let trouble = trouble.map(|trouble| format!("it reports a problem ({trouble})"));
        let why = trouble.as_deref().unwrap_or(why);
        format!("{} left out {what}: {why}; {INSTEAD}", session.server.name)
    }

    /// The files with what is `wanted` in their text, and one that is too large to read with
    /// `None`: those the server handles, then those that may hold code in its language although
    /// it does not read them.
    pub async fn having<T>(
        &self,
        wanted: impl Fn(&str) -> Option<T> + Send + Sync,
    ) -> Result<Vec<(&String, Option<T>)>, Stop> {
        let (session, files) = (self.session(), &self.synced.files);
        let Traits { unread, mixed, .. } = session.server.traits;
        let others = files.iter().filter(|(path, (kind, _))| {
            let holds = |name| unread.contains(&name) || mixed.contains(&name);
            *kind != Kind::Link && !session.handles(path) && extension(path).is_some_and(holds)
        });
        let mut having = Vec::new();
        for path in session.sources(files).chain(others.map(|(path, _)| path)) {
            let (_, digest) = &files[path];
            let bytes = bytes_at(&*self.workspace, &self.revision(), path, digest).await?;
            let found = bytes.map(|bytes| match String::from_utf8(bytes) {
                Ok(text) => wanted(&text),
                // As Latin-1, in which every byte is a character.
                Err(error) => {
                    let bytes = error.into_bytes();
                    wanted(&bytes.into_iter().map(char::from).collect::<String>())
                }
            });
            match found {
                Some(None) => {}
                found => having.push((path, found.flatten())),
            }
        }
        Ok(having)
    }

    /// Those of `files` that the server handles but leaves out. It is asked before the question: a
    /// Go server finds some packages only when it is asked about a file of them.
    pub async fn missed<'f>(
        &self,
        files: impl Iterator<Item = &'f String>,
    ) -> Result<Vec<&'f String>, Stop> {
        let files = files.filter(|path| self.session().handles(path));
        let files: Vec<&String> = files.collect();
        let mut missed = Vec::new();
        for some in files.chunks(AT_ONCE) {
            let answers = all(some.iter().map(|path| self.covers(path))).await;
            for (path, covers) in some.iter().zip(answers) {
                if !covers? {
                    missed.push(*path);
                }
            }
        }
        Ok(missed)
    }

    /// The note for the files that are [missed](Self::missed), if there are some.
    pub fn without(&self, missed: &[&String]) -> Option<String> {
        missed.first().map(|first| match missed.len() {
            1 => self.left_out(first),
            count => self.left_out(&format!("{count} files, such as {first}")),
        })
    }

    /// The note for every file of a build that the server handles but leaves out.
    pub async fn missed_of_all(&self) -> Result<Option<String>, Stop> {
        let all = self.session().built(&self.synced.files);
        Ok(self.without(&self.missed(all).await?))
    }

    /// The revision the answer is about.
    pub fn revision(&self) -> RevisionId {
        let revision = self.synced.revision.clone();
        revision.expect("the server was told of one before it was started")
    }

    /// The file behind a URI of the server.
    pub fn file(&self, uri: &str) -> File {
        match uri::to_path(uri, cfg!(windows)) {
            Some(path) => self.file_at(&path),
            None => File::Outside(uri.to_owned()),
        }
    }

    /// The file at an absolute path. Everything that is not content of the workspace is outside,
    /// ignored files too.
    pub fn file_at(&self, path: &str) -> File {
        let files = &self.synced.files;
        match uri::relative(&self.session().root, path, cfg!(windows)) {
            Some(inner) if files.contains_key(&inner) => File::Inside(inner),
            Some(inner) if cfg!(windows) => {
                let folded = inner.to_lowercase();
                let same = files.keys().find(|path| path.to_lowercase() == folded);
                same.map_or(File::Outside(path.to_owned()), |path| {
                    File::Inside(path.clone())
                })
            }
            _ => File::Outside(path.to_owned()),
        }
    }

    /// Whether a server names a file of the workspace that is no longer there.
    fn is_gone(&self, file: &File) -> bool {
        let inside = |path: &String| uri::relative(&self.session().root, path, cfg!(windows));
        matches!(file, File::Outside(path) if inside(path).is_some() && !Path::new(path).exists())
    }

    /// The locations of an answer: `Location`, `Location[]`, `LocationLink[]` or null.
    pub fn locations(&self, answer: &Value) -> Vec<Spot> {
        let ranges = self.ranges(answer).into_iter();
        ranges.map(|(start, _)| start).collect()
    }

    /// The same with the end of each place.
    pub fn ranges(&self, answer: &Value) -> Vec<(Spot, Spot)> {
        let items = match answer {
            Value::Array(items) => &items[..],
            Value::Null => &[],
            one => std::slice::from_ref(one),
        };
        let ends = |item: &Value| {
            let (uri, range) = match item["targetUri"].as_str() {
                Some(uri) => (uri, &item["targetSelectionRange"]),
                None => (item["uri"].as_str()?, &item["range"]),
            };
            let file = self.file(uri);
            let end = Spot::new(file.clone(), &range["end"]);
            (!self.is_gone(&file)).then(|| (Spot::new(file, &range["start"]), end))
        };
        items.iter().filter_map(ends).collect()
    }

    /// Where that is defined which is at `line` and `character` of the file `path`: from where to
    /// where its name goes, or all of it.
    pub async fn definition(
        &self,
        path: &str,
        line: usize,
        character: usize,
    ) -> Result<Vec<(Spot, Spot)>, Stop> {
        if self.session().server.traits.projects != Projects::TypeScript {
            let params = json!({
                "textDocument": self.document(path),
                "position": {"line": line, "character": character},
            });
            let answer = self.ask("textDocument/definition", params).await?;
            return Ok(self.ranges(&answer));
        }
        // As with `references`.
        let file = self.absolute(path);
        let arguments = json!({"file": file, "line": line + 1, "offset": character + 1});
        let answer = self.tsserver("definition", arguments).await?;
        let items = answer.as_array().map_or(&[][..], Vec::as_slice);
        let ranges = items.iter().filter_map(|item| {
            let file = self.file_at(item["file"].as_str()?);
            let end = Spot::from_one(file.clone(), &item["end"]);
            Some((Spot::from_one(file, &item["start"]), end))
        });
        Ok(ranges.collect())
    }

    /// The references to what is defined at `line` and `character` of the file `path`.
    pub async fn references(
        &self,
        path: &str,
        line: usize,
        character: usize,
    ) -> Result<Vec<Spot>, Stop> {
        if self.session().server.traits.projects != Projects::TypeScript {
            let params = json!({
                "textDocument": self.document(path),
                "position": {"line": line, "character": character},
                "context": {"includeDeclaration": true},
            });
            let answer = self.ask("textDocument/references", params).await?;
            return Ok(self.locations(&answer));
        }
        // Through the protocol it finds nothing for a file that is not open.
        let file = self.absolute(path);
        let arguments = json!({"file": file, "line": line + 1, "offset": character + 1});
        let answer = self.tsserver("references", arguments).await?;
        let items = answer["refs"].as_array().map_or(&[][..], Vec::as_slice);
        let spots = items.iter().filter_map(|item| {
            let file = self.file_at(item["file"].as_str()?);
            (!self.is_gone(&file)).then(|| Spot::from_one(file, &item["start"]))
        });
        Ok(spots.collect())
    }

    /// Why an answer is not about everything there is, if so; `wide` when it is about the whole
    /// workspace and not about one file.
    pub fn note(&self, wide: bool) -> Option<String> {
        let session = self.session();
        let (server, synced) = (&session.server, &self.synced);
        let name = &server.name;
        if server.traits.unknown() {
            let what = "gives no sign that it has read the whole project";
            return Some(format!("{name} {what}; {AGAIN}"));
        }
        if let Some(trouble) = session.trouble() {
            return Some(format!("{name} reports a problem ({trouble}); {INSTEAD}"));
        }
        if !wide {
            return None;
        }
        if let Some(project) = &lock(&session.coverage).disabled {
            let what = "is too large for the server to analyse";
            return Some(format!("the project {project} {what}; {INSTEAD}"));
        }
        // A TypeScript server is asked about each file that matters.
        let strays = match server.traits.projects {
            Projects::TypeScript => &[][..],
            _ => &synced.strays,
        };
        if let Some(first) = strays.first() {
            let count = strays.len();
            let what = "of its files that are in no project it has loaded";
            return Some(format!(
                "{name} left out {count} {what}, such as {first}; {INSTEAD}"
            ));
        }
        let (told, more) = session.told_of(synced);
        (more > 0).then(|| {
            let (told, all) = (told.len(), told.len() + more);
            format!("{name} was told of {told} projects only, and there are {all}; {INSTEAD}")
        })
    }

    /// The note about an import a Go server cannot find: what depends on it has no types.
    pub fn broken(&self) -> Option<String> {
        let name = &self.session().server.name;
        let missing = self.session().missing()?;
        Some(format!("{name} reports a problem ({missing}); {INSTEAD}"))
    }

    /// Why the references to code in `spots` are not all there are, if so.
    pub fn apart(&self, spots: &[Spot]) -> Option<String> {
        if let Some(broken) = self.broken() {
            return Some(broken);
        }
        let mut shared = spots.iter().filter_map(|spot| match &spot.file {
            File::Inside(path) => nearest(&self.synced.shared, path),
            File::Outside(_) => None,
        });
        let dir = shared.next()?;
        let dir = if dir.is_empty() { "." } else { dir };
        let name = &self.session().server.name;
        let what = "looks in one project at a time, and more than one uses the code in";
        Some(format!("{name} {what} {dir}; {INSTEAD}"))
    }

    /// The files a TypeScript server must have open so that nothing is left out, with a few of
    /// those that are in none of the projects it has loaded. When one of these is open now, the
    /// next call may name more. A server without a preset may read nothing before it has any file
    /// open.
    pub async fn loose(&self) -> Result<Vec<String>, Stop> {
        let session = self.session();
        if session.server.traits.unknown() && !self.synced.has_open() {
            let first = session.sources(&self.synced.files).next();
            return Ok(first.cloned().into_iter().collect());
        }
        if session.server.traits.projects != Projects::TypeScript {
            return Ok(Vec::new());
        }
        let changes = self.synced.changes + 1;
        let mut coverage = lock(&session.coverage).clone();
        let opened = |path: &String| self.synced.is_open(path);
        if coverage.changes != changes || coverage.loose.iter().any(opened) {
            coverage = self.coverage(coverage.open).await?;
            coverage.changes = changes;
            *lock(&session.coverage) = coverage.clone();
        }
        Ok(coverage.open.into_iter().collect())
    }

    /// Ask about the open file of each project and about every other one that is in none of these.
    /// That also makes the server take what has changed in them: it does so by itself only later,
    /// and until then its answers about the whole workspace are old.
    async fn coverage(&self, mut open: BTreeSet<String>) -> Result<Coverage, Stop> {
        let synced = &self.synced;
        open.retain(|path| synced.files.contains_key(path));
        let mut coverage = Coverage {
            loose: self.session().sources(&synced.files).cloned().collect(),
            open,
            ..Coverage::default()
        };
        let anchors = synced.anchors.iter().flat_map(BTreeMap::values);
        let anchors: BTreeSet<&String> = anchors.collect();
        let others = synced.files.keys().filter(|path| !anchors.contains(path));
        for path in anchors.iter().copied().chain(others) {
            let asked = anchors.contains(path) || coverage.loose.contains(path);
            if !(asked && synced.is_open(path)) {
                continue;
            }
            let arguments = json!({"file": self.absolute(path), "needFileNameList": true});
            let info = self.tsserver("projectInfo", arguments).await?;
            if info["languageServiceDisabled"] == true {
                let dir = nearest(&synced.projects, path).filter(|dir| !dir.is_empty());
                let dir = dir.map_or(".", String::as_str);
                coverage.disabled.get_or_insert(dir.to_owned());
            }
            for file in info["fileNames"].as_array().into_iter().flatten() {
                if let Some(File::Inside(path)) = file.as_str().map(|path| self.file_at(path)) {
                    coverage.loose.remove(&path);
                }
            }
        }
        let room = MAX_LOOSE.saturating_sub(anchors.len() + coverage.open.len());
        let more: Vec<String> = if coverage.loose.len() <= room {
            coverage.loose.iter().cloned().collect()
        } else {
            // The file that was opened for a project may be one that the project leaves out. Then
            // one of its own loads it, and most of these are in it.
            let tried: BTreeSet<&str> = coverage.open.iter().map(|path| parent(path)).collect();
            let dirs: BTreeSet<&str> = coverage.loose.iter().map(|path| parent(path)).collect();
            let dirs = dirs.difference(&tried).map(|dir| (*dir).to_owned());
            let dirs: Vec<String> = dirs.collect();
            let one = representatives(coverage.loose.iter(), &dirs, &BTreeMap::new());
            let mut one: Vec<String> = one.into_values().collect();
            one.sort_by_key(|path| path.matches('/').count());
            one.into_iter().take(room).collect()
        };
        coverage.open.extend(more);
        Ok(coverage)
    }
}

impl Session {
    /// Wait until the server can be asked, but not beyond `until`.
    pub async fn ready(&self, until: Instant) -> Result<(), Stop> {
        let name = &self.server.name;
        let rule = self.server.traits.ready;
        let ready = self
            .events
            .wait(until, |signals, now| signals.ready(rule, now));
        match ready.await {
            Ok(true) => Ok(()),
            Ok(false) => {
                let what = "is still loading the project";
                Err(Stop::Note(format!("{name} {what}; {LATER}")))
            }
            Err(end) => Err(end.into_error(name).into()),
        }
    }

    /// What the server says is wrong with it.
    pub fn trouble(&self) -> Option<String> {
        let signals = self.events.signals.borrow();
        signals.status.as_ref()?.trouble.clone()
    }

    /// Whether the session is over because we stopped it.
    pub fn was_stopped(&self) -> bool {
        self.end() == Some(End::Stopped) || !self.usable() && self.end().is_none()
    }
}
