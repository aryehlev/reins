//! What a server was told about the workspace, and how it is told the rest. A question holds
//! [`Synced`] to read, so its answer is about one revision; telling holds it to write.
//!
//! Telling is a task of its own: a call that is given up does not leave the server with half of
//! the changes and us with a wrong idea of it.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use reins_core::error::errors;
use reins_core::workspace::Workspace;
use reins_protocol::ident::{Digest, RevisionId};
use reins_protocol::ErrorObject;
use reins_tools::objects::{digest_of_hex, Kind};
use reins_tools::DirWorkspace;
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use tokio::sync::OwnedRwLockReadGuard;
use tokio::time::Instant;

use crate::events::Signals;
use crate::preset::{Open, Projects};
use crate::projects::{descriptions, directories, file_name, nearest, representatives, shared};
use crate::session::{lock, Session};
use crate::text::without_mark;

/// How many projects of one workspace a server is told of.
pub(crate) const MAX_PROJECTS: usize = 50;
/// The largest file whose text is read, and sent to a server.
pub(crate) const MAX_TEXT_BYTES: u64 = 2 << 20;
/// With more changes than this at once, starting the server again is quicker than telling it.
const MAX_CHANGES: usize = 500;
/// How many documents stay open.
const MAX_OPEN: usize = 100;
/// How much earlier than the clock the time of a change may be.
const CLOCK: Duration = Duration::from_millis(20);

/// The entries of a workspace by path.
pub(crate) type Files = BTreeMap<String, (Kind, Digest)>;

/// [`Synced`], held to read.
pub(crate) type Held = OwnedRwLockReadGuard<Synced>;

#[derive(Default)]
pub(crate) struct Synced {
    /// What the answers are about. `None` only before the server is started.
    pub revision: Option<RevisionId>,
    pub files: Files,
    /// The directories of the projects.
    pub projects: Vec<String>,
    /// The packages that are used from other projects.
    pub shared: BTreeSet<String>,
    /// The handled files outside of every project.
    pub strays: Vec<String>,
    /// How many files the server handles there were when it was started.
    pub at_start: usize,
    /// The handled files that have changed since.
    pub changed: BTreeSet<String>,
    /// When the server was last told something.
    pub told: Option<Instant>,
    /// Counts the times files came or went.
    pub structure: u64,
    /// The file that is kept open for each project, so that the server keeps the project loaded.
    pub anchors: Option<BTreeMap<String, String>>,
    open: HashMap<String, Document>,
    /// When packages were last installed, as far as the directories tell.
    installed: Vec<Option<SystemTime>>,
}

/// An open document.
#[derive(Default)]
struct Document {
    version: i64,
    /// The [tick](Session::tick) when it was last needed.
    used: AtomicU64,
    /// When the server was last given its text.
    sent: Option<Instant>,
}

impl Synced {
    pub fn is_open(&self, path: &str) -> bool {
        self.open.contains_key(path)
    }

    /// When the server was last told something that may change the diagnostics of `path`.
    pub fn sent(&self, path: &str) -> Option<Instant> {
        self.open
            .get(path)
            .and_then(|open| open.sent)
            .max(self.told)
    }
}

/// How an entry of the workspace differs: the numbers of the protocol.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Change {
    Created = 1,
    Changed = 2,
    Deleted = 3,
}

/// How `new` differs from `old`.
fn differences(old: &Files, new: &Files) -> BTreeMap<String, Change> {
    let gone = old.keys().filter(|path| !new.contains_key(*path));
    let mut changes: BTreeMap<String, Change> =
        gone.map(|path| (path.clone(), Change::Deleted)).collect();
    for (path, entry) in new {
        match old.get(path) {
            None => changes.insert(path.clone(), Change::Created),
            Some(before) if before != entry => changes.insert(path.clone(), Change::Changed),
            Some(_) => None,
        };
    }
    changes
}

/// What a look at the workspace found.
enum Look {
    Same(Held),
    Differs(Plan),
    /// The server must be started again.
    Again,
}

/// What the server is told, and what it knows then.
struct Plan {
    revision: RevisionId,
    /// Whether the files are what they were: only documents are opened, or a server that loads is
    /// told once more.
    same: bool,
    files: Files,
    changes: BTreeMap<String, Change>,
    /// The documents to open or change; `None` for one that cannot be sent.
    texts: BTreeMap<String, Option<String>>,
    anchors: BTreeMap<String, String>,
    /// Whether the server may load its projects again.
    reloads: bool,
    /// The next value of [`Session::loading`].
    since: Option<SystemTime>,
}

/// The directory behind a workspace.
pub(crate) fn directory(workspace: &dyn Workspace) -> Result<&DirWorkspace, ErrorObject> {
    let any = workspace.as_any();
    any.and_then(|any| any.downcast_ref())
        .ok_or_else(|| errors::internal("the workspace is no longer on a directory".to_owned()))
}

/// The text of the file `path` with the digest `digest` in `revision`; `None` when it is larger
/// than [`MAX_TEXT_BYTES`] or not UTF-8.
pub(crate) async fn text_at(
    workspace: &dyn Workspace,
    revision: &RevisionId,
    path: &str,
    digest: &Digest,
) -> Result<Option<String>, ErrorObject> {
    // The file itself is nearly always still the one of the revision, and quicker to read.
    let now = workspace.read_limited(path, MAX_TEXT_BYTES).await;
    let same = |bytes: &[u8]| {
        let hex: String = Sha256::digest(bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        digest_of_hex(&hex) == *digest
    };
    let read = match now {
        Ok(Some((bytes, size))) if size == bytes.len() as u64 && same(&bytes) => {
            Some((bytes, size))
        }
        _ => {
            let limit = usize::try_from(MAX_TEXT_BYTES).unwrap_or(usize::MAX);
            workspace.read_at(revision, path, limit).await?
        }
    };
    Ok(read
        .filter(|(bytes, size)| *size == bytes.len() as u64)
        .and_then(|(bytes, _)| String::from_utf8(bytes).ok()))
}

impl Session {
    /// What a server that is about to be started will find.
    pub async fn first(
        &self,
        directory: &DirWorkspace,
        revision: RevisionId,
        files: Files,
    ) -> Result<Synced, ErrorObject> {
        let (projects, shared) = self.projects(directory, &revision, &files).await?;
        Ok(Synced {
            shared,
            strays: self.strays(&files, &projects),
            at_start: files.keys().filter(|path| self.handles(path)).count(),
            installed: self.installed(&projects),
            revision: Some(revision),
            files,
            projects,
            ..Synced::default()
        })
    }

    fn handles(&self, path: &str) -> bool {
        self.server.language(path).is_some()
    }

    /// [`Synced::projects`] and [`Synced::shared`].
    async fn projects(
        &self,
        directory: &DirWorkspace,
        revision: &RevisionId,
        files: &Files,
    ) -> Result<(Vec<String>, BTreeSet<String>), ErrorObject> {
        let rule = self.server.traits.projects;
        let mut texts: BTreeMap<String, String> = BTreeMap::new();
        for (path, (_, digest)) in files {
            if descriptions(rule).contains(&file_name(path)) {
                let text = text_at(directory, revision, path, digest).await?;
                texts.insert(path.clone(), text.unwrap_or_default());
            }
        }
        let projects = directories(rule, files, &texts);
        let shared = shared(rule, &projects, &texts);
        Ok((projects, shared))
    }

    fn strays(&self, files: &Files, projects: &[String]) -> Vec<String> {
        let outside = |path: &&String| self.handles(path) && nearest(projects, path).is_none();
        files.keys().filter(outside).cloned().collect()
    }

    /// When packages were installed for the projects. They are not content of a workspace, so
    /// nothing else shows that they came.
    fn installed(&self, projects: &[String]) -> Vec<Option<SystemTime>> {
        if self.server.traits.projects != Projects::TypeScript {
            return Vec::new();
        }
        let root = Path::new(&self.root);
        let dirs = std::iter::once("").chain(projects.iter().map(String::as_str));
        let modules = dirs
            .take(MAX_PROJECTS)
            .map(|dir| root.join(dir).join("node_modules"));
        let marks = modules.flat_map(|dir| [dir.join(".package-lock.json"), dir]);
        marks
            .map(|mark| {
                std::fs::metadata(mark)
                    .and_then(|found| found.modified())
                    .ok()
            })
            .collect()
    }

    /// Tell the server what has changed in `workspace` and open the files `open`. `None` when it
    /// must be started again instead: it is being stopped then.
    pub async fn sync(
        self: &Arc<Self>,
        workspace: &Arc<dyn Workspace>,
        open: Vec<String>,
    ) -> Result<Option<Held>, ErrorObject> {
        let task = tokio::spawn(self.clone().tell(workspace.clone(), open));
        let lost = |_| {
            Err(errors::internal(
                "telling the language server failed".to_owned(),
            ))
        };
        task.await.unwrap_or_else(lost)
    }

    async fn tell(
        self: Arc<Self>,
        workspace: Arc<dyn Workspace>,
        open: Vec<String>,
    ) -> Result<Option<Held>, ErrorObject> {
        let directory = directory(&*workspace)?;
        let _turn = self.turn.lock().await;
        let look = self.look(directory, open).await?;
        if let Look::Same(synced) = look {
            return Ok(Some(synced));
        }
        if !matches!(&look, Look::Differs(plan) if plan.same) {
            // Dropped, it ends: it is about files that are no longer there.
            lock(&self.check).take();
        }
        // Waits for the questions about the last revision.
        let mut synced = self.synced.clone().write_owned().await;
        let Look::Differs(plan) = look else {
            self.begin_stop();
            return Ok(None);
        };
        self.send(&mut synced, plan).await;
        Ok(Some(synced.downgrade()))
    }

    /// Compare the workspace with what the server was told.
    async fn look(&self, directory: &DirWorkspace, open: Vec<String>) -> Result<Look, ErrorObject> {
        let answered = self.answered.load(Ordering::Relaxed);
        let looked = SystemTime::now();
        let (revision, files) = directory.manifest().await?;
        let synced = self.synced.clone().read_owned().await;
        let mut changes = differences(&synced.files, &files);
        self.touched_while_loading(&files, &mut changes);
        if !changes.is_empty() {
            // What a link leads to may have changed.
            let links = files.iter().filter(|(_, (kind, _))| *kind == Kind::Link);
            for (path, _) in links.filter(|(path, _)| self.handles(path)) {
                changes.entry(path.clone()).or_insert(Change::Changed);
            }
        }
        let moved = changes.values().any(|how| *how != Change::Changed);
        let anchors = match &synced.anchors {
            Some(anchors) if !moved => anchors.clone(),
            kept => self.anchors(&files, &synced.projects, kept.as_ref()),
        };

        let needed: Vec<&String> = open.iter().chain(anchors.values()).collect();
        for document in needed.iter().filter_map(|path| synced.open.get(*path)) {
            document.used.store(self.tick(), Ordering::Relaxed);
        }
        let missing =
            |path: &&String| !synced.open.contains_key(*path) && files.contains_key(*path);
        let mut send: BTreeSet<&String> = needed.into_iter().filter(missing).collect();
        if changes.is_empty() && send.is_empty() {
            *lock(&self.loading) = (!answered).then_some(looked);
            return Ok(Look::Same(synced));
        }

        let traits = self.server.traits;
        let structural = |path: &String| traits.project_files.contains(&file_name(path));
        let structural = changes.keys().any(structural);
        let (projects, shared) = if structural {
            self.projects(directory, &revision, &files).await?
        } else {
            (synced.projects.clone(), synced.shared.clone())
        };
        if changes.len() > MAX_CHANGES
            || (traits.restarts && structural)
            || projects != synced.projects
            || shared != synced.shared
            || self.installed(&projects) != synced.installed
        {
            return Ok(Look::Again);
        }
        let present = changes.keys().filter(|path| files.contains_key(*path));
        send.extend(present.filter(|path| traits.open != Open::Never && self.handles(path)));
        let mut texts = BTreeMap::new();
        for path in send {
            let (kind, digest) = &files[path];
            let text = match kind {
                Kind::Link => None,
                _ => text_at(directory, &revision, path, digest).await?,
            };
            // An open document hides the file, and what is in it now cannot be sent.
            if text.is_none() && synced.open.contains_key(path) {
                return Ok(Look::Again);
            }
            texts.insert(path.clone(), text);
        }
        Ok(Look::Differs(Plan {
            same: synced.revision.as_ref() == Some(&revision),
            texts,
            revision,
            files,
            changes,
            anchors,
            reloads: moved || structural,
            since: (!answered).then_some(looked),
        }))
    }

    /// Nothing in here fails or gives up. When the server is gone, nothing is sent, and nobody
    /// asks it.
    async fn send(&self, synced: &mut Synced, plan: Plan) {
        let connection = &self.link().connection;
        let gone = |path: &String| plan.changes.get(path) == Some(&Change::Deleted);
        let closed: Vec<String> = synced
            .open
            .keys()
            .filter(|path| gone(path))
            .cloned()
            .collect();
        for path in closed {
            self.close(synced, &path).await;
        }
        // A file that is ignored now is not in the workspace any more, but still in its project.
        let there = |path: &String| Path::new(&self.root).join(path).symlink_metadata().is_ok();
        let events = plan.changes.iter();
        let events = events.filter(|(path, _)| !(gone(path) && there(path)));
        let events: Vec<Value> = events
            .map(|(path, how)| json!({"uri": self.uri(path), "type": *how as u8}))
            .collect();
        if !events.is_empty() {
            let params = json!({ "changes": events });
            let method = "workspace/didChangeWatchedFiles";
            connection.notify(method, params).await;
        }
        for (path, text) in &plan.texts {
            let Some(text) = text else { continue };
            let text = without_mark(text);
            let document = synced.open.entry(path.clone()).or_default();
            document.version += 1;
            document.sent = Some(Instant::now());
            document.used.store(self.tick(), Ordering::Relaxed);
            let version = document.version;
            if version == 1 {
                let params = json!({"textDocument": {
                    "uri": self.uri(path),
                    "languageId": self.server.language(path),
                    "version": version,
                    "text": text,
                }});
                connection.notify("textDocument/didOpen", params).await;
            } else {
                let params = json!({
                    "textDocument": {"uri": self.uri(path), "version": version},
                    "contentChanges": [{ "text": text }],
                });
                connection.notify("textDocument/didChange", params).await;
            }
        }
        // The text the server has of a document is the one of the file, so it can be closed.
        let kept: BTreeSet<&String> = plan.anchors.values().chain(plan.texts.keys()).collect();
        while synced.open.len() > MAX_OPEN {
            let others = synced.open.iter().filter(|(path, _)| !kept.contains(path));
            let oldest = others.min_by_key(|(_, open)| open.used.load(Ordering::Relaxed));
            let Some(oldest) = oldest.map(|(path, _)| path.clone()) else {
                break;
            };
            self.close(synced, &oldest).await;
        }

        if plan.reloads {
            self.events.signals.send_modify(Signals::settle);
            synced.structure += 1;
        }
        if !plan.changes.is_empty() {
            synced.told = Some(Instant::now());
            synced.strays = self.strays(&plan.files, &synced.projects);
            let changed = plan.changes.into_keys().filter(|path| self.handles(path));
            synced.changed.extend(changed);
            synced.changed.retain(|path| plan.files.contains_key(path));
        }
        synced.anchors = Some(plan.anchors);
        synced.revision = Some(plan.revision);
        synced.files = plan.files;
        *lock(&self.loading) = plan.since;
    }

    async fn close(&self, synced: &mut Synced, path: &str) {
        synced.open.remove(path);
        let params = json!({"textDocument": {"uri": self.uri(path)}});
        let connection = &self.link().connection;
        connection.notify("textDocument/didClose", params).await;
    }

    /// Counts the uses of documents, so that the oldest is known.
    fn tick(&self) -> u64 {
        self.ticks.fetch_add(1, Ordering::Relaxed)
    }

    /// While it loads, a server may read a file that is changed and changed back before anybody
    /// looks. Until it has answered once, a file written since the last look counts as changed.
    fn touched_while_loading(&self, files: &Files, changes: &mut BTreeMap<String, Change>) {
        let Some(since) = *lock(&self.loading) else {
            return;
        };
        let since = since - CLOCK;
        let read = |path: &String| {
            self.handles(path) || self.server.traits.project_files.contains(&file_name(path))
        };
        for path in files.keys().filter(|path| read(path)) {
            let file = Path::new(&self.root).join(path);
            let written = std::fs::metadata(file).and_then(|found| found.modified());
            if written.is_ok_and(|written| written >= since) {
                changes.entry(path.clone()).or_insert(Change::Changed);
            }
        }
    }

    /// The file to keep open for each project, for a server that forgets a project without one.
    fn anchors(
        &self,
        files: &Files,
        projects: &[String],
        kept: Option<&BTreeMap<String, String>>,
    ) -> BTreeMap<String, String> {
        if self.server.traits.projects != Projects::TypeScript {
            return BTreeMap::new();
        }
        let handled = files
            .iter()
            .filter(|(path, (kind, _))| *kind != Kind::Link && self.handles(path));
        let none = BTreeMap::new();
        representatives(
            handled.map(|(path, _)| path),
            projects,
            kept.unwrap_or(&none),
        )
    }
}
