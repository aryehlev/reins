//! One process of a server for one workspace directory: how it starts, how its end is noticed, and
//! how it is stopped. A task of its own does all of it, so nothing here depends on the call that
//! was first to need the server.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, SystemTime};

use reins_core::call::CancelToken;
use reins_core::workspace::Workspace;
use reins_protocol::ident::{RunId, WorkspaceId};
use reins_protocol::ErrorObject;
use reins_tools::{Command, ExecError, Executor, Process};
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::RwLock;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::ask::Coverage;
use crate::check::{Check, Run};
use crate::config::{merge, Server};
use crate::connection::{Connection, End, Failure, Opened};
use crate::events::{Events, Stage};
use crate::installed::interpreter;
use crate::preset::{Diagnostics, Projects};
use crate::projects::unused;
use crate::sync::{directory, Synced, MAX_PROJECTS};
use crate::text::one_line;
use crate::{uri, Log};

/// A server that takes longer than this to load everything is seldom made to.
const SLOW: Duration = Duration::from_secs(2);
/// How much of the end of a server's standard error the log gets.
const LAST_WORDS_BYTES: usize = 8 * 1024;
/// The most a server may take to [read what it was sent](Session::hear).
const HEARS: Duration = Duration::from_secs(60);
/// How long the output of a process that is gone is still read. It is all there at once; the bound
/// is for a process outside of the server's group that holds the pipe.
const FLUSH: Duration = Duration::from_millis(500);

/// What is known of a server that has answered `initialize`.
pub(crate) struct Link {
    pub connection: Arc<Connection>,
    /// Whether positions count bytes, not UTF-16 units.
    pub utf8: bool,
    /// What it said it can do.
    pub capabilities: Value,
    /// How it is told of a change of an open document.
    pub edits: Edits,
    /// Whether it is told that a document was saved, and then whether with the text.
    pub saves: Option<bool>,
}

/// How a server learns the new text of an open document.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Edits {
    /// It gets the text.
    Whole,
    /// As an edit of all of the last text. Some servers fail on one that does not say where.
    Range,
    /// It is told of none: the document is closed and opened again.
    Reopen,
}

/// What a server says with `textDocumentSync`: an object, or only the number of a kind of edits,
/// which includes that it wants to know of saves.
fn edits(says: &Value) -> (Edits, Option<bool>) {
    let edits = match says.as_u64().or(says["change"].as_u64()) {
        Some(1) => Edits::Whole,
        Some(2) => Edits::Range,
        _ => Edits::Reopen,
    };
    let saves = match &says["save"] {
        _ if says.is_u64() => (edits != Edits::Reopen).then_some(false),
        Value::Null | Value::Bool(false) => None,
        save => Some(save["includeText"] == true),
    };
    (edits, saves)
}

pub(crate) struct Session {
    pub server: Arc<Server>,
    /// The workspace directory.
    pub root: String,
    /// The run and the workspace the directory belongs to; `None` when it is not a copy.
    pub owner: Option<(RunId, WorkspaceId)>,
    pub born: Instant,
    pub events: Arc<Events>,
    link: OnceLock<Link>,
    /// What the server was told. Questions hold it to read, so an answer is about one state.
    pub synced: Arc<RwLock<Synced>>,
    /// Held while the workspace is compared with [`synced`](Self::synced) and the server told of
    /// the differences, so that an older look at the workspace never comes after a newer one.
    pub turn: Arc<tokio::sync::Mutex<()>>,
    /// The check of the whole workspace that goes on or was done for the present state.
    pub check: Mutex<Option<Check>>,
    /// The last run of `cargo check` when its end was not waited for.
    pub cargo_check: tokio::sync::Mutex<Option<Run>>,
    /// Which files a TypeScript server has.
    pub coverage: Mutex<Coverage>,
    /// When the workspace was last looked at, while the server may read files by itself.
    pub looked: Mutex<Option<SystemTime>>,
    /// Whether it has answered a question.
    pub answered: AtomicBool,
    pub ticks: AtomicU64,
    /// When it last began to load everything, and how long that took.
    pub loaded: Mutex<(Instant, Duration)>,
    /// Where the Python of the server is.
    pub interpreter: OnceLock<Vec<PathBuf>>,
    stop: CancelToken,
}

/// How a session is run.
pub(crate) struct Setup {
    pub executor: Arc<Executor>,
    /// The workspace of the call that needed the server first.
    pub workspace: Arc<dyn Workspace>,
    pub init: Duration,
    pub stop: Duration,
    pub log: Option<Log>,
}

/// A process that was started.
struct Started {
    process: Process,
    opened: Opened,
    last_words: LastWords,
    /// `initializationOptions`.
    options: Option<Value>,
}

/// What a panic left in a lock is still right: nothing in here panics between two changes.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Session {
    pub fn new(server: Arc<Server>, root: String, owner: Option<(RunId, WorkspaceId)>) -> Self {
        Self {
            events: Arc::new(Events::new(server.settings.clone())),
            server,
            root,
            owner,
            born: Instant::now(),
            link: OnceLock::new(),
            synced: Arc::default(),
            turn: Arc::default(),
            check: Mutex::default(),
            cargo_check: tokio::sync::Mutex::default(),
            coverage: Mutex::default(),
            looked: Mutex::default(),
            answered: AtomicBool::new(false),
            ticks: AtomicU64::new(0),
            loaded: Mutex::new((Instant::now(), Duration::ZERO)),
            interpreter: OnceLock::new(),
            stop: CancelToken::new(),
        }
    }

    /// Whether the server said that it answers `method`, with `member` of its capabilities or
    /// later.
    pub fn offers(&self, method: &str, member: &str) -> bool {
        let offer = &self.link().capabilities[member];
        !offer.is_null() && *offer != false || self.events.signals.borrow().answers(method)
    }

    /// Whether it pushes its diagnostics because it cannot be asked for them.
    pub fn pushes(&self) -> bool {
        self.server.traits.diagnostics == Diagnostics::Offered
            && !self.offers("textDocument/diagnostic", "diagnosticProvider")
    }

    /// What it could not find, as far as it has said so by itself. That may come without a change
    /// in the workspace, and only when it loads everything again it looks for it.
    pub fn missing(&self) -> Option<String> {
        match self.server.traits.projects {
            Projects::Cargo => self.trouble(),
            Projects::Go => {
                let signals = self.events.signals.borrow();
                let mut pushed = signals.pushed.values().flat_map(|pushed| &pushed.items);
                let broken = pushed.find(|item| item["code"] == "BrokenImport")?;
                Some(one_line(broken["message"].as_str().unwrap_or_default()))
            }
            _ => None,
        }
    }

    /// Whether it is worth to look again for a question of `asked`: it has not begun to load since,
    /// and does not spend most of the time on it.
    pub fn may_load(&self, asked: Instant) -> bool {
        let (began, took) = *lock(&self.loaded);
        began < asked && (took < SLOW || began + took * 10 < asked)
    }

    /// The connection; only after the session was up.
    pub fn link(&self) -> &Link {
        self.link.get().expect("the session is up")
    }

    /// Why the session is over, once it is.
    pub fn end(&self) -> Option<End> {
        match &self.events.signals.borrow().stage {
            Stage::Over(end) => Some(end.clone()),
            _ => None,
        }
    }

    /// Not ready before it has answered a cheap question about the file `path`, whatever the
    /// answer: then it has read what it was sent before. A busy server says only then that it
    /// loads again because of that, and one that takes a question while a change still waits in
    /// its queue answers it about the old text. It is asked `first` before, if that is given.
    pub fn hear(self: &Arc<Self>, path: &str, first: Option<&'static str>) {
        self.events
            .signals
            .send_modify(|signals| signals.unheard += 1);
        let start = json!({"line": 0, "character": 0});
        let params = json!({"textDocument": {"uri": self.uri(path)}, "position": start});
        let session = self.clone();
        tokio::spawn(async move {
            let connection = &session.link().connection;
            let answers = async {
                if let Some(first) = first {
                    let _ = connection.request(first, Value::Null).await;
                }
                // Nobody else asks that: a server may keep its answer for the same question about
                // the same text.
                connection.request("textDocument/hover", params).await
            };
            let _ = tokio::time::timeout(HEARS, answers).await;
            session.events.signals.send_modify(|signals| {
                signals.unheard -= 1;
                if !session.server.traits.unknown() {
                    signals.settle();
                } else if !session.answered.load(Ordering::Relaxed) {
                    // It may have begun to read the project because it was given a file.
                    signals.heard = Instant::now();
                }
            });
        });
    }

    /// Whether a new question can use it.
    pub fn usable(&self) -> bool {
        !self.stop.is_cancelled() && self.end().is_none()
    }

    /// Stop the server. Its questions fail.
    pub fn begin_stop(&self) {
        self.stop.cancel();
    }

    /// Wait until the process is gone.
    pub async fn gone(&self) {
        let mut signals = self.events.signals.subscribe();
        let _ = signals.wait_for(|signals| signals.gone).await;
    }

    pub fn over(&self, end: &End) {
        self.events
            .signals
            .send_modify(|signals| signals.stage = Stage::Over(end.clone()));
    }

    /// The task of the session: from the start of the server until its process is gone.
    pub async fn run(self: Arc<Self>, setup: Setup) {
        let end = tokio::spawn(self.clone().live(setup)).await;
        let end = end.unwrap_or_else(|_| End::Start("an internal error".to_owned()));
        self.events.signals.send_modify(|signals| {
            signals.stage = Stage::Over(end);
            signals.gone = true;
        });
    }

    async fn live(self: Arc<Self>, setup: Setup) -> End {
        let temporary = match Temporary::create() {
            Ok(temporary) => temporary,
            Err(error) => {
                return End::Start(format!("no temporary directory can be made: {error}"))
            }
        };
        let started = tokio::select! {
            started = self.start(&setup, &temporary) => started,
            () = self.stop.cancelled() => Err(End::Stopped),
        };
        let Started {
            mut process,
            opened,
            last_words,
            options,
        } = match started {
            Ok(started) => started,
            Err(end) => return end,
        };
        let Opened {
            connection,
            mut reader,
            mut writer,
        } = opened;
        let life = async {
            let up = tokio::time::timeout(setup.init, self.initialize(options, &connection));
            match up.await {
                Ok(Ok(())) => std::future::pending().await,
                Ok(Err(end)) => end,
                Err(_) => {
                    let limit = setup.init.as_millis();
                    End::Mute(format!("it did not answer initialize within {limit} ms"))
                }
            }
        };
        let end = tokio::select! {
            end = life => end,
            () = self.stop.cancelled() => End::Stopped,
            end = &mut reader => end.unwrap_or(End::Exited),
            end = &mut writer => end.unwrap_or(End::Exited),
            _ = process.exited() => End::Exited,
        };
        let up = self.link.get().is_some();
        let end = match end {
            End::Exited if !up => End::Mute("it exited before it answered initialize".to_owned()),
            end => end,
        };
        connection.end(&end);
        self.over(&end);
        if up && end == End::Stopped {
            let goodbye = async {
                connection.shut_down().await;
                let _ = (&mut writer).await;
            };
            let _ = tokio::time::timeout(setup.stop, goodbye).await;
        }
        // Closes the server's input, if that has not been done.
        writer.abort();
        process.stop(setup.stop).await;
        reader.abort();
        if let (Some(log), false) = (&setup.log, end == End::Stopped) {
            let words = last_words.get().await;
            let what = end.what(&self.server.name);
            log(&format!("{what}. The end of its standard error:\n{words}"));
        }
        drop(temporary);
        end
    }

    async fn start(&self, setup: &Setup, temporary: &Temporary) -> Result<Started, End> {
        let failed = |error: ErrorObject| End::Start(error.message);
        let directory = directory(&*setup.workspace).map_err(failed)?;
        *lock(&self.looked) = Some(SystemTime::now());
        self.interpreter
            .get_or_init(|| interpreter(&self.server, &self.root, &setup.executor));
        let (revision, files) = directory.manifest().await.map_err(failed)?;
        let synced = self.first(directory, revision, files);
        let synced = synced.await.map_err(failed)?;
        let folders = self.folders(&synced);
        self.events.folders.get_or_init(|| folders);
        if self.server.traits.projects == Projects::Go {
            let apart = unused(&synced.projects, &synced.files).into_iter();
            let apart = apart.filter_map(|dir| uri::to_path(&self.uri(dir), cfg!(windows)));
            let alone = json!({"env": {"GOWORK": "off"}});
            let apart = apart.map(|path| (path, alone.clone())).collect();
            self.events.scoped.get_or_init(|| apart);
        }
        *self.synced.write().await = synced;

        let mut command = Command::new(self.server.command.clone(), &self.root);
        command.env = self.server.env.clone();
        for name in ["TMPDIR", "TEMP", "TMP"] {
            let path = temporary.0.to_string_lossy();
            command.env.insert(name.to_owned(), path.into_owned());
        }
        if self.server.traits.projects == Projects::Cargo {
            // Where cargo writes the lock file of a project that has none; not into the project.
            // For one that has a lock file the server sets the variable to a copy of that.
            let path = temporary.0.join("Cargo.lock");
            let name = "CARGO_RESOLVER_LOCKFILE_PATH".to_owned();
            let path = || path.to_string_lossy().into_owned();
            command.env.entry(name).or_insert_with(path);
        }
        let failed = |error: ExecError| match error {
            ExecError::NotFound(program) => End::Missing(program),
            other => End::Start(other.to_string()),
        };
        let mut options = self.server.options.clone();
        if self.server.traits.projects == Projects::TypeScript {
            let options = options.get_or_insert(Value::Null);
            if options["tsserver"]["path"].is_null() {
                let library = typescript_beside(&command, &setup.executor).map_err(failed)?;
                merge(options, &json!({"tsserver": {"path": library}}));
            }
        }
        let mut process = setup.executor.start(command).await.map_err(failed)?;
        let streams = (
            process.take_stdout(),
            process.take_stdin(),
            process.take_stderr(),
        );
        let (Some(output), Some(input), Some(errors)) = streams else {
            return Err(End::Start("it has no standard streams".to_owned()));
        };
        Ok(Started {
            opened: Connection::open(output, input, self.events.clone(), self.server.traits.kept),
            process,
            last_words: LastWords::of(errors),
            options,
        })
    }

    /// The projects the server is told of when it is started, and how many more there are.
    pub fn told_of<'a>(&self, synced: &'a Synced) -> (&'a [String], usize) {
        match self.server.traits.projects {
            Projects::Cargo | Projects::Go => {
                let count = synced.projects.len().min(MAX_PROJECTS);
                (&synced.projects[..count], synced.projects.len() - count)
            }
            // It finds them by itself, or by the files that are opened.
            Projects::Root | Projects::Python | Projects::TypeScript => (&[], 0),
        }
    }

    /// `workspaceFolders`: each project, or the workspace directory when there is none.
    fn folders(&self, synced: &Synced) -> Value {
        let mut dirs: Vec<&str> = self.told_of(synced).0.iter().map(String::as_str).collect();
        if dirs.is_empty() {
            dirs.push("");
        }
        let folder = |dir: &&str| json!({"uri": self.uri(dir), "name": if dir.is_empty() { "." } else { dir }});
        dirs.iter().map(folder).collect()
    }

    /// The URI of the file or directory `path` of the workspace.
    pub fn uri(&self, path: &str) -> String {
        if path.is_empty() {
            return uri::from_path(&self.root, cfg!(windows));
        }
        let root = self.root.trim_end_matches(['/', '\\']);
        uri::from_path(&format!("{root}/{path}"), cfg!(windows))
    }

    async fn initialize(
        &self,
        options: Option<Value>,
        connection: &Arc<Connection>,
    ) -> Result<(), End> {
        let unknown = self.server.traits.unknown();
        let params = json!({
            "processId": std::process::id(),
            "clientInfo": {"name": "reins", "version": env!("CARGO_PKG_VERSION")},
            "rootPath": self.root,
            "rootUri": self.uri(""),
            "workspaceFolders": self.events.folders.get(),
            "initializationOptions": options,
            "capabilities": {
                "general": {"positionEncodings": ["utf-8", "utf-16"]},
                "window": {"workDoneProgress": true},
                "workspace": {
                    "configuration": true,
                    "workspaceFolders": true,
                    "didChangeWatchedFiles": {
                        "dynamicRegistration": true,
                        "relativePatternSupport": true,
                    },
                    "diagnostics": {"refreshSupport": true},
                },
                "textDocument": {
                    "synchronization": {"didSave": unknown},
                    "definition": {"linkSupport": true},
                    "references": {},
                    "documentSymbol": {"hierarchicalDocumentSymbolSupport": true},
                    "diagnostic": {"dynamicRegistration": true},
                    "publishDiagnostics": {"versionSupport": true},
                },
                "experimental": {"serverStatusNotification": true},
            },
        });
        let answer = connection.request("initialize", params).await;
        let mut answer = answer.map_err(|failure| match failure {
            Failure::Refused { message, .. } => {
                End::Mute(format!("it refused initialize: {message}"))
            }
            Failure::Over(end) => end,
        })?;
        let capabilities = answer["capabilities"].take();
        let (edits, saves) = match unknown {
            true => edits(&capabilities["textDocumentSync"]),
            false => (Edits::Whole, None),
        };
        let link = Link {
            connection: connection.clone(),
            utf8: capabilities["positionEncoding"] == "utf-8",
            capabilities,
            edits,
            saves,
        };
        self.link.get_or_init(|| link);
        connection.notify("initialized", json!({})).await;
        if unknown && !self.server.settings.is_null() {
            // Some servers do not ask for their settings, but wait for them. rust-analyzer would
            // take them in place of its `initializationOptions`.
            let params = json!({"settings": self.server.settings});
            let method = "workspace/didChangeConfiguration";
            connection.notify(method, params).await;
        }
        self.events.signals.send_modify(|signals| {
            signals.stage = Stage::Up;
            signals.heard = Instant::now();
        });
        Ok(())
    }
}

/// The end of what a server writes to its standard error, which is read all the time.
struct LastWords {
    kept: Arc<Mutex<Vec<u8>>>,
    reading: JoinHandle<()>,
}

impl Drop for LastWords {
    fn drop(&mut self) {
        self.reading.abort();
    }
}

impl LastWords {
    fn of<R: AsyncRead + Send + Unpin + 'static>(mut errors: R) -> Self {
        let kept = Arc::new(Mutex::new(Vec::new()));
        let last = kept.clone();
        let reading = tokio::spawn(async move {
            let mut buffer = vec![0; LAST_WORDS_BYTES];
            while let Ok(read @ 1..) = errors.read(&mut buffer).await {
                let mut last = lock(&last);
                last.extend_from_slice(&buffer[..read]);
                let excess = last.len().saturating_sub(LAST_WORDS_BYTES);
                last.drain(..excess);
            }
        });
        Self { kept, reading }
    }

    /// For a server that has ended: what it wrote last may still be in the pipe, and something it
    /// started may keep that open.
    async fn get(mut self) -> String {
        let _ = tokio::time::timeout(FLUSH, &mut self.reading).await;
        String::from_utf8_lossy(&lock(&self.kept)).into_owned()
    }
}

/// The directory `typescript/lib` that npm installed beside the server: next to its package, or
/// below the directory of its start script, which is where npm has it on Windows. Without one the
/// server is not started: it would run the TypeScript it finds in the workspace.
fn typescript_beside(command: &Command, executor: &Executor) -> Result<PathBuf, ExecError> {
    let program = executor.find_program(command)?;
    // `node cli.mjs`: the server is the script.
    let scripts = command.argv[1..].iter().map(|item| command.cwd.join(item));
    let files = scripts.filter(|file| file.is_file()).chain([program]);
    let mut libraries = files.flat_map(|file| {
        // Only for a link: on Windows the result has a form that not every program reads.
        let target = file.is_symlink().then(|| std::fs::canonicalize(&file).ok());
        let target = target.flatten().unwrap_or_else(|| file.clone());
        let dirs = target.ancestors().chain(file.parent());
        let libraries = dirs.map(|dir| dir.join("node_modules/typescript/lib"));
        libraries.collect::<Vec<_>>()
    });
    let what = "typescript (with lib/tsserver.js, beside typescript-language-server)";
    libraries
        .find(|library| library.join("tsserver.js").is_file())
        .ok_or_else(|| ExecError::NotFound(what.to_owned()))
}

/// A directory only this user can enter, for the temporary files of one server. Servers leave
/// some behind, so it goes with everything in it.
struct Temporary(PathBuf);

impl Temporary {
    fn create() -> std::io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        let builder = {
            let mut builder = builder;
            std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
            builder
        };
        loop {
            let name = format!(
                "reins-lsp-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            let path = std::env::temp_dir().join(name);
            match builder.create(&path) {
                Ok(()) => return Ok(Self(path)),
                // Left by an earlier process with this ID.
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
    }
}

impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::AsyncWriteExt;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn the_last_words_are_waited_for() {
        let (mut server, errors) = tokio::io::duplex(LAST_WORDS_BYTES);
        let words = LastWords::of(errors);
        // Nothing has read this when the server is gone.
        server.write_all(b"a secret").await.unwrap();
        drop(server);
        assert_eq!(words.get().await, "a secret");

        // A process that is left holds the pipe.
        let (mut server, errors) = tokio::io::duplex(LAST_WORDS_BYTES);
        let words = LastWords::of(errors);
        server.write_all(b"a secret").await.unwrap();
        assert_eq!(words.get().await, "a secret");
        tokio::task::yield_now().await;
        assert!(server.write_all(b"more").await.is_err(), "nothing reads on");

        // Nobody asks for them when the server was stopped.
        let (mut server, errors) = tokio::io::duplex(LAST_WORDS_BYTES);
        drop(LastWords::of(errors));
        tokio::task::yield_now().await;
        assert!(server.write_all(b"more").await.is_err(), "nothing reads on");
    }

    #[test]
    fn a_server_says_how_it_takes_edits_and_saves() {
        let object = |change: u64, save: Value| json!({"change": change, "save": save});
        for (says, takes) in [
            (json!(0), (Edits::Reopen, None)),
            (json!(1), (Edits::Whole, Some(false))),
            (json!(2), (Edits::Range, Some(false))),
            (Value::Null, (Edits::Reopen, None)),
            (json!({"openClose": true}), (Edits::Reopen, None)),
            (object(1, Value::Null), (Edits::Whole, None)),
            (object(2, json!(false)), (Edits::Range, None)),
            (object(2, json!(true)), (Edits::Range, Some(false))),
            (object(2, json!({})), (Edits::Range, Some(false))),
            (
                object(0, json!({"includeText": true})),
                (Edits::Reopen, Some(true)),
            ),
        ] {
            assert_eq!(edits(&says), takes, "{says}");
        }
    }
}
