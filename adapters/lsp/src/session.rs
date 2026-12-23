//! One process of a server for one workspace directory: how it starts, how its end is noticed, and
//! how it is stopped. A task of its own does all of it, so nothing here depends on the call that
//! was first to need the server.

use std::path::{Path, PathBuf};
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
use tokio::time::Instant;

use crate::ask::Coverage;
use crate::check::{Check, Run};
use crate::config::{merge, Server};
use crate::connection::{Connection, End, Failure, Opened};
use crate::events::{Events, Stage};
use crate::preset::Projects;
use crate::projects::unused;
use crate::sync::{directory, Synced, MAX_PROJECTS};
use crate::{uri, Log};

/// How much of the end of a server's standard error the log gets.
const LAST_WORDS_BYTES: usize = 8 * 1024;
/// How long the output of a process that is gone is still read. It is all there at once; the bound
/// is for a process outside of the server's group that holds the pipe.
const FLUSH: Duration = Duration::from_millis(500);

/// What is known of a server that has answered `initialize`.
pub(crate) struct Link {
    pub connection: Arc<Connection>,
    /// Whether positions count bytes, not UTF-16 units.
    pub utf8: bool,
    /// Whether it said at once that it answers `textDocument/diagnostic`.
    pub pulls: bool,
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
    /// When the workspace was last looked at while the server has not answered a question yet.
    pub loading: Mutex<Option<SystemTime>>,
    /// Whether it has answered a question.
    pub answered: AtomicBool,
    pub ticks: AtomicU64,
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

type LastWords = Arc<Mutex<Vec<u8>>>;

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
            loading: Mutex::default(),
            answered: AtomicBool::new(false),
            ticks: AtomicU64::new(0),
            stop: CancelToken::new(),
        }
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

    fn over(&self, end: &End) {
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
        let (mut process, opened, last_words) = match started {
            Ok(started) => started,
            Err(end) => return end,
        };
        let Opened {
            connection,
            mut reader,
            mut writer,
        } = opened;
        let life = async {
            let up = tokio::time::timeout(setup.init, self.initialize(&setup, &connection));
            match up.await {
                Ok(Ok(())) => std::future::pending().await,
                Ok(Err(end)) => end,
                Err(_) => {
                    let limit = setup.init.as_millis();
                    End::Start(format!("it did not answer initialize within {limit} ms"))
                }
            }
        };
        let end = tokio::select! {
            end = life => end,
            () = self.stop.cancelled() => End::Stopped,
            end = &mut reader => end.unwrap_or(End::Exited),
            Ok(end @ End::Fault(_)) = &mut writer => end,
            _ = process.exited() => {
                // Its last answers are still in the pipe.
                let _ = tokio::time::timeout(FLUSH, &mut reader).await;
                End::Exited
            }
        };
        let up = self.link.get().is_some();
        let end = match end {
            End::Exited if !up => End::Start("it exited before it answered initialize".to_owned()),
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
            let words = lock(&last_words);
            let words = String::from_utf8_lossy(&words).into_owned();
            let error = end.clone().into_error(&self.server.name).message;
            log(&format!("{error}. The end of its standard error:\n{words}"));
        }
        drop(temporary);
        end
    }

    async fn start(
        &self,
        setup: &Setup,
        temporary: &Temporary,
    ) -> Result<(Process, Opened, LastWords), End> {
        let failed = |error: ErrorObject| End::Start(error.message);
        let directory = directory(&*setup.workspace).map_err(failed)?;
        let looked = SystemTime::now();
        *lock(&self.loading) = Some(looked);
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
        let started = setup.executor.start(command).await;
        let mut process = started.map_err(|error| match error {
            ExecError::NotFound(program) => End::Missing(program),
            other => End::Start(other.to_string()),
        })?;
        let streams = (process.take_stdout(), process.take_stdin());
        let (Some(output), Some(input)) = streams else {
            return Err(End::Start("it has no standard streams".to_owned()));
        };
        let last_words = LastWords::default();
        if let Some(errors) = process.take_stderr() {
            tokio::spawn(keep_end(errors, last_words.clone()));
        }
        let opened = Connection::open(output, input, self.events.clone());
        Ok((process, opened, last_words))
    }

    /// `workspaceFolders`: each project, or the workspace directory when there is none.
    fn folders(&self, synced: &Synced) -> Value {
        let mut dirs: Vec<&str> = match self.server.traits.projects {
            Projects::Cargo | Projects::Go => synced.projects.iter().map(String::as_str).collect(),
            Projects::Root | Projects::TypeScript => Vec::new(),
        };
        dirs.truncate(MAX_PROJECTS);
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

    async fn initialize(&self, setup: &Setup, connection: &Arc<Connection>) -> Result<(), End> {
        let mut options = self.server.options.clone();
        if self.server.traits.projects == Projects::TypeScript {
            if let Some(library) = typescript_beside(&self.server.command, &setup.executor) {
                // Else the server runs the TypeScript it finds in the workspace.
                let mut path = json!({"tsserver": {"path": library}});
                merge(&mut path, &options.unwrap_or(json!({})));
                options = Some(path);
            }
        }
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
                    "synchronization": {},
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
        let answer = answer.map_err(|failure| match failure {
            Failure::Refused { message, .. } => {
                End::Start(format!("it refused initialize: {message}"))
            }
            Failure::Over(end) => end,
        })?;
        let capabilities = &answer["capabilities"];
        let pulls = &capabilities["diagnosticProvider"];
        let link = Link {
            connection: connection.clone(),
            utf8: capabilities["positionEncoding"] == "utf-8",
            pulls: !pulls.is_null() && *pulls != false,
        };
        self.link.get_or_init(|| link);
        connection.notify("initialized", json!({})).await;
        self.events.signals.send_modify(|signals| {
            signals.stage = Stage::Up;
            signals.heard = Instant::now();
        });
        Ok(())
    }
}

/// Read `errors` to its end and keep the last of it.
async fn keep_end<R: AsyncRead + Unpin>(mut errors: R, kept: LastWords) {
    let mut buffer = vec![0; LAST_WORDS_BYTES];
    while let Ok(read @ 1..) = errors.read(&mut buffer).await {
        let mut kept = lock(&kept);
        kept.extend_from_slice(&buffer[..read]);
        let excess = kept.len().saturating_sub(LAST_WORDS_BYTES);
        kept.drain(..excess);
    }
}

/// The directory `typescript/lib` that npm installed beside the server: next to its package, or
/// below the directory of its start script, which is where npm has it on Windows.
fn typescript_beside(command: &[String], executor: &Executor) -> Option<PathBuf> {
    let parent = &executor.config().parent_env;
    let path = match parent {
        Some(variables) => variables.get("PATH").map(std::ffi::OsString::from),
        None => std::env::var_os("PATH"),
    };
    let dirs: Vec<PathBuf> = std::env::split_paths(&path.unwrap_or_default()).collect();
    let named = command.iter().filter(|item| !item.starts_with('-'));
    let files = named.flat_map(|item| dirs.iter().map(move |dir| dir.join(item)));
    files.filter(|file| file.is_file()).find_map(|file| {
        let real = std::fs::canonicalize(&file).ok()?;
        let packages = |dir: &Path| dir.join("node_modules/typescript/lib");
        let beside = real.ancestors().chain(file.parent());
        let mut libraries = beside.map(packages);
        libraries.find(|library| library.join("tsserver.js").is_file())
    })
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
