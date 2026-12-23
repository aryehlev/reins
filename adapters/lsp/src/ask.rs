//! One question to one server that is ready: asking until there is an answer, and saying what the
//! answer leaves out.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use reins_core::error::errors;
use reins_core::workspace::Workspace;
use reins_protocol::ident::RevisionId;
use reins_protocol::{ErrorCode, ErrorObject};
use reins_tools::objects::Kind;
use serde_json::{json, Value};
use tokio::time::Instant;

use crate::answer::{File, Spot};
use crate::connection::{End, Failure};
use crate::pool::Lease;
use crate::preset::{Projects, Ready};
use crate::projects::nearest;
use crate::session::{lock, Session};
use crate::sync::{text_at, Held, MAX_PROJECTS};
use crate::uri;

/// How many files outside of every project are opened so that their code is found.
const MAX_LOOSE: usize = 20;
/// What a note ends with.
const INSTEAD: &str = "use workspace.search for a full answer";

/// Why a question has no full answer.
#[derive(Debug)]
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
    pub until: Instant,
}

/// What a TypeScript server has of the workspace.
#[derive(Clone, Debug, Default)]
pub(crate) struct Coverage {
    /// Of which [`structure`](crate::sync::Synced::structure).
    structure: u64,
    /// Files in no project it has loaded.
    loose: Vec<String>,
    /// Projects it does not analyse because they are too large.
    disabled: Option<String>,
}

impl Turn {
    pub fn session(&self) -> &Arc<Session> {
        &self.lease.session
    }

    /// Ask, and ask again when the server says that something changed meanwhile.
    pub async fn ask(&self, method: &str, params: Value) -> Result<Value, Stop> {
        let session = self.session();
        let name = &session.server.name;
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
                Ok(Err(Failure::Refused { message, .. })) => {
                    let mut message = format!("{name} answered: {message}");
                    if let Some(trouble) = session.trouble() {
                        message = format!("{message}. It reports a problem ({trouble})");
                    }
                    return Err(ErrorObject::new(ErrorCode::ToolFailed, message).into());
                }
                Ok(Err(Failure::Over(end))) => return Err(end.into_error(name).into()),
                Err(_) => {
                    let what = "did not answer in time";
                    let note = format!("{name} {what}; use workspace.search, or ask again later");
                    return Err(Stop::Note(note));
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
                Stop::Note(format!(
                    "{path} is larger than 2 MiB or not UTF-8 text, so {} is not asked about it; \
                     use workspace.search",
                    self.session().server.name
                ))
            }),
        }
    }

    /// Whether the server has the code of the file `path` in its answers. One that no module
    /// declares, or that is for another system, is left out without a sign.
    pub async fn covers(&self, path: &str) -> Result<bool, Stop> {
        let uri = self.session().uri(path);
        let some = |list: &Value| list.as_array().is_some_and(|list| !list.is_empty());
        match self.session().server.traits.projects {
            Projects::Root | Projects::TypeScript => Ok(true),
            Projects::Cargo => {
                let start = json!({"line": 0, "character": 0});
                let params = json!({"textDocument": {"uri": uri}, "position": start});
                let modules = self.try_to("experimental/parentModule", params).await?;
                Ok(some(&modules))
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
    async fn try_to(&self, method: &'static str, params: Value) -> Result<Value, Stop> {
        match self.ask(method, params).await {
            Err(Stop::Failed(_)) if self.session().end().is_none() => Ok(Value::Null),
            answer => answer,
        }
    }

    /// The note for `what` the server [does not cover](Self::covers).
    pub fn left_out(&self, what: &str) -> String {
        let name = &self.session().server.name;
        let why = "nothing in the build includes it, or it is for another system, tag or feature";
        format!("{name} left out {what}: {why}; {INSTEAD}")
    }

    /// Why an answer about every file whose text is `wanted` misses some, if so. It comes before
    /// the question: a Go server finds some packages only when it is asked about a file of them.
    pub async fn missed(
        &self,
        wanted: impl Fn(&str) -> bool + Send + Sync,
    ) -> Result<Option<String>, Stop> {
        let server = &self.session().server;
        if let Projects::Root | Projects::TypeScript = server.traits.projects {
            return Ok(None);
        }
        let mut missed = Vec::new();
        for (path, (kind, _)) in &self.synced.files {
            if *kind != Kind::Link
                && server.language(path).is_some()
                && self.text(path).await?.is_none_or(|text| wanted(&text))
                && !self.covers(path).await?
            {
                missed.push(path);
            }
        }
        Ok(missed.first().map(|first| match missed.len() {
            1 => self.left_out(first),
            count => self.left_out(&format!("{count} files, such as {first}")),
        }))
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

    /// The locations of an answer: `Location`, `Location[]`, `LocationLink[]` or null.
    pub fn locations(&self, answer: &Value) -> Vec<Spot> {
        let items = match answer {
            Value::Array(items) => &items[..],
            Value::Null => &[],
            one => std::slice::from_ref(one),
        };
        let spot = |item: &Value| {
            let (uri, range) = match item["targetUri"].as_str() {
                Some(uri) => (uri, &item["targetSelectionRange"]),
                None => (item["uri"].as_str()?, &item["range"]),
            };
            Some(Spot::new(self.file(uri), &range["start"]))
        };
        items.iter().filter_map(spot).collect()
    }

    /// Why an answer is not about everything there is, if so; `wide` when it is about the whole
    /// workspace and not about one file.
    pub fn note(&self, wide: bool) -> Option<String> {
        let session = self.session();
        let (server, synced) = (&session.server, &self.synced);
        let name = &server.name;
        if server.traits.ready == Ready::Quiet {
            let what = "gives no sign that it has read the whole project";
            return Some(format!("{name} {what}; {INSTEAD}"));
        }
        if let Some(trouble) = session.trouble() {
            return Some(format!("{name} reports a problem ({trouble}); {INSTEAD}"));
        }
        if !wide {
            return None;
        }
        let coverage = lock(&session.coverage).clone();
        if let Some(project) = coverage.disabled {
            let what = "is too large for the server to analyse";
            return Some(format!("the project {project} {what}; {INSTEAD}"));
        }
        let loose = match server.traits.projects {
            // They are open.
            Projects::TypeScript if coverage.loose.len() <= MAX_LOOSE => &Vec::new(),
            Projects::TypeScript => &coverage.loose,
            _ => &synced.strays,
        };
        if let Some(first) = loose.first() {
            let count = loose.len();
            let what = "of its files that are in no project it has loaded";
            return Some(format!(
                "{name} left out {count} {what}, such as {first}; {INSTEAD}"
            ));
        }
        let found = session.events.signals.borrow().found;
        if let Some(found) = found.filter(|found| *found < synced.at_start) {
            let all = synced.at_start;
            let what = "its configuration leaves the others out";
            return Some(format!(
                "{name} reads {found} of {all} files, {what}; {INSTEAD}"
            ));
        }
        (synced.projects.len() > MAX_PROJECTS).then(|| {
            let what = format!("was told of {MAX_PROJECTS} projects only");
            format!(
                "{name} {what}, and there are {}; {INSTEAD}",
                synced.projects.len()
            )
        })
    }

    /// Why the references to code in `spots` are not all there are, if so.
    pub fn apart(&self, spots: &[Spot]) -> Option<String> {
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

    /// The files a TypeScript server must have open so that nothing is left out: those that are in
    /// none of the projects it has loaded, if they are few.
    pub async fn loose(&self) -> Result<Vec<String>, Stop> {
        let session = self.session();
        if session.server.traits.projects != Projects::TypeScript {
            return Ok(Vec::new());
        }
        let structure = self.synced.structure + 1;
        let mut coverage = lock(&session.coverage).clone();
        if coverage.structure != structure {
            coverage = self.coverage().await?;
            coverage.structure = structure;
            *lock(&session.coverage) = coverage.clone();
        }
        let few = coverage.loose.len() <= MAX_LOOSE;
        Ok(if few { coverage.loose } else { Vec::new() })
    }

    async fn coverage(&self) -> Result<Coverage, Stop> {
        let mut coverage = Coverage::default();
        let mut covered = BTreeSet::new();
        let none = BTreeMap::new();
        for (dir, path) in self.synced.anchors.as_ref().unwrap_or(&none) {
            let arguments = json!({"file": self.absolute(path), "needFileNameList": true});
            let info = self.tsserver("projectInfo", arguments).await?;
            if info["languageServiceDisabled"] == true {
                let dir = if dir.is_empty() { "." } else { dir };
                coverage.disabled.get_or_insert(dir.to_owned());
            }
            for file in info["fileNames"].as_array().into_iter().flatten() {
                if let Some(File::Inside(path)) = file.as_str().map(|path| self.file_at(path)) {
                    covered.insert(path);
                }
            }
        }
        let handled = |path: &&String| self.session().server.language(path).is_some();
        let files = self.synced.files.keys().filter(handled);
        coverage.loose = files
            .filter(|path| !covered.contains(*path))
            .cloned()
            .collect();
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
                let note = format!("{name} {what}; use workspace.search now, or ask again later");
                Err(Stop::Note(note))
            }
            Err(end) => Err(end.into_error(name).into()),
        }
    }

    /// What the server says is wrong with it.
    fn trouble(&self) -> Option<String> {
        let signals = self.events.signals.borrow();
        signals.status.as_ref()?.trouble.clone()
    }

    /// Whether the session is over because we stopped it.
    pub fn was_stopped(&self) -> bool {
        self.end() == Some(End::Stopped) || !self.usable() && self.end().is_none()
    }
}
