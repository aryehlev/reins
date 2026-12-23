//! The servers that run: one for each configured server and workspace directory. They are started
//! when somebody asks, and stopped when nobody does, when another one needs their place, before
//! their directory is removed, and at the end.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use async_trait::async_trait;
use reins_core::error::errors;
use reins_core::tool::Tool;
use reins_core::workspace::{OpenWorkspace, RunClaim, Workspace, WorkspaceProvider};
use reins_protocol::ident::{RunId, WorkspaceId};
use reins_protocol::{ErrorCode, ErrorObject};
use reins_tools::Executor;
use tokio::sync::Notify;
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::Instant;

use crate::ask::{Stop, Turn, LATER};
use crate::config::{ConfigError, Options, Server};
use crate::connection::End;
use crate::session::{lock, Session, Setup};
use crate::Log;

/// A server that ends that soon after its start did not work.
const EARLY: Duration = Duration::from_secs(60);
/// After that many of them in a row it is not started for [`PAUSE`].
const MAX_EARLY: u32 = 3;
const PAUSE: Duration = Duration::from_secs(60);

/// The name of a server and the directory it runs for.
type Key = (String, String);

/// The language servers of a runtime or an engine: made once, used by every run.
///
/// Give the engine the [`tools`](Self::tools) and the [`guard`](Self::guard) of its workspaces,
/// and [`stop`](Self::stop) it at the end. Dropping it stops the servers too, without waiting.
pub struct LanguageServers {
    servers: Vec<Arc<Server>>,
    executor: Arc<Executor>,
    log: Option<Log>,
    options: Options,
    state: Mutex<State>,
    /// A server is gone or free.
    changed: Notify,
}

#[derive(Default)]
struct State {
    sessions: BTreeMap<Key, Entry>,
    early: BTreeMap<Key, Early>,
    /// Workspaces that are being removed; without an ID all of the run.
    closing: Vec<(RunId, Option<WorkspaceId>)>,
    /// The runs that have questions, with what is set when the run is released.
    released: BTreeMap<RunId, Weak<AtomicBool>>,
    stopped: bool,
    /// Stops idle servers; there is one while a server runs.
    timer: Option<AbortHandle>,
}

struct Entry {
    session: Arc<Session>,
    /// How many questions it has.
    uses: usize,
    used: Instant,
}

/// The ends of a server soon after its start, in a row.
#[derive(Clone, Copy, Default)]
struct Early {
    count: u32,
    until: Option<Instant>,
}

impl Early {
    /// It ended by itself after `lived`.
    fn ended(&mut self, lived: Duration, now: Instant) {
        self.count = if lived < EARLY { self.count + 1 } else { 0 };
        if self.count >= MAX_EARLY {
            *self = Early {
                count: 0,
                until: Some(now + PAUSE),
            };
        }
    }

    fn pauses(&self, now: Instant) -> bool {
        self.until.is_some_and(|until| now < until)
    }
}

/// What a question is about and how long it may take.
#[derive(Clone)]
pub(crate) struct Subject {
    pub workspace: Arc<dyn Workspace>,
    pub root: String,
    /// See [`Session::owner`].
    pub owner: Option<(RunId, WorkspaceId)>,
    /// Set when the run is released: no server is started for this question any more.
    pub released: Arc<AtomicBool>,
    /// When it was asked. It may take several [turns](LanguageServers::turn).
    pub asked: Instant,
    /// How long a server that is not ready is waited for.
    pub wait: Instant,
    /// How long an answer is waited for.
    pub until: Instant,
}

/// A server in use: it is not stopped to make room or for being idle.
pub(crate) struct Lease {
    pub session: Arc<Session>,
    key: Key,
    pool: Weak<LanguageServers>,
}

impl Lease {
    /// Another use of the same server.
    pub fn share(&self) -> Self {
        if let Some(pool) = self.pool.upgrade() {
            if let Some(entry) = lock(&pool.state).sessions.get_mut(&self.key) {
                if Arc::ptr_eq(&entry.session, &self.session) {
                    entry.uses += 1;
                }
            }
        }
        Self {
            session: self.session.clone(),
            key: self.key.clone(),
            pool: self.pool.clone(),
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.upgrade() {
            if let Some(entry) = lock(&pool.state).sessions.get_mut(&self.key) {
                if Arc::ptr_eq(&entry.session, &self.session) {
                    entry.uses -= 1;
                    entry.used = Instant::now();
                }
            }
            pool.changed.notify_waiters();
        }
    }
}

impl LanguageServers {
    /// The servers of `options`, started by `executor`. Nothing is started yet, and whether the
    /// programs are installed is not checked.
    ///
    /// # Errors
    /// What is wrong with the options, and where.
    pub fn new(options: Options, executor: Arc<Executor>) -> Result<Arc<Self>, ConfigError> {
        Self::build(options, executor, None)
    }

    /// As [`new`](Self::new). `log` is told when a server cannot be started, ends by itself or is
    /// stopped for a fault, with the end of what it wrote to its standard error. The errors of the
    /// tools do not contain that.
    ///
    /// # Errors
    /// What is wrong with the options, and where.
    pub fn with_log(
        options: Options,
        executor: Arc<Executor>,
        log: impl Fn(&str) + Send + Sync + 'static,
    ) -> Result<Arc<Self>, ConfigError> {
        Self::build(options, executor, Some(Arc::new(log)))
    }

    fn build(
        options: Options,
        executor: Arc<Executor>,
        log: Option<Log>,
    ) -> Result<Arc<Self>, ConfigError> {
        Ok(Arc::new(Self {
            servers: options.resolve(&|name| executor.parent_var(name))?,
            executor,
            log,
            options,
            state: Mutex::default(),
            changed: Notify::new(),
        }))
    }

    /// `code.definition`, `code.references`, `code.symbols` and `code.diagnostics`; none when no
    /// server is configured.
    pub fn tools(self: &Arc<Self>) -> Vec<Arc<dyn Tool>> {
        if self.servers.is_empty() {
            return Vec::new();
        }
        crate::tools::all(self)
    }

    /// Stop the servers of the disposable workspaces of `run`, and wait until they are gone. The
    /// questions about these workspaces that have no answer yet fail.
    pub async fn release(&self, run: &RunId) {
        let asked = lock(&self.state).released.remove(run);
        if let Some(released) = asked.and_then(|asked| asked.upgrade()) {
            released.store(true, Ordering::Relaxed);
            // Some may wait for a server to make room.
            self.changed.notify_waiters();
        }
        self.stop_where(|owner| owner.0 == *run).await;
    }

    /// [`Subject::released`] of a new question about a workspace of `owner`.
    pub(crate) fn released(&self, owner: Option<&(RunId, WorkspaceId)>) -> Arc<AtomicBool> {
        let Some((run, _)) = owner else {
            return Arc::default();
        };
        let runs = &mut lock(&self.state).released;
        runs.retain(|_, released| released.strong_count() > 0);
        let asked = runs.get(run).and_then(Weak::upgrade);
        asked.unwrap_or_else(|| {
            let released = Arc::default();
            runs.insert(run.clone(), Arc::downgrade(&released));
            released
        })
    }

    /// Stop every server, and answer no further question. The tasks added to `stops` end when the
    /// servers are gone, at the latest after [`stop_limit`](Self::stop_limit).
    pub fn begin_stop(&self, stops: &mut JoinSet<()>) {
        let mut state = lock(&self.state);
        state.stopped = true;
        for entry in state.sessions.values() {
            entry.session.begin_stop();
            let session = entry.session.clone();
            stops.spawn(async move { session.gone().await });
        }
        drop(state);
        self.changed.notify_waiters();
    }

    /// [`begin_stop`](Self::begin_stop), and wait until the servers are gone.
    pub async fn stop(&self) {
        let mut stops = JoinSet::new();
        self.begin_stop(&mut stops);
        while stops.join_next().await.is_some() {}
    }

    /// The longest a stop takes: a server has [`Options::stop_ms`] to answer `shutdown`, to exit,
    /// and to exit after SIGTERM.
    pub fn stop_limit(&self) -> Duration {
        Duration::from_millis(self.options.stop_ms) * 3 + Duration::from_secs(1)
    }

    /// `workspaces`, but the servers of a directory are stopped before it is removed: on Windows
    /// a directory cannot be removed while a program runs in it, elsewhere the program would
    /// write into what is being removed.
    pub fn guard(
        self: &Arc<Self>,
        workspaces: Arc<dyn WorkspaceProvider>,
    ) -> Arc<dyn WorkspaceProvider> {
        Arc::new(Guard {
            servers: self.clone(),
            workspaces,
        })
    }

    async fn stop_where(&self, belongs: impl Fn(&(RunId, WorkspaceId)) -> bool) {
        let mut stopping = Vec::new();
        for entry in lock(&self.state).sessions.values() {
            if entry.session.owner.as_ref().is_some_and(&belongs) {
                entry.session.begin_stop();
                stopping.push(entry.session.clone());
            }
        }
        for session in stopping {
            session.gone().await;
        }
    }

    /// The configured servers.
    pub(crate) fn servers(&self) -> &[Arc<Server>] {
        &self.servers
    }

    pub(crate) fn options(&self) -> &Options {
        &self.options
    }

    /// `server` for the workspace of `subject`: started, ready, told of every change, and with the
    /// files `open` open; `wide` when the question is about more than those files.
    pub(crate) async fn turn(
        self: &Arc<Self>,
        server: &Arc<Server>,
        subject: &Subject,
        mut open: Vec<String>,
        wide: bool,
    ) -> Result<Turn, Stop> {
        // Whether it loads everything again, because what was missing may have come.
        let mut again = false;
        loop {
            let lease = self.lease(server, subject).await?;
            let session = lease.session.clone();
            // A session that was stopped to start it again, or to make room before this question
            // was counted, is replaced by the next turn of the loop.
            match session.ready(subject.wait).await {
                Err(Stop::Failed(_)) if session.was_stopped() => continue,
                ready => ready?,
            }
            let began = Instant::now();
            let told = session.sync(&subject.workspace, open.clone(), again);
            let told = tokio::time::timeout_at(subject.wait, told).await;
            let Ok(told) = told else {
                let what = "is busy with another question";
                return Err(Stop::Note(format!("{} {what}; {LATER}", server.name)));
            };
            let Some(synced) = told? else { continue };
            let turn = Turn {
                synced,
                lease,
                workspace: subject.workspace.clone(),
                wait: subject.wait,
                until: subject.until,
            };
            // The server may load again because of what it was told, or has not read it yet.
            let ready = session.ready(subject.wait).await;
            if again {
                *lock(&session.loaded) = (began, began.elapsed());
            }
            ready?;
            if wide {
                turn.find_missing(subject.wait).await;
                let loose = turn.loose().await?;
                let closed = loose.iter().any(|path| !turn.synced.is_open(path));
                // One that is still closed after it was in the list cannot be opened.
                if closed && !loose.iter().all(|path| open.contains(path)) {
                    open.extend(loose);
                    continue;
                }
            }
            if session.missing().is_none() {
                if again {
                    // What a check has found is about what was there before.
                    lock(&session.check).take();
                }
            } else if !again && session.may_load(subject.asked) {
                again = true;
                continue;
            }
            return Ok(turn);
        }
    }

    /// The session of `server` for the directory of `subject`; it is started when there is none,
    /// when there is room for it.
    async fn lease(
        self: &Arc<Self>,
        server: &Arc<Server>,
        subject: &Subject,
    ) -> Result<Lease, Stop> {
        let key = (server.name.clone(), subject.root.clone());
        loop {
            let mut changed = std::pin::pin!(self.changed.notified());
            changed.as_mut().enable();
            if let Some(session) = self.find(&key, server, subject)? {
                return Ok(Lease {
                    session,
                    key,
                    pool: Arc::downgrade(self),
                });
            }
            if tokio::time::timeout_at(subject.wait, changed)
                .await
                .is_err()
            {
                if lock(&self.state).sessions.contains_key(&key) {
                    let name = &server.name;
                    return Err(Stop::Note(format!("{name} is started again; {LATER}")));
                }
                let most = self.options.max_running;
                return Err(Stop::Note(format!(
                    "{most} language servers are running and busy, and no more may run at the \
                     same time; {LATER}"
                )));
            }
        }
    }

    /// `None`: something has to end first.
    fn find(
        self: &Arc<Self>,
        key: &Key,
        server: &Arc<Server>,
        subject: &Subject,
    ) -> Result<Option<Arc<Session>>, ErrorObject> {
        let now = Instant::now();
        let mut state = lock(&self.state);
        if state.stopped {
            return Err(failed("the language servers were stopped".to_owned()));
        }
        if let Some(owner) = &subject.owner {
            let closing = |(run, id): &(RunId, Option<WorkspaceId>)| {
                *run == owner.0 && id.as_ref().is_none_or(|id| *id == owner.1)
            };
            if subject.released.load(Ordering::Relaxed) || state.closing.iter().any(closing) {
                return Err(errors::not_found(
                    "workspace",
                    "workspace",
                    owner.1.as_str(),
                ));
            }
        }
        if let Some(entry) = state.sessions.get_mut(key) {
            if !entry.session.usable() {
                return Ok(None);
            }
            entry.uses += 1;
            return Ok(Some(entry.session.clone()));
        }
        if state.early.get(key).is_some_and(|early| early.pauses(now)) {
            let name = &server.name;
            let message = format!(
                "{name} ended {MAX_EARLY} times soon after it was started and is not started again \
                 for a minute; use workspace.search instead"
            );
            return Err(failed(message).with_data("reason", "server_keeps_ending"));
        }
        if state.sessions.len() >= self.options.max_running {
            let idle = state.sessions.values().filter(|entry| entry.uses == 0);
            if let Some(oldest) = idle.min_by_key(|entry| entry.used) {
                // It may be ending already.
                oldest.session.begin_stop();
            }
            return Ok(None);
        }
        let session = Session::new(server.clone(), subject.root.clone(), subject.owner.clone());
        let session = Arc::new(session);
        let entry = Entry {
            session: session.clone(),
            uses: 1,
            used: now,
        };
        state.sessions.insert(key.clone(), entry);
        if state.timer.is_none() {
            let idle = stop_idle(Arc::downgrade(self), self.options.idle_ms);
            state.timer = Some(tokio::spawn(idle).abort_handle());
        }
        drop(state);
        let setup = Setup {
            executor: self.executor.clone(),
            workspace: subject.workspace.clone(),
            init: Duration::from_millis(self.options.init_ms),
            stop: Duration::from_millis(self.options.stop_ms),
            log: self.log.clone(),
        };
        // Not a task of the call: a start that outlives it serves the next one.
        let (pool, key, session) = (Arc::downgrade(self), key.clone(), session);
        let running = session.clone();
        tokio::spawn(async move {
            running.clone().run(setup).await;
            if let Some(pool) = pool.upgrade() {
                pool.bury(&key, &running);
            }
        });
        Ok(Some(session))
    }

    /// The process of `session` is gone.
    fn bury(&self, key: &Key, session: &Session) {
        let mut state = lock(&self.state);
        state.sessions.remove(key);
        if let Some(End::Exited | End::Fault(_) | End::Start(_) | End::Mute(_)) = session.end() {
            state.early.retain(|(_, root), _| Path::new(root).exists());
            let early = state.early.entry(key.clone()).or_default();
            early.ended(session.born.elapsed(), Instant::now());
        }
        if state.sessions.is_empty() {
            if let Some(timer) = state.timer.take() {
                timer.abort();
            }
        }
        drop(state);
        self.changed.notify_waiters();
    }
}

impl Drop for LanguageServers {
    fn drop(&mut self) {
        let state = self.state.get_mut();
        let state = state.unwrap_or_else(std::sync::PoisonError::into_inner);
        for entry in state.sessions.values() {
            entry.session.begin_stop();
        }
        if let Some(timer) = &state.timer {
            timer.abort();
        }
    }
}

/// Stop the servers nobody has asked for `idle_ms`.
async fn stop_idle(pool: Weak<LanguageServers>, idle_ms: u64) {
    let idle = Duration::from_millis(idle_ms);
    loop {
        let now = Instant::now();
        let next = {
            let Some(pool) = pool.upgrade() else { return };
            let state = lock(&pool.state);
            let mut next = now + idle;
            for entry in state.sessions.values().filter(|entry| entry.uses == 0) {
                if entry.used + idle <= now {
                    entry.session.begin_stop();
                } else {
                    next = next.min(entry.used + idle);
                }
            }
            next
        };
        tokio::time::sleep_until(next).await;
    }
}

fn failed(message: String) -> ErrorObject {
    ErrorObject::new(ErrorCode::ToolFailed, message)
}

/// See [`LanguageServers::guard`].
struct Guard {
    servers: Arc<LanguageServers>,
    workspaces: Arc<dyn WorkspaceProvider>,
}

/// While it lives, no server is started for the workspace, or for those of the run without an ID.
struct Closing<'a>(&'a LanguageServers, (RunId, Option<WorkspaceId>));

impl<'a> Closing<'a> {
    fn new(servers: &'a LanguageServers, run: &RunId, id: Option<&WorkspaceId>) -> Self {
        let workspace = (run.clone(), id.cloned());
        lock(&servers.state).closing.push(workspace.clone());
        Self(servers, workspace)
    }
}

impl Drop for Closing<'_> {
    fn drop(&mut self) {
        let closing = &mut lock(&self.0.state).closing;
        if let Some(index) = closing.iter().position(|workspace| *workspace == self.1) {
            closing.swap_remove(index);
        }
    }
}

#[async_trait]
impl WorkspaceProvider for Guard {
    async fn open(&self, request: OpenWorkspace) -> Result<Arc<dyn Workspace>, ErrorObject> {
        self.workspaces.open(request).await
    }

    async fn discard(&self, run: &RunId, id: &WorkspaceId) -> Result<(), ErrorObject> {
        let _closing = Closing::new(&self.servers, run, Some(id));
        let belongs = |owner: &(RunId, WorkspaceId)| (&owner.0, &owner.1) == (run, id);
        self.servers.stop_where(belongs).await;
        self.workspaces.discard(run, id).await
    }

    async fn release_run(&self, run: &RunId) -> Result<bool, ErrorObject> {
        let _closing = Closing::new(&self.servers, run, None);
        self.servers.release(run).await;
        self.workspaces.release_run(run).await
    }

    async fn claim(&self, run: &RunId) -> Result<RunClaim, ErrorObject> {
        self.workspaces.claim(run).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_server_that_keeps_ending_is_left_alone_for_a_while() {
        let (now, second) = (Instant::now(), Duration::from_secs(1));
        let mut early = Early::default();
        early.ended(second, now);
        early.ended(second, now);
        assert!(!early.pauses(now));
        early.ended(EARLY, now);
        early.ended(second, now);
        early.ended(second, now);
        assert!(!early.pauses(now), "it had worked in between");
        early.ended(second, now);
        assert!(early.pauses(now + PAUSE - second));
        assert!(!early.pauses(now + PAUSE));
        early.ended(second, now + PAUSE);
        assert!(!early.pauses(now + PAUSE), "it is counted from the start");
    }

    #[test]
    fn nothing_is_kept_about_a_directory_that_is_gone() {
        let options = r#"{"servers": {"toy": {"command": ["toy"], "files": {"toy": "toy"}}}}"#;
        let options = serde_json::from_str(options).unwrap();
        let servers = LanguageServers::new(options, Arc::new(Executor::new())).unwrap();
        for _ in 0..3 {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().to_str().unwrap().to_owned();
            let session = Session::new(servers.servers[0].clone(), root.clone(), None);
            session.over(&End::Exited);
            servers.bury(&("toy".to_owned(), root), &session);
        }
        assert_eq!(lock(&servers.state).early.len(), 1);
    }
}
