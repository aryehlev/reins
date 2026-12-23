//! Worker processes (protocol sections 7 and 9): started for the runs whose configuration lists
//! them, spoken to over their standard input and output, restarted when they exit, stopped when
//! their run is no longer active here.
//!
//! * **No shell.** `command` is the argument vector; its first item is looked up on the
//!   runtime's own `PATH` when it contains no path separator.
//! * **Environment.** Nothing is inherited but the baseline the specification lists (`PATH`,
//!   `HOME`, `LANG`, `LC_ALL`, `TZ`, `TMPDIR`, and on Windows `SystemRoot`, `PATHEXT`, `TEMP`,
//!   `TMP`, `USERPROFILE`), where the runtime has them; `env` adds literals and
//!   `{"from": NAME}` copies, which fail the start with `validation_failed` when `NAME` is not
//!   set.
//! * **Handshake.** `hello` first unless `handshake` is false; then the connection has the base
//!   capabilities and the worker serves what the configuration's `provides` says.
//! * **Restarts.** A worker that exits is started again, at most `workers.max_restarts` times
//!   per run. A request in flight when it exited is sent again with the same `id` if it has no
//!   effects or may be repeated (`decide`, model calls, idempotent tools); a call of a tool that
//!   is not idempotent ends with `unknown_outcome` (section 10.3); without a restart left,
//!   requests fail with `internal`.
//! * **Malformed output.** A line that is not well-formed fails every request in flight with
//!   `invalid_message` and ends the connection; the process is killed (section 2.7).
//! * **Process group and launcher.** Every worker is started through the resident launcher
//!   ([`RuntimeOptions::worker_launcher`], which the `reins-runtime` binary sets to itself;
//!   `reins_tools::launch`), in a process group of its own on Unix. The launcher applies the
//!   `workers.limits`, disables core dumps, starts the worker in its group, polls its parent
//!   every 100 ms and kills the whole group when the runtime is gone, however it ended; on
//!   Windows it holds a kill-on-close job object instead. When the runtime kills a worker, and
//!   once a worker has exited, whatever is left of its group (processes it started, such as test
//!   runners) is killed too, so a stopped worker leaves nothing running. Without a launcher (a
//!   runtime embedded in a program that is no launcher) workers are started directly and outlive
//!   a runtime that is killed until they see their input end.
//! * **Sandbox** (Linux, protocol section 10.12): a worker whose tools declare the level
//!   `sandbox`, on a machine that provides it, runs in the sandbox as a whole: no network, its
//!   own PID namespace, a file system that is read-only except the run's workspace directories
//!   and a private temporary directory, the home directory hidden. With a handshake the worker
//!   first starts at the level `process`, answers `hello`, is stopped and is started again in the
//!   sandbox, where it must answer `hello` identically; the level is then remembered for its
//!   argument vector and environment (at most [`SANDBOX_MEMO`] entries, the least recently used
//!   forgotten), so later runs start it in the sandbox at once. What is remembered only saves a
//!   start: when a worker started so fails, it is forgotten and asked again outside, as it may
//!   have changed. Without a handshake its configured `provides` decides at once. The tools of a
//!   worker are contained at the levels it was started at (`Tool::contained`). The failure of a
//!   sandboxed worker's handshake says that it ran in the sandbox and what that hides, because a
//!   program below the home directory is not there.
//! * **The worker's requests** (`artifact` and `put_artifact`, revision 1.4) and the error replies
//!   to lines that are refused: at most [`WORKER_REQUESTS`] of them are served or have a reply not
//!   yet written to the worker at once; the next line is read once one of those replies was
//!   written. A worker that sends requests without reading the replies is no longer read from
//!   (it stalls only itself, its calls run into their deadlines), so it cannot make the runtime
//!   load artifacts or hold replies without bound.
//! * **Standard error** is read whatever it holds and logged with `--log`, lossily as UTF-8, a line
//!   at most [`STDERR_LINE_BYTES`] long (the rest of a longer line is counted, not kept); without
//!   `--log` it goes nowhere.
//!
//! [`RuntimeOptions::worker_launcher`]: crate::RuntimeOptions::worker_launcher

use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use reins_protocol::adapter::{
    PutArtifactParams, WorkerArtifactParams, WorkerHelloRequest, WorkerHelloResult, WorkerProvides,
};
use reins_protocol::capability::{Capability, CapabilitySet, WorkerCapability};
use reins_protocol::codec::{self, Disposition, Frame, LineBuffer, MessageClass, Receiver};
use reins_protocol::common::{IsolationLevel, PeerInfo, ProtocolRange};
use reins_protocol::config::{EnvValue, Worker};
use reins_protocol::envelope::ErrorReply;
use reins_protocol::ident::{EffectId, Name, RunId};
use reins_protocol::schema::Definition;
use reins_protocol::{ErrorCode, ErrorObject};
use reins_tools::launch::{Limits, Sandbox};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStderr, ChildStdout, Command};
use tokio::sync::{oneshot, Mutex, Notify, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;

use crate::log::Log;
use crate::peer::{payload, put_artifact, read_artifact, Outbox, Outcome, Peer};
use crate::remote::{Channel, Request, Resend};
use crate::settings::WorkerSettings;
use crate::tasks::Tasks;

/// The longest line of a worker's standard error that is logged whole.
pub(crate) const STDERR_LINE_BYTES: usize = 8 * 1024;

/// The most requests of one worker connection (`artifact`, `put_artifact`, and lines refused
/// with an error reply) served or with a reply not yet written at once; the next line is read
/// when one of those replies was written (the same number as the host connection's
/// `LARGE_REPLIES`).
pub(crate) const WORKER_REQUESTS: usize = 16;

/// The variables a worker gets from the runtime's environment without asking.
#[cfg(not(windows))]
pub(crate) const BASELINE: &[&str] = &["PATH", "HOME", "LANG", "LC_ALL", "TZ", "TMPDIR"];
/// The variables a worker gets from the runtime's environment without asking.
#[cfg(windows)]
pub(crate) const BASELINE: &[&str] = &[
    "PATH",
    "HOME",
    "LANG",
    "LC_ALL",
    "TZ",
    "TMPDIR",
    "SystemRoot",
    "PATHEXT",
    "TEMP",
    "TMP",
    "USERPROFILE",
];

/// The `runtime` member of `hello`.
pub(crate) fn runtime_info() -> PeerInfo {
    PeerInfo::new("reins", env!("CARGO_PKG_VERSION"))
}

/// What the engine implements, which the runtime offers in every `hello`: every capability of
/// version 1, `children` and `run_info` included (revision 1.4), `children` unless
/// `children.enabled` is false.
pub(crate) fn supported(children: bool) -> CapabilitySet {
    CapabilitySet::all()
        .iter()
        .filter(|capability| children || *capability != Capability::Children)
        .collect()
}

/// How many argument vectors and environments the sandbox memo keeps.
pub const SANDBOX_MEMO: usize = 256;

/// The workers known to declare a `sandbox` tool, by argument vector and environment, the most
/// recently used first, at most [`SANDBOX_MEMO`].
#[derive(Debug, Default)]
pub(crate) struct SandboxMemo {
    entries: std::sync::Mutex<VecDeque<MemoKey>>,
}

/// What identifies a worker for the memo: its program, arguments and environment.
#[derive(Clone, Debug, PartialEq, Eq)]
struct MemoKey {
    program: PathBuf,
    args: Vec<String>,
    env: Vec<(String, OsString)>,
}

impl SandboxMemo {
    fn lock(&self) -> std::sync::MutexGuard<'_, VecDeque<MemoKey>> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Whether `key` is remembered as a sandbox worker; a hit becomes the most recent entry.
    fn sandboxed(&self, key: &MemoKey) -> bool {
        let mut entries = self.lock();
        match entries.iter().position(|entry| entry == key) {
            Some(index) => {
                if let Some(entry) = entries.remove(index) {
                    entries.push_front(entry);
                }
                true
            }
            None => false,
        }
    }

    /// Remember `key` as a sandbox worker (`true`) or forget it (`false`).
    fn set(&self, key: &MemoKey, sandboxed: bool) {
        let mut entries = self.lock();
        entries.retain(|entry| entry != key);
        if sandboxed {
            entries.push_front(key.clone());
            entries.truncate(SANDBOX_MEMO);
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.lock().len()
    }
}

/// How the runtime contains the worker processes it starts.
#[derive(Clone, Debug, Default)]
pub(crate) struct Containment {
    /// The resident launcher (the runtime's own binary); `None` starts workers directly.
    pub launcher: Option<PathBuf>,
    /// `workers.limits`.
    pub limits: Limits,
    /// The sandbox, when this machine provides the level `sandbox` (Linux with the launcher
    /// and `unshare`); its `writable` is empty: a run adds its own directories
    /// ([`sandbox_for`](Self::sandbox_for)).
    pub sandbox: Option<Sandbox>,
    /// The provider of the runs' workspace copies: a sandboxed worker may write the directory
    /// of its own run there, and no other run's.
    pub workspaces: Option<reins_tools::DirWorkspaces>,
    /// The sandbox memo.
    pub memo: Arc<SandboxMemo>,
}

impl Containment {
    /// The sandbox of a worker of `run`, whose local workspace root (if any) is `root`: it may
    /// write the run's directory of workspace copies (created now, as the sandbox binds it before
    /// the run's first workspace exists) and that root. `None` (no sandbox) when the directory
    /// cannot be created.
    pub(crate) fn sandbox_for(&self, run: &RunId, root: Option<&Path>) -> Option<Sandbox> {
        let mut sandbox = self.sandbox.clone()?;
        if let Some(workspaces) = &self.workspaces {
            let dir = workspaces.run_dir(run);
            std::fs::create_dir_all(&dir).ok()?;
            let dir = dir.canonicalize().ok()?;
            sandbox.writable.push(dir);
        }
        if let Some(root) = root.filter(|root| root.is_absolute() && root.is_dir()) {
            let root = root.canonicalize().unwrap_or_else(|_| root.to_owned());
            if root.parent().is_some() && !sandbox.writable.contains(&root) {
                sandbox.writable.push(root);
            }
        }
        Some(sandbox)
    }
}

/// Whether `provides` lists a tool that declares the level `sandbox`.
fn declares_sandbox(provides: &WorkerProvides) -> bool {
    provides
        .tools
        .iter()
        .flatten()
        .any(|spec| spec.isolation == Some(IsolationLevel::Sandbox))
}

/// A worker of a run's configuration, ready to start.
#[derive(Clone, Debug)]
pub(crate) struct Launch {
    /// The run.
    pub run: RunId,
    /// The key in `config.workers`.
    pub name: Name,
    /// The program, resolved on the runtime's `PATH`.
    pub program: PathBuf,
    /// The arguments after the program.
    pub args: Vec<String>,
    /// The complete environment.
    pub env: Vec<(String, OsString)>,
    /// Whether `hello` is sent.
    pub handshake: bool,
    /// `provides` of the configuration (handshake false).
    pub provides: Option<WorkerProvides>,
    /// The resident launcher that starts the worker with its life tied to the runtime's
    /// (`reins_tools::launch`); `None` starts it directly.
    pub launcher: Option<PathBuf>,
    /// The resource limits the launcher applies (`workers.limits`).
    pub limits: Limits,
    /// The sandbox the worker runs in when its tools declare `sandbox`; `None` when this
    /// machine does not provide the level.
    pub sandbox: Option<Sandbox>,
    /// The directory of the run's workspace copies, which that sandbox makes writable.
    pub run_dir: Option<PathBuf>,
    /// The memo of workers that declare a `sandbox` tool.
    pub memo: Option<Arc<SandboxMemo>>,
}

fn config_error(path: String, reason: String) -> ErrorObject {
    reins_core::error::errors::validation_failed_at("config", &path, reason)
}

impl Launch {
    /// Resolve the program and the environment of `worker`. `environment` reads the runtime's
    /// own environment.
    pub(crate) fn prepare(
        run: &RunId,
        name: &Name,
        worker: &Worker,
        environment: &dyn Fn(&str) -> Option<OsString>,
    ) -> Result<Self, ErrorObject> {
        let Some(first) = worker.command.first() else {
            return Err(config_error(
                format!("/config/workers/{name}/command"),
                format!("the worker {name} has an empty command"),
            ));
        };
        let program = find_program(first, environment("PATH")).ok_or_else(|| {
            config_error(
                format!("/config/workers/{name}/command/0"),
                format!("the program {first:?} of the worker {name} is not on the runtime's PATH"),
            )
        })?;
        // Values stay OsStrings: a variable that is set to bytes that are not UTF-8 (a TMPDIR
        // in a Latin-1 directory) is copied as it is, not dropped.
        let mut env: Vec<(String, OsString)> = Vec::new();
        let mut set = |key: &str, value: OsString| {
            env.retain(|(existing, _)| existing != key);
            env.push((key.to_owned(), value));
        };
        for key in BASELINE {
            if let Some(value) = environment(key) {
                set(key, value);
            }
        }
        for (key, value) in worker.env.iter().flatten() {
            let value = match value {
                EnvValue::Literal(value) => OsString::from(value),
                EnvValue::FromEnvironment(from) => environment(from.as_str())
                    .ok_or_else(|| {
                        config_error(
                            format!("/config/workers/{name}/env/{key}"),
                            format!(
                                "the variable {from} that the worker {name} copies into {key} is not set in the runtime's environment"
                            ),
                        )
                    })?,
            };
            set(key.as_str(), value);
        }
        Ok(Self {
            run: run.clone(),
            name: name.clone(),
            program,
            args: worker.command[1..].to_vec(),
            env,
            handshake: worker.handshake(),
            provides: worker.provides.clone(),
            launcher: None,
            limits: Limits::default(),
            sandbox: None,
            run_dir: None,
            memo: None,
        })
    }

    /// Start the worker through the launcher of `containment`, with its limits, and in
    /// `sandbox` when its tools declare that level.
    pub(crate) fn contained(mut self, containment: &Containment, sandbox: Option<Sandbox>) -> Self {
        self.launcher = containment.launcher.clone();
        self.limits = containment.limits;
        self.sandbox = sandbox.filter(|_| self.launcher.is_some());
        let workspaces = containment.workspaces.as_ref();
        self.run_dir = workspaces.map(|workspaces| workspaces.run_dir(&self.run));
        self.memo = Some(containment.memo.clone());
        self
    }

    fn memo_key(&self) -> MemoKey {
        MemoKey {
            program: self.program.clone(),
            args: self.args.clone(),
            env: self.env.clone(),
        }
    }

    fn label(&self) -> String {
        format!("the worker {} of run {}", self.name, self.run)
    }
}

fn find_program(program: &str, path: Option<OsString>) -> Option<PathBuf> {
    let separator = program.contains('/') || (cfg!(windows) && program.contains('\\'));
    let candidates = |path| reins_tools::exec::program_candidates(path, cfg!(windows));
    if separator {
        let path = PathBuf::from(program);
        // One that is not there is reported when it is started.
        let found = candidates(path.clone())
            .into_iter()
            .find(|candidate| is_executable(candidate));
        return Some(found.unwrap_or(path));
    }
    std::env::split_paths(&path?)
        .filter(|dir| !dir.as_os_str().is_empty())
        .flat_map(|dir| candidates(dir.join(program)))
        .find(|candidate| is_executable(candidate))
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
}

/// What a worker serves: from its `hello` reply, or from the configuration.
#[derive(Clone, Debug)]
pub(crate) struct Served {
    /// The negotiated capability set of the connection.
    pub capabilities: CapabilitySet,
    /// The protocol capabilities the runtime listed in its `hello` request: what a
    /// controller's declared capabilities are intersected with (section 3.2).
    pub offered: CapabilitySet,
    /// Whether it may serve policies: the worker capability `policies` was negotiated in its
    /// `hello`, or its configuration entry (`handshake: false`) lists `provides.policies`
    /// (revision 1.4).
    pub policies: bool,
    /// What it provides. The members that need the worker capability `provide` (controller
    /// `capabilities`, model `features`, `context_builders` and `observers`) only when its
    /// `hello` negotiated `provide`; never for a worker without a handshake (section 3.4).
    pub provides: WorkerProvides,
}

impl Served {
    /// The capability set that governs the runs of its controller `name`: the controller's own
    /// when it declared one (section 3.2, revision 1.4), otherwise the connection's.
    pub(crate) fn controller_set(&self, name: &str) -> CapabilitySet {
        let declared = self
            .provides
            .controllers
            .iter()
            .flatten()
            .find(|item| item.name.as_str() == name)
            .and_then(|item| item.capabilities.as_deref());
        CapabilitySet::for_controller(self.capabilities, declared, &self.offered.to_names())
    }

    /// Whether it serves the policy `name`.
    pub(crate) fn serves_policy(&self, name: &str) -> bool {
        self.policies
            && self
                .provides
                .policies
                .iter()
                .flatten()
                .any(|item| item.name.as_str() == name)
    }
}

/// A kill-on-close job object holding `child` alone (Windows, `Supervision::ChildJob`): when
/// the runtime ends, however it ends, the system closes the job and ends the worker. `None`,
/// after a line in the log, when the system refuses (the worker then ends when its input
/// closes).
#[cfg(windows)]
fn child_job(child: &Child, label: &str, log: Log) -> Option<reins_sys::job::KillOnCloseJob> {
    let handle = child.raw_handle()?;
    let job = reins_sys::job::KillOnCloseJob::new()
        .and_then(|job| job.assign_raw_handle(handle).map(|()| job));
    match job {
        Ok(job) => Some(job),
        Err(error) => {
            log.say(format_args!(
                "{label}: cannot put the worker in a kill-on-close job object ({error}); it \
                 ends when its input closes"
            ));
            None
        }
    }
}

/// The directory a sandboxed worker sees as that of its run. The sandbox binds the directory
/// itself, before the run's first workspace is opened. When another process that shares the state
/// directory starts the same run and fails, it removes the directory it finds: the next one of
/// that name is not in the sandbox.
///
/// It is held open. The system takes a directory that is removed out of the sandbox as well, so
/// that nothing else keeps it, and gives its number to the next one.
#[cfg(unix)]
struct Bound(std::fs::File);

#[cfg(unix)]
impl Bound {
    /// The directory of the run of `launch`, made again when somebody removed it since the last
    /// start. `None` when the run has none.
    fn now(launch: &Launch) -> std::io::Result<Option<Self>> {
        let Some(dir) = &launch.run_dir else {
            return Ok(None);
        };
        std::fs::create_dir_all(dir)?;
        std::fs::File::open(dir).map(Self).map(Some)
    }

    /// Whether the run of `launch` has another directory by now.
    fn is_replaced(&self, launch: &Launch) -> bool {
        use std::os::unix::fs::MetadataExt;
        let now = launch.run_dir.as_ref().map(std::fs::metadata);
        match (self.0.metadata(), now) {
            (Ok(bound), Some(Ok(now))) => (bound.dev(), bound.ino()) != (now.dev(), now.ino()),
            _ => false,
        }
    }
}

/// There is no sandbox here.
#[cfg(not(unix))]
struct Bound;

#[cfg(not(unix))]
impl Bound {
    fn now(_launch: &Launch) -> std::io::Result<Option<Self>> {
        Ok(None)
    }

    fn is_replaced(&self, _launch: &Launch) -> bool {
        false
    }
}

/// One process and its connection.
struct Connection {
    /// The directory of the run in its sandbox, when it has one.
    bound: Option<Bound>,
    peer: Arc<Peer>,
    close_input: Arc<Notify>,
    kill: Arc<Notify>,
    reader: JoinHandle<()>,
    writer: JoinHandle<()>,
}

impl Connection {
    /// Start the process: through the launcher when there is one, in the sandbox when
    /// `sandboxed`.
    fn start(launch: &Launch, sandboxed: bool, log: Log) -> Result<Self, String> {
        let bound = match sandboxed {
            false => None,
            true => Bound::now(launch)
                .map_err(|error| format!("the directory of the run cannot be used: {error}"))?,
        };
        let mut command = match &launch.launcher {
            Some(launcher) => {
                // The launcher reports a program it cannot execute only by exiting; refuse
                // one that is plainly not executable here, as a direct start would.
                if !is_executable(&launch.program) {
                    return Err(format!(
                        "{} cannot be started: it is not an executable file",
                        launch.program.display()
                    ));
                }
                let mut how = reins_tools::launch::Launch::new(launch.limits);
                if sandboxed {
                    if let Some(sandbox) = &launch.sandbox {
                        how = how.sandbox(sandbox.clone());
                    }
                }
                let mut command = Command::new(launcher);
                command.args(how.args()).arg(&launch.program);
                command
            }
            None => Command::new(&launch.program),
        };
        command
            .args(&launch.args)
            .env_clear()
            .envs(launch.env.iter().map(|(key, value)| (key, value)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(if log.enabled() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command
            .spawn()
            .map_err(|error| format!("{} cannot be started: {error}", launch.program.display()))?;
        // Windows without the launcher (an embedder that set none): the worker goes in a
        // kill-on-close job of its own, held while it runs, so that it ends with the runtime.
        #[cfg(windows)]
        let job = match launch.launcher {
            Some(_) => None,
            None => child_job(&child, &launch.label(), log),
        };
        let label = launch.label();
        let stdin = child.stdin.take().expect("stdin is piped");
        let stdout = child.stdout.take().expect("stdout is piped");
        let stderr = child
            .stderr
            .take()
            .map(|stderr| tokio::spawn(log_stderr(stderr, label.clone(), log)));
        let (outbox, mut queue) = Outbox::new();
        let peer = Peer::new(label.clone(), outbox.clone(), log);
        let close_input = Arc::new(Notify::new());
        let kill = Arc::new(Notify::new());
        let writer = tokio::spawn({
            let close_input = close_input.clone();
            async move {
                let mut stdin = stdin;
                loop {
                    let outgoing = tokio::select! {
                        outgoing = queue.recv() => outgoing,
                        () = close_input.notified() => None,
                    };
                    let Some(outgoing) = outgoing else { break };
                    if stdin.write_all(outgoing.line.as_bytes()).await.is_err()
                        || stdin.flush().await.is_err()
                    {
                        break;
                    }
                    if let Some(written) = outgoing.written {
                        let _ = written.send(());
                    }
                }
                // Dropping stdin closes the worker's input.
            }
        });
        let reading = read(
            child,
            stdout,
            stderr,
            peer.clone(),
            outbox,
            kill.clone(),
            log,
        );
        #[cfg(windows)]
        let reading = async move {
            let _job = job;
            reading.await
        };
        let reader = tokio::spawn(reading);
        Ok(Self {
            bound,
            peer,
            close_input,
            kill,
            reader,
            writer,
        })
    }

    /// Close the input, give the process `grace` to exit, then kill it.
    async fn stop(mut self, grace: Duration, reason: &str) {
        self.peer.end(ErrorObject::new(ErrorCode::Internal, reason));
        self.close_input.notify_one();
        if tokio::time::timeout(grace, &mut self.reader).await.is_err() {
            self.kill.notify_one();
            let _ = (&mut self.reader).await;
        }
        self.writer.abort();
    }
}

/// A connection nobody holds any more ends its process, which its tasks would keep alive: a call
/// that is dropped while it restarts the worker, for one, drops the connection it waited for.
impl Drop for Connection {
    fn drop(&mut self) {
        self.close_input.notify_one();
        self.kill.notify_one();
    }
}

/// Log a worker's standard error line by line until it ends. Every byte is read, so the worker
/// never blocks on a full pipe; bytes that are not UTF-8 are replaced, and a line longer than
/// [`STDERR_LINE_BYTES`] is cut there.
async fn log_stderr(mut stderr: ChildStderr, label: String, log: Log) {
    let mut chunk = vec![0u8; 16 * 1024];
    let mut line: Vec<u8> = Vec::new();
    let mut cut = 0usize;
    let say = |line: &mut Vec<u8>, cut: &mut usize| {
        let text = String::from_utf8_lossy(line.strip_suffix(b"\r").unwrap_or(line));
        if *cut > 0 {
            log.say(format_args!("[{label}] {text} ... ({cut} more bytes)"));
        } else {
            log.say(format_args!("[{label}] {text}"));
        }
        line.clear();
        *cut = 0;
    };
    loop {
        let count = match stderr.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(count) => count,
        };
        for piece in chunk[..count].split_inclusive(|byte| *byte == b'\n') {
            let (text, complete) = match piece.strip_suffix(b"\n") {
                Some(text) => (text, true),
                None => (piece, false),
            };
            let room = STDERR_LINE_BYTES.saturating_sub(line.len());
            line.extend_from_slice(&text[..text.len().min(room)]);
            cut += text.len().saturating_sub(room);
            if complete {
                say(&mut line, &mut cut);
            }
        }
    }
    if !line.is_empty() || cut > 0 {
        say(&mut line, &mut cut);
    }
}

/// Kill what is left of the worker's process group (Unix), then the worker itself.
///
/// First every descendant of the process the runtime started (the launcher, when there is
/// one): a process the worker started in a session of its own (`setsid`) left the group, and
/// once its parent ended it was reparented to the launcher, a child subreaper, so it is still a
/// descendant while the launcher runs. The group kill ends the launcher too, after which such a
/// process would be out of reach. `end_descendants` reads `/proc` and sleeps between its passes,
/// so it runs off the async threads (Linux; elsewhere it does nothing).
async fn kill_worker(child: &mut Child) {
    if let Some(pid) = child.id() {
        let _ =
            tokio::task::spawn_blocking(move || reins_tools::launch::end_descendants(pid)).await;
    }
    kill_group(child.id());
    let _ = child.kill().await;
}

/// Kill every process of the group `leader` started (the worker runs in a group of its own).
#[cfg(unix)]
fn kill_group(leader: Option<u32>) {
    if let Some(pid) = leader
        .and_then(|pid| i32::try_from(pid).ok())
        .and_then(rustix::process::Pid::from_raw)
    {
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
    }
}

#[cfg(not(unix))]
fn kill_group(_leader: Option<u32>) {}

/// Kills the worker's descendants and its process group, as [`kill_worker`] does, when dropped
/// while armed: if the task that owns the worker is dropped (the runtime is going away), nothing
/// the worker started outlives it. It must be dropped before the worker's [`Child`], which kills
/// the launcher.
struct GroupGuard(Option<u32>);

impl Drop for GroupGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            reins_tools::launch::end_descendants(pid);
        }
        kill_group(self.0.take());
    }
}

/// How long the reader waits, once the worker is gone, for its standard error to be logged.
const STDERR_FLUSH: Duration = Duration::from_millis(500);

/// Read the worker's output until it ends, then wait for the process (or kill it), then for
/// the rest of its standard error.
async fn read(
    mut child: Child,
    stdout: ChildStdout,
    stderr: Option<JoinHandle<()>>,
    peer: Arc<Peer>,
    outbox: Outbox,
    kill: Arc<Notify>,
    log: Log,
) {
    let mut guard = GroupGuard(child.id());
    let requests = Tasks::default();
    supervise(&mut child, stdout, peer, outbox, &requests, kill, log).await;
    guard.0 = None;
    // Nobody is left to take the answers.
    requests.end(tokio::time::Instant::now()).await;
    if let Some(stderr) = stderr {
        let _ = tokio::time::timeout(STDERR_FLUSH, stderr).await;
    }
}

async fn supervise(
    child: &mut Child,
    mut stdout: ChildStdout,
    peer: Arc<Peer>,
    outbox: Outbox,
    requests: &Tasks,
    kill: Arc<Notify>,
    log: Log,
) {
    let mut buffer = LineBuffer::new();
    let mut chunk = vec![0u8; 64 * 1024];
    let mut killed = false;
    // The places of the worker's requests and refused lines ([`WORKER_REQUESTS`]).
    let places = Arc::new(Semaphore::new(WORKER_REQUESTS));
    'reading: loop {
        let read = tokio::select! {
            read = stdout.read(&mut chunk) => read,
            () = kill.notified() => {
                killed = true;
                break 'reading;
            }
        };
        let count = match read {
            Ok(0) | Err(_) => break,
            Ok(count) => count,
        };
        buffer.push(&chunk[..count]);
        while let Some(line) = buffer.next_line() {
            let decoded = match line {
                Ok(line) => codec::decode(&line, Receiver::RuntimeFromWorker),
                Err(error) => Err(codec::Rejection::connection_fault(&error)),
            };
            match decoded {
                Ok(None) => {}
                Ok(Some(frame)) => match frame.class() {
                    MessageClass::Reply | MessageClass::StreamItem => peer.deliver(frame),
                    // Revision 1.4: `artifact` and `put_artifact` (section 7.10).
                    MessageClass::Request => {
                        let Some(place) = place(&places, &kill).await else {
                            killed = true;
                            break 'reading;
                        };
                        artifact_request(&peer, &outbox, requests, frame, place);
                    }
                    MessageClass::Notification => {}
                },
                Err(rejection) => match rejection.disposition {
                    Disposition::ConnectionFault => {
                        log.say(format_args!(
                            "{} wrote a line that is not well-formed ({}); its requests fail and it is stopped",
                            peer.label(),
                            rejection.error.message
                        ));
                        peer.fault(rejection.error);
                        killed = true;
                        break 'reading;
                    }
                    Disposition::Reply(id) => {
                        let Some(place) = place(&places, &kill).await else {
                            killed = true;
                            break 'reading;
                        };
                        requests.spawn(answer(
                            outbox.clone(),
                            codec::encode(&ErrorReply::new(id, rejection.error)).ok(),
                            place,
                        ));
                    }
                    Disposition::FailRequest(id) => peer.fail(id.as_str(), rejection.error),
                    Disposition::Discard => log.say(format_args!(
                        "discarded a notification from {}: {}",
                        peer.label(),
                        rejection.error.message
                    )),
                },
            }
        }
    }
    if !killed && !buffer.into_remainder().is_empty() {
        log.say(format_args!(
            "{} ended its output in the middle of a line",
            peer.label()
        ));
    }
    peer.end(ErrorObject::new(
        ErrorCode::Internal,
        format!("{} exited", peer.label()),
    ));
    if killed {
        kill_worker(child).await;
        return;
    }
    // The group of the worker is still reserved while the exited worker is not reaped: kill what
    // is left of it first, then reap.
    let group = child.id();
    tokio::select! {
        status = exited(child) => {
            kill_group(group);
            if let Ok(status) = child.wait().await {
                log.say(format_args!("{} exited: {status}", peer.label()));
            }
            let _ = status;
        }
        () = kill.notified() => {
            kill_worker(child).await;
        }
    }
}

/// One of the places of [`WORKER_REQUESTS`]; when every place is taken, wait until a reply was
/// written. `None` when the worker is killed meanwhile.
async fn place(places: &Arc<Semaphore>, kill: &Notify) -> Option<OwnedSemaphorePermit> {
    if let Ok(place) = places.clone().try_acquire_owned() {
        return Some(place);
    }
    tokio::select! {
        place = places.clone().acquire_owned() => place.ok(),
        () = kill.notified() => None,
    }
}

/// Queue `line`, the encoded reply to one of the worker's lines (`None` when it could not be
/// encoded), and free its `place` once it was written to the worker, or could not be (the writer
/// is gone).
async fn answer(outbox: Outbox, line: Option<String>, place: OwnedSemaphorePermit) {
    if let Some(written) = line.and_then(|line| outbox.line_acknowledged(line)) {
        let _ = written.await;
    }
    drop(place);
}

/// Answer the worker's request `artifact` or `put_artifact` (section 7.10, revision 1.4) in
/// `place`, which is freed once the reply was written. The handle of the call it names is looked
/// up before the next line is read, so a request the worker sends before the reply to that call
/// always finds it; the store work runs in a task of its own and its reply is written when it is
/// done.
fn artifact_request(
    peer: &Arc<Peer>,
    outbox: &Outbox,
    requests: &Tasks,
    frame: Frame,
    place: OwnedSemaphorePermit,
) {
    let Some(id) = frame.id().cloned() else {
        return;
    };
    let outbox = outbox.clone();
    let work = match start_artifact_request(peer, requests, frame) {
        Ok(work) => work,
        Err(error) => {
            requests.spawn(answer(
                outbox,
                codec::encode(&ErrorReply::new(id, error)).ok(),
                place,
            ));
            return;
        }
    };
    requests.spawn(async move {
        let answered = work.await.unwrap_or_else(|_| {
            Err(ErrorObject::new(
                ErrorCode::Internal,
                "the request did not finish",
            ))
        });
        let line = match answered {
            Ok(result) => codec::encode(&serde_json::json!({"v": 1, "id": id, "result": result})),
            Err(error) => codec::encode(&ErrorReply::new(id, error)),
        };
        answer(outbox, line.ok(), place).await;
    });
}

/// Check the worker's request `artifact` or `put_artifact`, look up the handle of the call it
/// names, and start its store work.
fn start_artifact_request(
    peer: &Arc<Peer>,
    requests: &Tasks,
    frame: Frame,
) -> Result<oneshot::Receiver<Result<Value, ErrorObject>>, ErrorObject> {
    let op = frame.op().unwrap_or_default().to_owned();
    let what = format!("the request `{op}`");
    let definition = if op == "artifact" {
        Definition::WORKER_ARTIFACT_REQUEST
    } else {
        Definition::WORKER_PUT_ARTIFACT_REQUEST
    };
    // Without the capability the request is refused before its params are looked at.
    if !peer.artifacts_allowed() {
        return Err(ErrorObject::unsupported_capability("artifacts", &what));
    }
    frame
        .validate(definition)
        .map_err(|rejection| rejection.error)?;
    let params = frame.into_message()["params"].take();
    if op == "artifact" {
        let params: WorkerArtifactParams = serde_json::from_value(params)
            .map_err(|error| ErrorObject::invalid_message(error.to_string(), None))?;
        let handle = peer.artifact_handle(&params.invoke, &what)?;
        Ok(requests.run(async move { read_artifact(&handle, &params).await }))
    } else {
        let params: PutArtifactParams = serde_json::from_value(params)
            .map_err(|error| ErrorObject::invalid_message(error.to_string(), None))?;
        let handle = peer.artifact_handle(&params.invoke, &what)?;
        Ok(requests
            .run(async move { put_artifact(&handle, &params.invoke, &params.artifact()).await }))
    }
}

/// Wait until the worker has exited, without reaping it (Unix), so that its process group can
/// still be killed by its id.
#[cfg(unix)]
async fn exited(child: &mut Child) -> std::io::Result<()> {
    let Some(pid) = child
        .id()
        .and_then(|pid| i32::try_from(pid).ok())
        .and_then(rustix::process::Pid::from_raw)
    else {
        return Ok(());
    };
    let mut pause = Duration::from_millis(1);
    loop {
        match rustix::process::waitid(
            rustix::process::WaitId::Pid(pid),
            rustix::process::WaitIdOptions::EXITED
                | rustix::process::WaitIdOptions::NOWAIT
                | rustix::process::WaitIdOptions::NOHANG,
        ) {
            Ok(Some(_)) => return Ok(()),
            Ok(None) => {}
            Err(error) => return Err(error.into()),
        }
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(Duration::from_millis(50));
    }
}

#[cfg(not(unix))]
async fn exited(child: &mut Child) -> std::io::Result<()> {
    child.wait().await.map(|_| ())
}

struct State {
    connection: Option<Arc<Connection>>,
    restarts: u32,
    stopped: bool,
}

/// One worker of one run.
pub(crate) struct WorkerHandle {
    launch: Launch,
    settings: WorkerSettings,
    log: Log,
    served: Served,
    /// Whether it runs in the sandbox.
    sandboxed: bool,
    /// Whether the offered capabilities include `children`.
    children: bool,
    state: Mutex<State>,
    /// Set once a `stop` has finished: a later `stop` waits for the first one.
    stopped: tokio::sync::watch::Sender<bool>,
}

impl WorkerHandle {
    /// Start the worker and complete the handshake; a worker whose tools declare `sandbox` ends
    /// up in the sandbox when the launch has one (see the module documentation).
    pub(crate) async fn start(
        launch: Launch,
        settings: WorkerSettings,
        children: bool,
        log: Log,
    ) -> Result<Arc<Self>, String> {
        let grace = Duration::from_millis(settings.stop_ms);
        let key = launch.memo_key();
        let can_sandbox = launch.sandbox.is_some();
        let (connection, served, sandboxed) = if launch.handshake {
            let mut remembered = can_sandbox
                && launch
                    .memo
                    .as_ref()
                    .is_some_and(|memo| memo.sandboxed(&key));
            let mut connection = Connection::start(&launch, remembered, log)?;
            let mut answered = hello(&connection, &launch, &settings, children).await;
            if let (true, Err(reason)) = (remembered, &answered) {
                // The worker may have changed since: ask it as if nothing were remembered.
                connection.stop(grace, reason).await;
                if let Some(memo) = &launch.memo {
                    memo.set(&key, false);
                }
                log.say(format_args!(
                    "{}; it is started again outside the sandbox",
                    in_sandbox(reason)
                ));
                remembered = false;
                connection = Connection::start(&launch, false, log)?;
                answered = hello(&connection, &launch, &settings, children).await;
            }
            let (served, answer) = match answered {
                Ok(hello) => hello,
                Err(reason) => {
                    connection.stop(grace, &reason).await;
                    return Err(reason);
                }
            };
            let wants = can_sandbox && declares_sandbox(&served.provides);
            if wants == remembered {
                (connection, served, remembered)
            } else {
                // The level changes: stop the worker before it served anything and start it
                // again at the level its tools declare.
                let reason = if wants {
                    "the worker declares a sandbox tool: it is started again in the sandbox"
                } else {
                    "the worker no longer declares a sandbox tool: it is started again without it"
                };
                connection.stop(grace, reason).await;
                if let Some(memo) = &launch.memo {
                    memo.set(&key, wants);
                }
                log.say(format_args!("{}: {reason}", launch.label()));
                let connection = Connection::start(&launch, wants, log)?;
                let (again, second) = match hello(&connection, &launch, &settings, children).await {
                    Ok(hello) => hello,
                    Err(reason) => {
                        connection.stop(grace, &reason).await;
                        if let Some(memo) = &launch.memo {
                            memo.set(&key, false);
                        }
                        return Err(if wants { in_sandbox(&reason) } else { reason });
                    }
                };
                if wants && second != answer {
                    let reason = format!(
                        "{} answered hello differently in the sandbox than outside it",
                        launch.label()
                    );
                    connection.stop(grace, &reason).await;
                    if let Some(memo) = &launch.memo {
                        memo.set(&key, false);
                    }
                    return Err(reason);
                }
                if !wants && can_sandbox && declares_sandbox(&again.provides) {
                    let reason = format!(
                        "{} declares a sandbox tool only when it runs outside the sandbox",
                        launch.label()
                    );
                    connection.stop(grace, &reason).await;
                    return Err(reason);
                }
                (connection, again, wants)
            }
        } else {
            // Without a handshake nothing is negotiated: the members that need `provide` are
            // ignored (section 3.4, revision 1.4).
            let provides = launch
                .provides
                .clone()
                .unwrap_or_default()
                .without_provide();
            let sandboxed = can_sandbox && declares_sandbox(&provides);
            let connection = Connection::start(&launch, sandboxed, log)?;
            let served = Served {
                capabilities: CapabilitySet::base(),
                offered: supported(children),
                // The host capability `worker_policies` governs this entry (crate::ops).
                policies: provides.policies.is_some(),
                provides,
            };
            (connection, served, sandboxed)
        };
        log.say(format_args!(
            "started {} ({}{})",
            launch.label(),
            launch.program.display(),
            if sandboxed { ", in the sandbox" } else { "" }
        ));
        Ok(Arc::new(Self {
            launch,
            settings,
            log,
            served,
            sandboxed,
            children,
            state: Mutex::new(State {
                connection: Some(Arc::new(connection)),
                restarts: 0,
                stopped: false,
            }),
            stopped: tokio::sync::watch::Sender::new(false),
        }))
    }

    /// What the worker serves.
    pub(crate) fn served(&self) -> &Served {
        &self.served
    }

    /// The isolation levels its tools are contained at (`Tool::contained`): `process`, and
    /// `sandbox` when it runs in the sandbox. `None` without a launcher: the runtime then
    /// accepts the levels the machine provides, as in revision 1.3.
    pub(crate) fn contained(&self) -> Option<Vec<IsolationLevel>> {
        self.launch.launcher.as_ref()?;
        let mut levels = vec![IsolationLevel::None, IsolationLevel::Process];
        if self.sandboxed {
            levels.push(IsolationLevel::Sandbox);
        }
        Some(levels)
    }

    /// The live connection, restarting the worker when it exited.
    async fn connection(&self) -> Result<Arc<Connection>, ErrorObject> {
        let mut state = self.state.lock().await;
        if state.stopped {
            return Err(ErrorObject::new(
                ErrorCode::Internal,
                format!("{} was stopped", self.launch.label()),
            ));
        }
        let mut replaced = false;
        if let Some(connection) = &state.connection {
            if !connection.peer.is_gone() {
                let bound = connection.bound.as_ref();
                replaced = bound.is_some_and(|bound| bound.is_replaced(&self.launch));
                if !replaced {
                    return Ok(connection.clone());
                }
            }
        }
        if let Some(old) = state.connection.take() {
            old.kill.notify_one();
        }
        if replaced {
            // Not a failure of the worker: it does not count as a restart.
            self.log.say(format_args!(
                "{}: the directory of its run was replaced; it is started again to see the new one",
                self.launch.label()
            ));
        } else if state.restarts >= self.settings.max_restarts {
            return Err(ErrorObject::new(
                ErrorCode::Internal,
                format!(
                    "{} exited and was already restarted {} time(s); it is not started again",
                    self.launch.label(),
                    state.restarts
                ),
            ));
        } else {
            state.restarts += 1;
            self.log.say(format_args!(
                "restarting {} (restart {} of at most {})",
                self.launch.label(),
                state.restarts,
                self.settings.max_restarts
            ));
        }
        let connection = Connection::start(&self.launch, self.sandboxed, self.log)
            .map_err(|reason| ErrorObject::new(ErrorCode::Internal, reason))?;
        if self.launch.handshake {
            if let Err(reason) =
                hello(&connection, &self.launch, &self.settings, self.children).await
            {
                connection
                    .stop(Duration::from_millis(self.settings.stop_ms), &reason)
                    .await;
                let reason = if self.sandboxed {
                    in_sandbox(&reason)
                } else {
                    reason
                };
                return Err(ErrorObject::new(ErrorCode::Internal, reason));
            }
        }
        let connection = Arc::new(connection);
        state.connection = Some(connection.clone());
        Ok(connection)
    }

    /// Stop the worker: close its input, give it `workers.stop_ms` to exit, then kill it (and
    /// what is left of its process group). Requests in flight end with `internal`. Idempotent: a
    /// second `stop` returns once the first one is done, so a shutdown that stops every worker
    /// also waits for the stops other tasks began.
    pub(crate) async fn stop(&self) {
        let (connection, first) = {
            let mut state = self.state.lock().await;
            let first = !state.stopped;
            state.stopped = true;
            (state.connection.take(), first)
        };
        if !first {
            let mut done = self.stopped.subscribe();
            let patience = Duration::from_millis(self.settings.stop_ms) + Duration::from_secs(1);
            let _ = tokio::time::timeout(patience, done.wait_for(|done| *done)).await;
            return;
        }
        if let Some(connection) = connection {
            let grace = Duration::from_millis(self.settings.stop_ms);
            match Arc::try_unwrap(connection) {
                Ok(connection) => {
                    connection
                        .stop(
                            grace,
                            "the worker was stopped: its run is no longer active here",
                        )
                        .await
                }
                Err(shared) => {
                    // A request is still being sent on it: end the connection the same way.
                    shared.peer.end(ErrorObject::new(
                        ErrorCode::Internal,
                        "the worker was stopped: its run is no longer active here",
                    ));
                    shared.close_input.notify_one();
                    tokio::time::sleep(grace).await;
                    shared.kill.notify_one();
                }
            }
            self.log
                .say(format_args!("stopped {}", self.launch.label()));
        }
        self.stopped.send_replace(true);
    }
}

/// `reason`, why the handshake of a worker in the sandbox failed, with what the sandbox may have
/// to do with it: a program it hides cannot start, which looks like any other exit.
fn in_sandbox(reason: &str) -> String {
    format!(
        "{reason} (it ran in the sandbox, because it declares a sandbox tool: there the home and \
         temporary directories are empty and there is no network, so its program, interpreter and \
         libraries must be elsewhere or in the run's local workspace)"
    )
}

/// Send `hello` and read what the worker serves, with the `result` member of its reply.
async fn hello(
    connection: &Connection,
    launch: &Launch,
    settings: &WorkerSettings,
    children: bool,
) -> Result<(Served, Value), String> {
    let offered = supported(children);
    // The worker capabilities the runtime supports come after the protocol ones.
    let mut names = offered.to_names();
    names.push(WorkerCapability::Policies.name());
    names.push(WorkerCapability::Provide.name());
    names.push(WorkerCapability::Artifacts.name());
    let request = WorkerHelloRequest::new(
        "hello".parse().expect("a valid identifier"),
        ProtocolRange::SUPPORTED,
        runtime_info(),
        names.clone(),
    );
    let message = serde_json::to_value(&request).map_err(|error| error.to_string())?;
    let call = match connection
        .peer
        .request("hello", false, &message, None, None)
    {
        Ok(call) => call,
        Err(Outcome::Failed(error) | Outcome::Gone(error)) => return Err(error.message),
        Err(Outcome::Reply(_)) => unreachable!("a request that was not sent has no reply"),
    };
    let label = launch.label();
    let outcome = tokio::time::timeout(Duration::from_millis(settings.hello_ms), call.outcome())
        .await
        .map_err(|_| {
            format!(
                "{label} did not answer hello within {} ms",
                settings.hello_ms
            )
        })?;
    let reply = match outcome {
        Outcome::Reply(reply) => reply,
        Outcome::Failed(error) | Outcome::Gone(error) => {
            return Err(format!("{label} failed the handshake: {}", error.message))
        }
    };
    let reply = payload(reply, Definition::WORKER_HELLO_REPLY)
        .map_err(|error| format!("{label} refused hello: {} ({})", error.message, error.code))?;
    let answer = reply["result"].clone();
    let result: WorkerHelloResult = serde_json::from_value(answer.clone())
        .map_err(|error| format!("{label} answered hello with an invalid result: {error}"))?;
    if result.protocol < ProtocolRange::SUPPORTED.min
        || result.protocol > ProtocolRange::SUPPORTED.max
    {
        return Err(format!(
            "{label} selected protocol version {}, which was not offered",
            result.protocol
        ));
    }
    let capabilities = CapabilitySet::negotiate(&offered.to_names(), &result.capabilities);
    // The schema refuses the members `provide` permits in a result that does not list it; a
    // worker that lists it gets them (sections 3.2 and 7.2, revision 1.4).
    if WorkerCapability::Artifacts.negotiated(&result.capabilities, &names) {
        connection.peer.allow_artifacts();
    }
    let provides = if WorkerCapability::Provide.negotiated(&result.capabilities, &names) {
        result.provides
    } else {
        result.provides.without_provide()
    };
    Ok((
        Served {
            capabilities,
            offered,
            policies: WorkerCapability::Policies.negotiated(&result.capabilities, &names),
            provides,
        },
        answer,
    ))
}

/// The `id` of attempt `attempt` (from 2) of the `invoke` request whose first attempt had
/// `first`: `first~<attempt>`, the stem cut so that the identifier stays within
/// [`MAX_ID_LENGTH`](reins_protocol::ident::MAX_ID_LENGTH).
fn attempt_id(first: &str, attempt: u32) -> String {
    let suffix = format!("~{attempt}");
    let room = reins_protocol::ident::MAX_ID_LENGTH.saturating_sub(suffix.len());
    let stem: String = first.chars().take(room).collect();
    format!("{stem}{suffix}")
}

#[async_trait]
impl Channel for WorkerHandle {
    fn label(&self) -> String {
        self.launch.label()
    }

    /// A worker connection serves one run: the call ID is the request `id`.
    fn invoke_id(&self, _run: &RunId, call: &str) -> String {
        call.to_owned()
    }

    fn policy_id(&self, effect: &EffectId) -> String {
        format!("{effect}/policy")
    }

    /// A request in flight when the worker exits is sent again to the restarted worker when
    /// [`Resend::Yes`] allows it. A `decide` request is sent again with the same `id`, identical
    /// apart from `deadline_ms` (section 6.5). An `invoke` sent again is a new attempt: it gets an
    /// `id` of its own (section 7.3: "every attempt has its own"). The `deadline_ms` of either
    /// (an `invoke` always has one, a `decide` when the run negotiated `deadline`) is what is left
    /// of the first attempt's, since the engine's deadline covers all attempts and `deadline_ms`
    /// is measured from the moment the request is written.
    async fn call(&self, mut request: Request) -> Result<Value, ErrorObject> {
        let first_id = request.id.clone();
        let deadline_ms = request.message.get("deadline_ms").and_then(Value::as_u64);
        let mut first_written: Option<Instant> = None;
        let mut attempt = 1u32;
        loop {
            let connection = self.connection().await?;
            if attempt > 1 {
                if !request.decide {
                    request.id = attempt_id(&first_id, attempt);
                }
                if let Some(message) = request.message.as_object_mut() {
                    message.insert("id".to_owned(), Value::String(request.id.clone()));
                    if let (Some(deadline_ms), Some(written)) = (deadline_ms, first_written) {
                        let spent =
                            u64::try_from(written.elapsed().as_millis()).unwrap_or(u64::MAX);
                        let left = deadline_ms.saturating_sub(spent).max(1);
                        message.insert("deadline_ms".to_owned(), Value::from(left));
                    }
                }
            }
            let call = match connection.peer.request(
                &request.id,
                request.decide,
                &request.message,
                request.deltas.clone(),
                request.artifacts.clone(),
            ) {
                Ok(call) => call,
                // It exited a moment ago: the next round restarts it.
                Err(Outcome::Gone(_)) => continue,
                Err(Outcome::Failed(error)) => return Err(error),
                Err(Outcome::Reply(_)) => unreachable!("a request that was not sent has no reply"),
            };
            first_written.get_or_insert_with(Instant::now);
            drop(connection);
            match call.outcome().await {
                Outcome::Reply(reply) => return Ok(reply),
                Outcome::Failed(error) => return Err(error),
                Outcome::Gone(error) => match request.resend {
                    Resend::Yes => {
                        attempt = attempt.saturating_add(1);
                        continue;
                    }
                    Resend::Unknown => {
                        return Err(ErrorObject::new(
                            ErrorCode::UnknownOutcome,
                            format!(
                                "{} exited while a call of a tool that is not idempotent was in flight; whether it took effect is unknown",
                                self.launch.label()
                            ),
                        ))
                    }
                    Resend::No => return Err(error),
                },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::json;

    use super::*;

    fn worker(value: serde_json::Value) -> Worker {
        serde_json::from_value(value).unwrap()
    }

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
        let map: BTreeMap<String, String> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        move |key| map.get(key).map(OsString::from)
    }

    /// The `id` of a resent `invoke` is the first one with `~<attempt>`, cut to stay an
    /// identifier.
    #[test]
    fn attempt_ids_are_new_identifiers() {
        assert_eq!(attempt_id("call_7", 2), "call_7~2");
        let long = "c".repeat(reins_protocol::ident::MAX_ID_LENGTH);
        let id = attempt_id(&long, 12);
        assert_eq!(id.len(), reins_protocol::ident::MAX_ID_LENGTH);
        assert!(id.ends_with("c~12"), "{id}");
        assert!(id.parse::<reins_protocol::ident::Id>().is_ok());
    }

    /// Variables that are set to bytes that are not UTF-8 are copied as they are (section 9:
    /// "copied from its own environment where set"), for the baseline and for `{"from"}`.
    #[cfg(unix)]
    #[test]
    fn values_that_are_not_utf8_are_copied_not_dropped() {
        use std::os::unix::ffi::OsStringExt;

        let latin = OsString::from_vec(b"/tmp/caf\xe9dir".to_vec());
        let value = OsString::from_vec(b"caf\xe9".to_vec());
        let environment = {
            let (latin, value) = (latin.clone(), value.clone());
            move |key: &str| match key {
                "TMPDIR" => Some(latin.clone()),
                "LATIN_X" => Some(value.clone()),
                _ => None,
            }
        };
        let launch = Launch::prepare(
            &"run_1".parse().unwrap(),
            &"w".parse().unwrap(),
            &worker(json!({"command": ["./worker"], "env": {"LX": {"from": "LATIN_X"}}})),
            &environment,
        )
        .unwrap();
        let seen: BTreeMap<_, _> = launch.env.iter().cloned().collect();
        assert_eq!(
            seen,
            BTreeMap::from([("TMPDIR".to_owned(), latin), ("LX".to_owned(), value),])
        );
    }

    #[test]
    fn the_environment_is_the_baseline_and_env() {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("tool");
        std::fs::write(&program, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path = dir.path().to_str().unwrap().to_owned();
        let environment = env(&[
            ("PATH", &path),
            ("HOME", "/home/someone"),
            ("SECRET", "s3"),
            ("OTHER", "o"),
        ]);
        let launch = Launch::prepare(
            &"run_1".parse().unwrap(),
            &"w".parse().unwrap(),
            &worker(json!({"command": ["tool", "--flag"], "env": {"TOKEN": {"from": "SECRET"}, "HOME": "/elsewhere", "MODE": "x"}})),
            &environment,
        )
        .unwrap();
        assert_eq!(launch.program, program);
        assert_eq!(launch.args, ["--flag"]);
        let seen: BTreeMap<_, _> = launch.env.iter().cloned().collect();
        assert_eq!(
            seen,
            BTreeMap::from([
                ("PATH".to_owned(), OsString::from(&path)),
                ("HOME".to_owned(), OsString::from("/elsewhere")),
                ("TOKEN".to_owned(), OsString::from("s3")),
                ("MODE".to_owned(), OsString::from("x")),
            ])
        );

        let error = Launch::prepare(
            &"run_1".parse().unwrap(),
            &"w".parse().unwrap(),
            &worker(json!({"command": ["tool"], "env": {"TOKEN": {"from": "MISSING"}}})),
            &environment,
        )
        .unwrap_err();
        assert_eq!(error.code, ErrorCode::ValidationFailed);
        assert_eq!(
            error.data_member("path"),
            Some(&json!("/config/workers/w/env/TOKEN"))
        );
        assert_eq!(error.data_member("stage"), Some(&json!("config")));

        let error = Launch::prepare(
            &"run_1".parse().unwrap(),
            &"w".parse().unwrap(),
            &worker(json!({"command": ["not-a-program-anywhere"]})),
            &environment,
        )
        .unwrap_err();
        assert_eq!(
            error.data_member("path"),
            Some(&json!("/config/workers/w/command/0"))
        );

        // A path is used as it is; the runtime's PATH is not consulted.
        let launch = Launch::prepare(
            &"run_1".parse().unwrap(),
            &"w".parse().unwrap(),
            &worker(
                json!({"command": ["./bin/worker"], "handshake": false, "provides": {"tools": []}}),
            ),
            &env(&[]),
        )
        .unwrap();
        assert_eq!(launch.program, PathBuf::from("./bin/worker"));
        assert!(launch.env.is_empty() && !launch.handshake);
    }

    fn key(n: usize) -> MemoKey {
        MemoKey {
            program: PathBuf::from(format!("/bin/worker-{n}")),
            args: vec![format!("--n={n}")],
            env: Vec::new(),
        }
    }

    #[test]
    fn the_sandbox_memo_keeps_the_most_recent_workers() {
        let memo = SandboxMemo::default();
        for n in 0..SANDBOX_MEMO {
            memo.set(&key(n), true);
        }
        assert_eq!(memo.len(), SANDBOX_MEMO);
        // A hit makes worker 0 the most recent: the next new worker pushes out worker 1.
        assert!(memo.sandboxed(&key(0)));
        memo.set(&key(SANDBOX_MEMO), true);
        assert_eq!(memo.len(), SANDBOX_MEMO);
        assert!(memo.sandboxed(&key(0)) && memo.sandboxed(&key(SANDBOX_MEMO)));
        assert!(!memo.sandboxed(&key(1)));
        // Setting again does not duplicate; forgetting removes.
        memo.set(&key(0), true);
        assert_eq!(memo.len(), SANDBOX_MEMO);
        memo.set(&key(0), false);
        assert!(!memo.sandboxed(&key(0)));
        assert_eq!(memo.len(), SANDBOX_MEMO - 1);
        // Another environment is another worker.
        let mut other = key(2);
        other.env.push(("A".into(), "1".into()));
        assert!(memo.sandboxed(&key(2)) && !memo.sandboxed(&other));
    }
}
