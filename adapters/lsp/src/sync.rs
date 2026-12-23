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
use reins_tools::objects::Kind;
use reins_tools::DirWorkspace;
use serde_json::{json, Value};
use tokio::sync::OwnedRwLockReadGuard;
use tokio::time::Instant;

use crate::check::Check;
use crate::installed::Installed;
use crate::preset::{Open, Projects, Ready};
use crate::projects::{
    descriptions, directories, file_name, nearest, representatives, shared, vendored,
};
use crate::session::{lock, Edits, Session};
use crate::text::{end_of, without_mark};

/// How many projects of one workspace a server is told of.
pub(crate) const MAX_PROJECTS: usize = 50;
/// The largest file whose text is read, and sent to a server.
pub(crate) const MAX_TEXT_BYTES: u64 = 2 << 20;
/// What a file is whose text is not read.
pub(crate) const UNREADABLE: &str = "is larger than 2 MiB or not UTF-8 text";
/// With more changes than this at once, starting the server again is quicker than telling it.
const MAX_CHANGES: usize = 500;
/// How many documents stay open.
pub(crate) const MAX_OPEN: usize = 100;
/// How much earlier than the clock the time of a change may be.
const CLOCK: Duration = Duration::from_millis(20);

/// The document that is opened only to make `gopls` take up what it was told.
const NUDGE: &str = ".reins-lsp-nudge";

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
    /// The handled files that have changed since.
    pub changed: BTreeSet<String>,
    /// When the server was last told of a change.
    pub told: Option<Instant>,
    /// Counts the times the files were not what they had been, or that a document was closed: that
    /// may have been all the server had of a file.
    pub changes: u64,
    /// The file that is kept open for each project, so that the server keeps the project loaded.
    pub anchors: Option<BTreeMap<String, String>>,
    open: HashMap<String, Document>,
    installed: Installed,
}

/// An open document.
#[derive(Default)]
struct Document {
    version: i64,
    /// The [tick](Session::tick) when it was last needed.
    used: AtomicU64,
    /// When the server was last given its text.
    sent: Option<Instant>,
    /// The [end](end_of) of that text.
    end: Option<(usize, usize)>,
}

impl Synced {
    pub fn is_open(&self, path: &str) -> bool {
        self.open.contains_key(path)
    }

    pub fn has_open(&self) -> bool {
        !self.open.is_empty()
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
    /// Whether the files are what they were: only documents are opened, or the server is told once
    /// more while it loads, or so that it does. One that is never given a text may have found
    /// something in another one.
    same: bool,
    files: Files,
    changes: BTreeMap<String, Change>,
    /// The documents to open or change; `None` for one that cannot be sent.
    texts: BTreeMap<String, Option<String>>,
    /// The files the question needs open.
    open: Vec<String>,
    anchors: BTreeMap<String, String>,
    /// Whether the server may load its projects again.
    reloads: bool,
    /// Whether it is told to.
    retry: bool,
    /// The next value of [`Session::looked`].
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
    let bytes = bytes_at(workspace, revision, path, digest).await?;
    Ok(bytes.and_then(|bytes| String::from_utf8(bytes).ok()))
}

/// Like [`text_at`], also of a file that is not UTF-8.
pub(crate) async fn bytes_at(
    workspace: &dyn Workspace,
    revision: &RevisionId,
    path: &str,
    digest: &Digest,
) -> Result<Option<Vec<u8>>, ErrorObject> {
    // The file itself is nearly always still the one of the revision, and quicker to read.
    let now = workspace.read_limited(path, MAX_TEXT_BYTES).await;
    let same = |bytes: &[u8]| reins_core::hash::digest(bytes) == *digest;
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
        .map(|(bytes, _)| bytes))
}

/// Whether `file` was written after a look at the workspace that began at `looked`. A time that is
/// still to come was given to it by something else, and it would be a new one at every look.
fn written_since(file: &Path, looked: SystemTime) -> bool {
    let written = std::fs::metadata(file).and_then(|found| found.modified());
    written.is_ok_and(|written| (looked - CLOCK..=SystemTime::now()).contains(&written))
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
            installed: self.installed(&files, &projects),
            revision: Some(revision),
            files,
            projects,
            ..Synced::default()
        })
    }

    pub fn handles(&self, path: &str) -> bool {
        self.server.language(path).is_some()
    }

    /// Those of `files` with code of the workspace that the server can be asked about: no links,
    /// and no copies that a Go module has of its dependencies.
    pub fn sources<'a>(&'a self, files: &'a Files) -> impl Iterator<Item = &'a String> {
        let go = self.server.traits.projects == Projects::Go;
        files.iter().filter_map(move |(path, (kind, _))| {
            let source = *kind != Kind::Link && self.handles(path);
            (source && !(go && vendored(files, path))).then_some(path)
        })
    }

    /// The [`sources`](Self::sources) that a build of everything takes: `./...` in Go leaves out
    /// what is named so, and there may be errors in it on purpose.
    pub fn built<'a>(&'a self, files: &'a Files) -> impl Iterator<Item = &'a String> {
        let go = self.server.traits.projects == Projects::Go;
        let skipped = |name: &str| name == "testdata" || name.starts_with(['_', '.']);
        let sources = self.sources(files);
        sources.filter(move |path| !(go && path.split('/').any(skipped)))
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

    /// Tell the server what has changed in `workspace` and open the files `open`; `again` when it
    /// is to load everything once more in any case. `None` when it must be started again instead:
    /// it is being stopped then.
    pub async fn sync(
        self: &Arc<Self>,
        workspace: &Arc<dyn Workspace>,
        open: Vec<String>,
        again: bool,
    ) -> Result<Option<Held>, ErrorObject> {
        let task = tokio::spawn(self.clone().tell(workspace.clone(), open, again));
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
        again: bool,
    ) -> Result<Option<Held>, ErrorObject> {
        let directory = directory(&*workspace)?;
        let _turn = self.turn.lock().await;
        let look = self.look(directory, open, again).await?;
        if let Look::Same(synced) = look {
            return Ok(Some(synced));
        }
        // Dropped, a check ends: it is about files that are no longer there, or were not all along.
        let changed = !matches!(&look, Look::Differs(plan) if plan.same);
        let end_check = || changed.then(|| lock(&self.check).take());
        end_check();
        // Waits for the questions about the last revision, which may start a check of it.
        let mut synced = self.synced.clone().write_owned().await;
        end_check();
        let Look::Differs(plan) = look else {
            self.begin_stop();
            return Ok(None);
        };
        let sent = plan.texts.iter().rfind(|(_, text)| text.is_some());
        let sent = sent.map(|(path, _)| path.clone());
        let hears = match self.server.traits.ready {
            Ready::Status => plan.reloads,
            Ready::Quiet => sent.is_some(),
            Ready::Waits | Ready::Log => false,
        };
        let cargo = self.server.traits.projects == Projects::Cargo;
        let first = (plan.retry && cargo).then_some("rust-analyzer/reloadWorkspace");
        self.send(&mut synced, plan).await;
        let about = sent.or_else(|| self.sources(&synced.files).next().cloned());
        if let (true, Some(path)) = (hears, about) {
            self.hear(&path, first);
        }
        Ok(Some(synced.downgrade()))
    }

    /// Compare the workspace with what the server was told.
    async fn look(
        &self,
        directory: &DirWorkspace,
        open: Vec<String>,
        again: bool,
    ) -> Result<Look, ErrorObject> {
        // While it loads, a server reads the files by itself, and later still those that are never
        // opened.
        let answered = self.answered.load(Ordering::Relaxed);
        let reads = !answered || self.server.traits.open == Open::Never;
        let since = reads.then(SystemTime::now);
        let (revision, files) = directory.manifest().await?;
        let synced = self.synced.clone().read_owned().await;
        if self.installed(&files, &synced.projects) != synced.installed {
            return Ok(Look::Again);
        }
        // It would end a check with cargo.
        let retry = again && !lock(&self.check).as_ref().is_some_and(Check::running);
        let mut changes = differences(&synced.files, &files);
        let many = changes.len() > MAX_CHANGES;
        self.touched(&files, &mut changes);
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
            _ => self.anchors(directory, &revision, &files, &synced).await?,
        };

        let needed: Vec<&String> = open.iter().chain(anchors.values()).collect();
        for document in needed.iter().filter_map(|path| synced.open.get(*path)) {
            document.used.store(self.tick(), Ordering::Relaxed);
        }
        let missing =
            |path: &&String| !synced.open.contains_key(*path) && files.contains_key(*path);
        let mut send: BTreeSet<&String> = needed.into_iter().filter(missing).collect();
        if changes.is_empty() && send.is_empty() && !retry {
            *lock(&self.looked) = since;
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
        if many
            || (traits.restarts && structural)
            || projects != synced.projects
            || shared != synced.shared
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
        let same = synced.revision.as_ref() == Some(&revision)
            && (changes.is_empty() || traits.open != Open::Never);
        Ok(Look::Differs(Plan {
            same,
            retry,
            texts,
            open,
            revision,
            files,
            changes,
            anchors,
            reloads: moved || structural || retry,
            since,
        }))
    }

    /// Nothing in here fails or gives up. When the server is gone, nothing is sent, and nobody
    /// asks it.
    async fn send(&self, synced: &mut Synced, plan: Plan) {
        let link = self.link();
        let connection = &link.connection;
        if !plan.changes.is_empty() {
            // Before the first message: the server may answer it before the last one is sent.
            synced.told = Some(Instant::now());
        }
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
        let mut events: Vec<Value> = events
            .map(|(path, how)| json!({"uri": self.uri(path), "type": *how as u8}))
            .collect();
        if plan.retry && self.server.traits.projects == Projects::Go {
            // It reads no file again whose text is the same, but loads everything when it is told
            // of this one, whether there is one or not.
            let uri = self.uri("vendor/modules.txt");
            events.push(json!({"uri": uri, "type": Change::Changed as u8}));
        }
        if !events.is_empty() {
            let params = json!({ "changes": events });
            let method = "workspace/didChangeWatchedFiles";
            connection.notify(method, params).await;
            if self.server.traits.projects == Projects::Go {
                // It takes these changes up only after a delay, but at once when a document is
                // opened or closed. This one is not on disk and has no code.
                let document = json!({
                    "uri": self.uri(NUDGE), "languageId": "plaintext", "version": 1, "text": "",
                });
                let params = json!({ "textDocument": document });
                connection.notify("textDocument/didOpen", params).await;
                self.close(synced, NUDGE).await;
            }
        }
        for (path, text) in &plan.texts {
            let Some(text) = text else { continue };
            let text = without_mark(text);
            let mut change = json!({ "text": text });
            if let (Edits::Range | Edits::Reopen, Some(open)) = (link.edits, synced.open.get(path))
            {
                match open.end.filter(|_| link.edits == Edits::Range) {
                    Some((line, character)) => {
                        let end = json!({"line": line, "character": character});
                        let start = json!({"line": 0, "character": 0});
                        change["range"] = json!({"start": start, "end": end});
                    }
                    None => self.close(synced, path).await,
                }
            }
            let document = synced.open.entry(path.clone()).or_default();
            document.end = end_of(text, link.utf8);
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
                    "contentChanges": [change],
                });
                connection.notify("textDocument/didChange", params).await;
            }
        }
        if self.server.traits.unknown() {
            self.saved(synced, &plan).await;
        }
        // The text the server has of a document is the one of the file, so it can be closed.
        let kept = plan.anchors.values().chain(plan.texts.keys());
        let kept: BTreeSet<&String> = kept.chain(&plan.open).collect();
        while synced.open.len() > MAX_OPEN {
            let others = synced.open.iter().filter(|(path, _)| !kept.contains(path));
            let oldest = others.min_by_key(|(_, open)| open.used.load(Ordering::Relaxed));
            let Some(oldest) = oldest.map(|(path, _)| path.clone()) else {
                break;
            };
            self.close(synced, &oldest).await;
        }

        if !plan.changes.is_empty() {
            synced.changes += 1;
            synced.strays = self.strays(&plan.files, &synced.projects);
            let changed = plan.changes.into_keys().filter(|path| self.handles(path));
            synced.changed.extend(changed);
            synced.changed.retain(|path| plan.files.contains_key(path));
        }
        synced.anchors = Some(plan.anchors);
        synced.revision = Some(plan.revision);
        synced.files = plan.files;
        *lock(&self.looked) = plan.since;
    }

    /// Say that the changed files were saved: some servers look only then at what a change means
    /// for other files. When none of them is open, any other document serves for that.
    async fn saved(&self, synced: &Synced, plan: &Plan) {
        let link = self.link();
        let Some(with_text) = link.saves.filter(|_| !plan.changes.is_empty()) else {
            return;
        };
        let open = |path: &&String| synced.is_open(path);
        let mut saved: Vec<&String> = plan.changes.keys().filter(open).collect();
        if saved.is_empty() && !with_text {
            saved.extend(synced.open.keys().next());
        }
        for path in saved {
            let mut params = json!({"textDocument": {"uri": self.uri(path)}});
            if let (true, Some(Some(text))) = (with_text, plan.texts.get(path)) {
                params["text"] = without_mark(text).into();
            }
            let method = "textDocument/didSave";
            link.connection.notify(method, params).await;
        }
    }

    async fn close(&self, synced: &mut Synced, path: &str) {
        synced.open.remove(path);
        synced.changes += 1;
        let params = json!({"textDocument": {"uri": self.uri(path)}});
        let connection = &self.link().connection;
        connection.notify("textDocument/didClose", params).await;
    }

    /// Counts the uses of documents, so that the oldest is known.
    fn tick(&self) -> u64 {
        self.ticks.fetch_add(1, Ordering::Relaxed)
    }

    /// A server that reads the files by itself may read one that is changed and changed back
    /// before anybody looks. So a file written since the last look counts as changed.
    fn touched(&self, files: &Files, changes: &mut BTreeMap<String, Change>) {
        let Some(looked) = *lock(&self.looked) else {
            return;
        };
        let read = |path: &String| {
            self.handles(path) || self.server.traits.project_files.contains(&file_name(path))
        };
        for path in files.keys().filter(|path| read(path)) {
            if written_since(&Path::new(&self.root).join(path), looked) {
                changes.entry(path.clone()).or_insert(Change::Changed);
            }
        }
    }

    /// The file to keep open for each project, for a server that forgets a project without one.
    async fn anchors(
        &self,
        directory: &DirWorkspace,
        revision: &RevisionId,
        files: &Files,
        synced: &Synced,
    ) -> Result<BTreeMap<String, String>, ErrorObject> {
        if self.server.traits.projects != Projects::TypeScript {
            return Ok(BTreeMap::new());
        }
        let mut handled: BTreeSet<&String> = self.sources(files).collect();
        let kept = synced.anchors.clone().unwrap_or_default();
        loop {
            let anchors = representatives(handled.iter().copied(), &synced.projects, &kept);
            let count = handled.len();
            for path in anchors
                .values()
                .filter(|path| !synced.open.contains_key(*path))
            {
                let (_, digest) = &files[path];
                if text_at(directory, revision, path, digest).await?.is_none() {
                    handled.remove(path);
                }
            }
            if handled.len() == count {
                return Ok(anchors);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The time of a file comes from a clock that lags behind the one a program reads.
    #[test]
    fn a_file_that_is_written_right_after_a_look_was_written_since() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a");
        for round in 0..200 {
            let looked = SystemTime::now();
            std::fs::write(&file, round.to_string()).unwrap();
            assert!(written_since(&file, looked), "round {round}");
        }
        let (now, second) = (SystemTime::now(), Duration::from_secs(1));
        assert!(!written_since(&file, now + second));
        assert!(!written_since(&dir.path().join("gone"), now));
        let opened = std::fs::File::options().write(true).open(&file).unwrap();
        opened.set_modified(now + 60 * second).unwrap();
        assert!(!written_since(&file, now));
    }
}
