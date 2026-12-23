//! Controlled execution of commands (specification section 10.12).
//!
//! [`Executor::run`] executes an argument vector, never a shell command line, with
//!
//! * a **scrubbed environment**: nothing is inherited except the variables named in
//!   [`ExecConfig::inherit`] (by default the baseline the specification gives workers: `PATH`,
//!   `HOME`, `LANG`, `LC_ALL`, `TZ`, `TMPDIR`), plus literal values from [`ExecConfig::env`] and
//!   the command. Names that look like credentials (`*TOKEN*`, `*SECRET*`, `*PASSWORD*`,
//!   `*_KEY`, ...) are refused in both, so a credential of the host process never reaches a
//!   command;
//! * a working directory the caller confined to a workspace; a program named with a relative
//!   path (`./gradlew`) is found relative to that directory. On Windows `\\` separates too, a
//!   name without an extension is tried with `.exe` then `.com` (never `PATHEXT`'s `.bat`, `.cmd`
//!   or `.js`), and a batch file (`.bat`, `.cmd`) is refused: it runs through `cmd.exe`, a
//!   shell;
//! * no standard input;
//! * a **timeout**, after which the command's whole process group is killed (`SIGKILL`); the
//!   group is also killed when the command exits, so that background children cannot keep
//!   running or hold the output pipes open. A child that leaves the group (`setsid`, Python's
//!   `start_new_session=True`, daemons) is not reached by the group kill. On Linux with a
//!   launcher it is reached all the same at the `none` and `process` levels: the launcher is
//!   a child subreaper and kills every descendant when the command ends, and at the deadline
//!   and on cancellation the executor has every descendant of the launcher killed
//!   ([`crate::launch::end_descendants`]) before it kills the group. On Linux without a
//!   launcher the executor does the same with the descendants of a command that still runs;
//!   such a child can outlive a command that ended by itself or by `SIGTERM`, and so can one
//!   whose own parent has ended. On macOS it can always. At the `sandbox` level the command runs
//!   as PID 1 of its own PID namespace, and every process in it is killed when the command
//!   ends. On Windows the command's tree is in a kill-on-close job object (`reins-sys`), the
//!   launcher's or, without a launcher, one of its own assigned right after it starts;
//! * **output caps**: each of stdout and stderr keeps its first and last bytes up to
//!   [`ExecConfig::max_output_bytes`] and counts the rest, with a truncation marker in between;
//! * **cancellation** through core's [`CancelToken`]: the group is killed and the call returns
//!   `cancelled`.
//!
//! [`Executor::start`] starts a program that stays, such as a server, in the same way (what
//! follows holds for it too), and returns a [`Process`] with pipes to its standard streams. It has
//! no timeout and no output cap: it runs until it exits, is stopped or is dropped, and nothing it
//! started stays then, as far as said above.
//!
//! **The launcher.** With [`ExecConfig::launcher`] (the runtime sets it to its own binary,
//! which calls [`crate::launch::dispatch`]), every command starts through the resident launcher
//! ([`crate::launch`]): it ends, with everything in its group, when this process ends, however
//! it ends; core dumps are disabled; and the command runs under [`ExecConfig::limits`]. Without
//! a launcher a command that outlives a killed host process keeps running, and limits are
//! refused.
//!
//! Isolation levels: `none` and `process` both get everything above (the executor never runs a
//! command with less). `sandbox` (Linux, and only with a launcher) additionally runs the
//! command in new user, network, mount and PID namespaces through `unshare(1)`, with a file
//! system that is read-only except the command's writable directories ([`Command::writable`],
//! by default its working directory) and a private temporary directory, the home directory of
//! this process's user replaced by an empty one, a fresh `/proc`, no capabilities and
//! `no_new_privs` (the steps are in the launcher's `--sandbox-exec`). It has no network (only a
//! loopback interface that is down), and nothing it starts outlives it. Whether `sandbox` works
//! here is detected by performing the whole setup once, with `true` and a scratch directory
//! ([`Executor::available`]); when it does not, a command that requires it fails with
//! `isolation_unavailable` and nothing runs.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use reins_core::call::CancelToken;
use reins_core::error::errors;
use reins_core::tool::IsolationReason;
use reins_protocol::common::IsolationLevel;
use reins_protocol::ErrorObject;
use serde_json::{json, Value};
use tokio::io::AsyncReadExt;
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout};
use tokio::sync::OnceCell;

use crate::error;
use crate::launch::{Launch, Limits, Platform, Sandbox};

pub use crate::launch::SANDBOX_ARGS;

/// The variables inherited by default: the baseline of specification section 9.
#[cfg(not(windows))]
pub const BASELINE: [&str; 6] = UNIX_BASELINE;

/// The variables inherited by default: the baseline of specification section 9, plus what
/// Windows programs need to start at all (`SystemRoot`: without it Winsock fails in the child),
/// to find their temporary and profile directories, and what the toolchains of the built-in
/// checks need: `SystemDrive` (without it rustc does not find Microsoft's linker) and
/// `LOCALAPPDATA` (the build cache of Go).
#[cfg(windows)]
pub const BASELINE: [&str; 13] = WINDOWS_BASELINE;

const UNIX_BASELINE: [&str; 6] = ["PATH", "HOME", "LANG", "LC_ALL", "TZ", "TMPDIR"];

const WINDOWS_BASELINE: [&str; 13] = [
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
    "SystemDrive",
    "LOCALAPPDATA",
];

/// The [`BASELINE`] of Windows (`windows`) or of every other platform, whatever this platform
/// is.
pub const fn baseline_for(windows: bool) -> &'static [&'static str] {
    if windows {
        &WINDOWS_BASELINE
    } else {
        &UNIX_BASELINE
    }
}

/// Whether a variable name looks like it holds a credential. Such variables are never passed to
/// a command.
pub fn looks_like_credential(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    const PARTS: [&str; 11] = [
        "TOKEN",
        "SECRET",
        "PASSWORD",
        "PASSWD",
        "CREDENTIAL",
        "APIKEY",
        "API_KEY",
        "PRIVATE_KEY",
        "ACCESS_KEY",
        "AUTH",
        "COOKIE",
    ];
    PARTS.iter().any(|part| upper.contains(part)) || upper.ends_with("_KEY") || upper == "KEY"
}

/// Settings of an [`Executor`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecConfig {
    /// Variables copied from the parent environment when set there.
    pub inherit: Vec<String>,
    /// Literal variables for every command (never secrets: they may be shown).
    pub env: BTreeMap<String, String>,
    /// Bytes kept per output stream (half from the start, half from the end).
    pub max_output_bytes: usize,
    /// The `unshare` program used for the `sandbox` level.
    pub unshare: PathBuf,
    /// The parent environment to inherit from; `None` is this process's environment. Lets a
    /// host (or a test) state exactly what a command could inherit. The sandbox also takes the
    /// home directory it hides (`HOME`) and the temporary directory it replaces (`TMPDIR`, or
    /// `/tmp`) from it, whatever [`inherit`](ExecConfig::inherit) says.
    pub parent_env: Option<BTreeMap<String, String>>,
    /// The resident launcher ([`crate::launch`]): a program that calls
    /// [`crate::launch::dispatch`] first in `main`, usually this process's own binary. `None` (the
    /// default) starts commands directly: they do not end with this process, cannot have
    /// [`limits`](ExecConfig::limits), and the `sandbox` level is not available.
    pub launcher: Option<PathBuf>,
    /// Resource limits of every command (setting `tools.limits`); they need a launcher, and
    /// [`Executor::with_config`] refuses those this platform cannot enforce.
    pub limits: Limits,
}

impl Default for ExecConfig {
    fn default() -> Self {
        Self {
            inherit: BASELINE.iter().map(|name| (*name).to_owned()).collect(),
            env: BTreeMap::new(),
            max_output_bytes: 8 << 20,
            unshare: PathBuf::from("unshare"),
            parent_env: None,
            launcher: None,
            limits: Limits::default(),
        }
    }
}

/// One command to run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Command {
    /// Program and arguments. The program is looked up on the scrubbed environment's `PATH`
    /// unless it contains a `/` (or on Windows a `\\`).
    pub argv: Vec<String>,
    /// Absolute working directory.
    pub cwd: PathBuf,
    /// Time after which the process group is killed ([`Executor::start`] does not use it).
    pub timeout: Duration,
    /// The isolation the command requires.
    pub isolation: IsolationLevel,
    /// Literal variables for this command (checked like [`ExecConfig::env`]).
    pub env: BTreeMap<String, String>,
    /// The absolute directories the command may write at the `sandbox` level (with what is
    /// below them), usually the workspace root; empty means the working directory. Ignored at
    /// the other levels.
    pub writable: Vec<PathBuf>,
}

impl Command {
    /// A command with the `process` level, a 60 s timeout and no extra variables.
    pub fn new(argv: Vec<String>, cwd: impl Into<PathBuf>) -> Self {
        Self {
            argv,
            cwd: cwd.into(),
            timeout: Duration::from_secs(60),
            isolation: IsolationLevel::Process,
            env: BTreeMap::new(),
            writable: Vec::new(),
        }
    }

    /// The directories the command may write in the sandbox.
    #[must_use]
    pub fn writable(mut self, dirs: Vec<PathBuf>) -> Self {
        self.writable = dirs;
        self
    }

    /// Set the timeout.
    #[must_use]
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Set the isolation level.
    #[must_use]
    pub fn isolation(mut self, isolation: IsolationLevel) -> Self {
        self.isolation = isolation;
        self
    }

    /// Add a literal variable.
    #[must_use]
    pub fn env(mut self, name: &str, value: &str) -> Self {
        self.env.insert(name.to_owned(), value.to_owned());
        self
    }
}

/// Captured output of one stream: the first and the last bytes, and the total count.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Captured {
    /// The first bytes.
    pub head: Vec<u8>,
    /// The last bytes (after `head`, without overlap).
    pub tail: Vec<u8>,
    /// Every byte the stream produced.
    pub total: u64,
}

impl Captured {
    /// Whether bytes were dropped.
    pub fn truncated(&self) -> bool {
        self.total > (self.head.len() + self.tail.len()) as u64
    }

    /// The kept bytes, with a marker where bytes were dropped.
    pub fn bytes(&self) -> Vec<u8> {
        let mut out = self.head.clone();
        if self.truncated() {
            let dropped = self.total - (self.head.len() + self.tail.len()) as u64;
            out.extend_from_slice(format!("\n[... {dropped} bytes truncated ...]\n").as_bytes());
        }
        out.extend_from_slice(&self.tail);
        out
    }

    /// The kept bytes as text (invalid UTF-8 replaced), with the truncation marker.
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes()).into_owned()
    }

    /// At most the last `limit` bytes of the stream as text, starting on a character boundary.
    pub fn tail_text(&self, limit: usize) -> String {
        let bytes = self.bytes();
        let mut start = bytes.len().saturating_sub(limit);
        while start < bytes.len() && (bytes[start] & 0xC0) == 0x80 {
            start += 1;
        }
        String::from_utf8_lossy(&bytes[start..]).into_owned()
    }
}

struct Capture {
    keep: usize,
    head: Vec<u8>,
    tail: std::collections::VecDeque<u8>,
    total: u64,
}

impl Capture {
    fn new(limit: usize) -> Self {
        Self {
            keep: limit / 2,
            head: Vec::new(),
            tail: std::collections::VecDeque::new(),
            total: 0,
        }
    }

    fn push(&mut self, mut bytes: &[u8]) {
        self.total += bytes.len() as u64;
        if self.head.len() < self.keep {
            let take = (self.keep - self.head.len()).min(bytes.len());
            self.head.extend_from_slice(&bytes[..take]);
            bytes = &bytes[take..];
        }
        if self.keep == 0 {
            return;
        }
        self.tail.extend(bytes.iter().copied());
        while self.tail.len() > self.keep {
            self.tail.pop_front();
        }
    }

    fn captured(&self) -> Captured {
        Captured {
            head: self.head.clone(),
            tail: self.tail.iter().copied().collect(),
            total: self.total,
        }
    }
}

/// How a command ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Output {
    /// The exit code, when the command exited.
    pub code: Option<i32>,
    /// The signal that ended it, when one did (Unix).
    pub signal: Option<i32>,
    /// True when the timeout killed it.
    pub timed_out: bool,
    /// Standard output.
    pub stdout: Captured,
    /// Standard error.
    pub stderr: Captured,
    /// Wall time.
    pub duration: Duration,
}

impl Output {
    /// Exit code 0 within the timeout.
    pub fn success(&self) -> bool {
        self.code == Some(0) && !self.timed_out
    }

    /// The members tools report about the process: `exit_code`, `signal`, `timed_out`,
    /// `duration_ms`.
    pub fn status_json(&self) -> Value {
        json!({
            "exit_code": self.code,
            "signal": self.signal,
            "timed_out": self.timed_out,
            "duration_ms": self.duration.as_millis() as u64,
        })
    }
}

/// Why a command did not produce an [`Output`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExecError {
    /// The program does not exist on the command's `PATH`.
    NotFound(String),
    /// The required isolation level is not available here; nothing ran.
    IsolationUnavailable(IsolationLevel),
    /// The call was cancelled; the process group was killed.
    Cancelled,
    /// The command is malformed (empty argv, a refused variable, a bad directory).
    Invalid(String),
    /// Starting or waiting failed.
    Io(String),
}

impl ExecError {
    /// The structured error a tool returns for it.
    pub fn into_error(self) -> ErrorObject {
        match self {
            ExecError::NotFound(program) => error::tool_failed(format!(
                "the program {program:?} was not found on the command's PATH"
            ))
            .with_data("program", program),
            ExecError::IsolationUnavailable(level) => error::unavailable(format!(
                "the isolation level {} is not available on this machine; nothing ran",
                level.as_str()
            ))
            .with_data("isolation", level.as_str())
            .with_data("reason", IsolationReason::Machine.as_str()),
            ExecError::Cancelled => errors::cancelled("the command"),
            ExecError::Invalid(reason) => error::invalid(reason),
            ExecError::Io(message) => errors::internal(message),
        }
    }
}

impl ExecError {
    /// [`into_error`](ExecError::into_error) for the tool `tool`: `isolation_unavailable` names
    /// the tool too (section 4.3: `isolation`, `tool`, `reason` `machine`).
    pub fn into_tool_error(self, tool: &str) -> ErrorObject {
        match self {
            ExecError::IsolationUnavailable(level) => {
                errors::isolation_unavailable(tool, level, IsolationReason::Machine)
            }
            other => other.into_error(),
        }
    }
}

impl std::fmt::Display for ExecError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.clone().into_error().message)
    }
}

/// Runs commands under the rules of the module documentation.
#[derive(Debug)]
pub struct Executor {
    config: ExecConfig,
    /// The answer of the sandbox probe: `Ok` when it works, else why not.
    sandbox: OnceCell<Result<(), String>>,
}

impl Default for Executor {
    fn default() -> Self {
        Self::new()
    }
}

impl Executor {
    /// An executor with [`ExecConfig::default`].
    pub fn new() -> Self {
        Self {
            config: ExecConfig::default(),
            sandbox: OnceCell::new(),
        }
    }

    /// An executor with `config`; `validation_failed` (stage `config`) when a variable name
    /// looks like a credential, when a limit is out of its bounds or cannot be enforced on
    /// this platform (the message names it), or when limits are set without a launcher.
    pub fn with_config(config: ExecConfig) -> Result<Self, ErrorObject> {
        for name in config.inherit.iter().chain(config.env.keys()) {
            check_name(name).map_err(error::config)?;
        }
        config
            .limits
            .check(Platform::current())
            .map_err(|problem| error::config(problem.to_string()))?;
        if !config.limits.is_empty() && config.launcher.is_none() {
            return Err(error::config(
                "resource limits need a launcher (ExecConfig::launcher); without one they \
                 would be ignored",
            ));
        }
        Ok(Self {
            config,
            sandbox: OnceCell::new(),
        })
    }

    /// The settings.
    pub fn config(&self) -> &ExecConfig {
        &self.config
    }

    /// Whether the `sandbox` level works here: the whole sandbox setup is performed once
    /// through the launcher, with `true` and a scratch directory, and the answer is kept.
    /// Always false without a launcher and off Linux.
    pub async fn sandbox_available(&self) -> bool {
        self.sandbox_problem().await.is_none()
    }

    /// Why the `sandbox` level does not work here (the launcher's own line when a step of
    /// the setup failed), or `None` when it does.
    pub async fn sandbox_problem(&self) -> Option<String> {
        self.sandbox
            .get_or_init(|| async { self.probe_sandbox().await })
            .await
            .clone()
            .err()
    }

    /// The isolation levels this executor provides on this machine, for
    /// `EngineBuilder::isolation`.
    pub async fn available(&self) -> Vec<IsolationLevel> {
        levels(self.sandbox_available().await)
    }

    /// The levels at which this executor contains its commands, for `Tool::contained` of the
    /// tools that run them: [`available`](Executor::available) once it is known, `None`
    /// (the engine's machine levels) before the sandbox was probed.
    pub fn contained(&self) -> Option<Vec<IsolationLevel>> {
        if !cfg!(target_os = "linux") || self.config.launcher.is_none() {
            return Some(levels(false));
        }
        self.sandbox.get().map(|probe| levels(probe.is_ok()))
    }

    async fn probe_sandbox(&self) -> Result<(), String> {
        if !cfg!(target_os = "linux") {
            return Err("the sandbox exists on Linux only".to_owned());
        }
        let Some(launcher) = &self.config.launcher else {
            return Err("the sandbox needs a launcher (ExecConfig::launcher)".to_owned());
        };
        let env = self.environment(&BTreeMap::new());
        let truth = find_program("true", &env)
            .map_err(|_| "the program true is not on the PATH of commands".to_owned())?;
        let mut sandbox = self.sandbox_for(Vec::new(), &env)?;
        let scratch = ProbeDir::create(&sandbox.tmp)?;
        sandbox.writable = vec![scratch.path.clone()];
        let launch = Launch::new(self.config.limits).sandbox(sandbox);
        let mut command = tokio::process::Command::new(launcher);
        command
            .args(launch.args())
            .arg(truth)
            .current_dir(&scratch.path)
            .env_clear()
            .envs(&env)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        let child = command
            .spawn()
            .map_err(|problem| format!("cannot start the launcher: {problem}"))?;
        let pid = child.id();
        let outcome = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output()).await;
        #[cfg(unix)]
        kill_pid_group(pid);
        #[cfg(not(unix))]
        let _ = pid;
        match outcome {
            Ok(Ok(output)) if output.status.success() => Ok(()),
            Ok(Ok(output)) => {
                let mut text = String::from_utf8_lossy(&output.stderr).trim().to_owned();
                if text.len() > 1024 {
                    let mut cut = 1024;
                    while !text.is_char_boundary(cut) {
                        cut -= 1;
                    }
                    text.truncate(cut);
                }
                Err(format!(
                    "the sandbox setup failed ({}): {text}",
                    output.status
                ))
            }
            Ok(Err(problem)) => Err(format!("waiting for the sandbox probe failed: {problem}")),
            Err(_) => Err("the sandbox probe did not finish within 10 s".to_owned()),
        }
    }

    /// A variable of the parent environment ([`ExecConfig::parent_env`], else the one of this
    /// process), not of the commands' scrubbed one.
    pub fn parent_var(&self, name: &str) -> Option<OsString> {
        match &self.config.parent_env {
            Some(parent) => parent.get(name).map(OsString::from),
            None => std::env::var_os(name),
        }
    }

    /// The sandbox of a command that may write `writable`: `unshare` found on the commands'
    /// `PATH`, the parent's home directory hidden and its temporary directory replaced.
    fn sandbox_for(
        &self,
        writable: Vec<PathBuf>,
        env: &BTreeMap<OsString, OsString>,
    ) -> Result<Sandbox, String> {
        let unshare = find_program(&self.config.unshare.to_string_lossy(), env).map_err(|_| {
            format!(
                "{} is not on the PATH of commands",
                self.config.unshare.display()
            )
        })?;
        let absolute =
            |value: OsString| Some(PathBuf::from(value)).filter(|path| path.is_absolute());
        Ok(Sandbox {
            unshare,
            writable,
            home: self.parent_var("HOME").and_then(absolute),
            tmp: self
                .parent_var("TMPDIR")
                .and_then(absolute)
                .unwrap_or_else(|| PathBuf::from("/tmp")),
            any_directory: false,
        })
    }

    fn environment(&self, extra: &BTreeMap<String, String>) -> BTreeMap<OsString, OsString> {
        let mut env: BTreeMap<OsString, OsString> = BTreeMap::new();
        for name in &self.config.inherit {
            if let Some(value) = self.parent_var(name) {
                env.insert(OsString::from(name), value);
            }
        }
        for (name, value) in self.config.env.iter().chain(extra.iter()) {
            env.insert(OsString::from(name), OsString::from(value));
        }
        env
    }

    /// The file that is started for `command`: its program, if that has a `/`, relative to its
    /// working directory, else looked up on the `PATH` that it gets (its own, else the one of
    /// [`ExecConfig::env`], else the inherited one). On Windows the rules of [`resolve_windows`]
    /// apply.
    pub fn find_program(&self, command: &Command) -> Result<PathBuf, ExecError> {
        let Some(program) = command.argv.first() else {
            return Err(ExecError::Invalid("the command is empty".to_owned()));
        };
        find_program_from(program, &command.cwd, &self.environment(&command.env))
    }

    /// Check `command` and start it with `stdin` as its standard input and its output piped: the
    /// one way [`run`](Self::run) and [`start`](Self::start) start a program.
    async fn spawn(
        &self,
        command: &Command,
        stdin: Stdio,
        cancel: &CancelToken,
    ) -> Result<Running, ExecError> {
        for name in command.env.keys() {
            check_name(name).map_err(ExecError::Invalid)?;
        }
        if !command.cwd.is_absolute() || !command.cwd.is_dir() {
            return Err(ExecError::Invalid(format!(
                "the working directory {} does not exist",
                command.cwd.display()
            )));
        }
        if let Some(dir) = command.writable.iter().find(|dir| !dir.is_absolute()) {
            return Err(ExecError::Invalid(format!(
                "the writable directory {} is not absolute",
                dir.display()
            )));
        }
        let sandbox = command.isolation == IsolationLevel::Sandbox;
        if sandbox && !self.sandbox_available().await {
            return Err(ExecError::IsolationUnavailable(IsolationLevel::Sandbox));
        }
        if cancel.is_cancelled() {
            return Err(ExecError::Cancelled);
        }
        let resolved = self.find_program(command)?;
        let (program, env) = (&command.argv[0], self.environment(&command.env));
        let mut process = match &self.config.launcher {
            Some(launcher) => {
                let mut launch = Launch::new(self.config.limits);
                if sandbox {
                    let writable = if command.writable.is_empty() {
                        vec![command.cwd.clone()]
                    } else {
                        command.writable.clone()
                    };
                    launch =
                        launch.sandbox(self.sandbox_for(writable, &env).map_err(|_| {
                            ExecError::IsolationUnavailable(IsolationLevel::Sandbox)
                        })?);
                }
                let mut process = tokio::process::Command::new(launcher);
                process.args(launch.args()).arg(&resolved);
                process
            }
            // Without a launcher `sandbox` is never available (checked above).
            None => tokio::process::Command::new(&resolved),
        };
        process
            .args(&command.argv[1..])
            .current_dir(crate::path::for_programs(&command.cwd))
            .env_clear()
            .envs(&env)
            .stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        process.process_group(0);
        let started = Instant::now();
        let child =
            process
                .spawn()
                .map_err(|error| match (&self.config.launcher, error.kind()) {
                    (Some(launcher), _) => ExecError::Io(format!(
                        "cannot start the launcher {}: {error}",
                        launcher.display()
                    )),
                    (None, std::io::ErrorKind::NotFound) => ExecError::NotFound(program.clone()),
                    (None, _) => ExecError::Io(format!("cannot start {program}: {error}")),
                })?;
        Ok(Running {
            pid: child.id(),
            #[cfg(unix)]
            launched: self.config.launcher.is_some(),
            #[cfg(windows)]
            job: match self.config.launcher {
                None => own_job(&child),
                Some(_) => None,
            },
            child,
            started,
            ended: false,
        })
    }

    /// Start a program that stays: a server that is spoken to over its standard streams. It gets
    /// what every command gets (see the module), but its standard streams are pipes and
    /// [`Command::timeout`] is not used: it runs until it exits, is [stopped](Process::stop) or
    /// the [`Process`] is dropped.
    ///
    /// Read its standard output and error, or it blocks when a pipe is full. With a launcher, a
    /// file that was found but cannot be executed is not an error here: it is seen as an exit
    /// with 126 ([`crate::launch`]).
    pub async fn start(&self, command: Command) -> Result<Process, ExecError> {
        match self
            .spawn(&command, Stdio::piped(), &CancelToken::new())
            .await
        {
            Ok(running) => Ok(Process { running }),
            Err(ExecError::NotFound(program)) => {
                let dirs = path_dirs(&self.environment(&command.env));
                let batch = batch_file(&program, &dirs, &is_executable_file, cfg!(windows));
                Err(batch.map_or(ExecError::NotFound(program), ExecError::Invalid))
            }
            Err(error) => Err(error),
        }
    }

    /// Run `command`. Returns its output however it exited (a non-zero code and a timeout are
    /// outputs, not errors).
    pub async fn run(&self, command: Command, cancel: &CancelToken) -> Result<Output, ExecError> {
        let mut running = self.spawn(&command, Stdio::null(), cancel).await?;
        let child = &mut running.child;
        let limit = self.config.max_output_bytes;
        let stdout = Arc::new(Mutex::new(Capture::new(limit)));
        let stderr = Arc::new(Mutex::new(Capture::new(limit)));
        let readers = [
            child
                .stdout
                .take()
                .map(|pipe| tokio::spawn(drain(pipe, stdout.clone()))),
            child
                .stderr
                .take()
                .map(|pipe| tokio::spawn(drain(pipe, stderr.clone()))),
        ];
        enum Ended {
            Exited(ExitStatus),
            TimedOut,
            Cancelled,
            Failed(String),
        }
        let ended = tokio::select! {
            status = child.wait() => match status {
                Ok(status) => Ended::Exited(status),
                Err(error) => Ended::Failed(error.to_string()),
            },
            _ = tokio::time::sleep(command.timeout) => Ended::TimedOut,
            _ = cancel.cancelled() => Ended::Cancelled,
        };
        // Whatever happened, nothing of the command's process group survives it.
        let status = match &ended {
            Ended::Exited(status) => {
                running.end();
                Some(*status)
            }
            _ => {
                running.kill().await;
                running.child.wait().await.ok()
            }
        };
        for reader in readers.into_iter().flatten() {
            // A process outside the group (it called setsid) may still hold a pipe: give the
            // readers a moment, then keep what they have.
            let abort = reader.abort_handle();
            if tokio::time::timeout(Duration::from_secs(2), reader)
                .await
                .is_err()
            {
                abort.abort();
            }
        }
        let duration = running.started.elapsed();
        match ended {
            Ended::Cancelled => return Err(ExecError::Cancelled),
            Ended::Failed(message) => {
                return Err(ExecError::Io(format!(
                    "waiting for {} failed: {message}",
                    command.argv[0]
                )))
            }
            _ => {}
        }
        let timed_out = matches!(ended, Ended::TimedOut);
        let (code, signal) = match status {
            Some(status) => (status.code(), exit_signal(&status)),
            None => (None, None),
        };
        let lock = |capture: &Arc<Mutex<Capture>>| {
            capture
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .captured()
        };
        Ok(Output {
            code: if timed_out { None } else { code },
            signal,
            timed_out,
            stdout: lock(&stdout),
            stderr: lock(&stderr),
            duration,
        })
    }
}

/// A command that was started. Dropped before it [ended](Self::end), because the caller of
/// [`Executor::run`] went away or a [`Process`] was dropped, it ends as at its deadline.
#[derive(Debug)]
struct Running {
    child: Child,
    pid: Option<u32>,
    /// Whether `child` is the launcher.
    #[cfg(unix)]
    launched: bool,
    /// Windows without a launcher: the command's own kill-on-close job, closed when the command
    /// ends, is cancelled or times out. A process it starts before the assignment escapes it; the
    /// launcher has no such window.
    #[cfg(windows)]
    job: Option<reins_sys::job::KillOnCloseJob>,
    started: Instant,
    ended: bool,
}

impl Running {
    /// Stop the program while [`end_descendants`](crate::launch::end_descendants) runs, which leaves
    /// out the process it is given: when there is no launcher, that is the program itself, and it
    /// must not start others because those it waits for end.
    fn halt(&self) {
        #[cfg(target_os = "linux")]
        if !self.launched {
            signal_group(self.pid, rustix::process::Signal::STOP);
        }
    }

    /// End the command while it runs, with everything it started: its descendants first, those
    /// that left the group (`setsid`) included. Killing the group first would hand them to a
    /// process above it.
    async fn kill(&mut self) {
        self.halt();
        if let Some(pid) = self.pid {
            let _ = tokio::task::spawn_blocking(move || crate::launch::end_descendants(pid)).await;
        }
        self.end();
    }

    /// `SIGTERM` to the command's process group. On Linux the launcher is left out: it would end
    /// by the signal at once, not when the program has wound down, and what left the group would
    /// go to a process above it. Elsewhere it does end, and the group with it.
    #[cfg(unix)]
    async fn terminate(&self) {
        match self.pid {
            Some(pid) if self.launched => {
                let terminate = move || crate::launch::terminate_program(pid);
                let _ = tokio::task::spawn_blocking(terminate).await;
            }
            _ => signal_group(self.pid, rustix::process::Signal::TERM),
        }
    }

    /// End the command's process group, or its job on Windows.
    fn end(&mut self) {
        self.ended = true;
        #[cfg(windows)]
        drop(self.job.take());
        kill_group(self.pid, &mut self.child);
    }
}

impl Drop for Running {
    /// On the thread that drops it, which it holds up for some milliseconds: when the runtime
    /// shuts down there is no other.
    fn drop(&mut self) {
        if self.ended {
            return;
        }
        self.halt();
        if let Some(pid) = self.pid {
            crate::launch::end_descendants(pid);
        }
        self.end();
    }
}

/// A program that was started with [`Executor::start`] and stays. Its standard streams are pipes
/// that can be taken out, each once.
///
/// Dropping it ends the program with everything it started (as far as the module says), as at the
/// end of [`stop`](Self::stop) but on the thread that drops it, which it holds up for some
/// milliseconds.
#[derive(Debug)]
pub struct Process {
    running: Running,
}

impl Process {
    /// The process ID, the launcher's when there is one; `None` once [`exited`](Self::exited)
    /// has returned.
    pub fn id(&self) -> Option<u32> {
        self.running.child.id()
    }

    /// The program's standard input. Dropping it closes it, which asks most servers to exit.
    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.running.child.stdin.take()
    }

    /// The program's standard output.
    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.running.child.stdout.take()
    }

    /// The program's standard error.
    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.running.child.stderr.take()
    }

    /// Wait until the program exited by itself, end what it left behind, and return how it exited.
    /// What it wrote before can still be read. Cancel safe, and may be called again.
    pub async fn exited(&mut self) -> std::io::Result<ExitStatus> {
        if !self.running.ended {
            until_exited(&mut self.running.child).await;
            self.running.end();
        }
        self.running.child.wait().await
    }

    /// Stop the program and return when it is gone: close its standard input, wait up to `grace`
    /// for it to exit, send `SIGTERM` to its process group (Unix) and wait up to `grace` again,
    /// then kill it with everything it started. A standard input that was
    /// [taken](Self::take_stdin) is closed by dropping it, before this.
    ///
    /// A `stop` that is given up kills at once what still runs.
    pub async fn stop(mut self, grace: Duration) {
        drop(self.take_stdin());
        if tokio::time::timeout(grace, self.exited()).await.is_ok() {
            return;
        }
        #[cfg(unix)]
        {
            self.running.terminate().await;
            if tokio::time::timeout(grace, self.exited()).await.is_ok() {
                return;
            }
        }
        self.running.kill().await;
        let _ = self.running.child.wait().await;
    }
}

/// Wait until `child` has exited, without reaping it: its process ID, which names its group too,
/// is not given to another process before the group was ended.
async fn until_exited(child: &mut Child) {
    let mut pause = Duration::from_millis(1);
    while !has_exited(child) {
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(Duration::from_millis(50));
    }
}

#[cfg(unix)]
fn has_exited(child: &mut Child) -> bool {
    use rustix::process::{waitid, WaitId, WaitIdOptions};
    let Some(pid) = unix_pid(child.id()) else {
        return true;
    };
    let options = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT | WaitIdOptions::NOHANG;
    !matches!(waitid(WaitId::Pid(pid), options), Ok(None))
}

/// The handle of `child` keeps its process ID reserved. `Child::wait` would close the program's
/// standard input first.
#[cfg(not(unix))]
fn has_exited(child: &mut Child) -> bool {
    !matches!(child.try_wait(), Ok(None))
}

/// The levels of an executor, with `sandbox` when it works.
fn levels(sandbox: bool) -> Vec<IsolationLevel> {
    let mut levels = vec![IsolationLevel::None, IsolationLevel::Process];
    if sandbox {
        levels.push(IsolationLevel::Sandbox);
    }
    levels
}

/// The scratch directory of the sandbox probe, in the temporary directory the sandbox
/// replaces, so that the probe also creates a hidden mount point. It is empty and removed after
/// the probe; a crash in between leaves an empty directory in the temporary directory.
struct ProbeDir {
    path: PathBuf,
}

impl ProbeDir {
    fn create(tmp: &Path) -> Result<Self, String> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = tmp.join(format!("reins-sandbox-probe-{}-{n}", std::process::id()));
        std::fs::create_dir(&path)
            .map_err(|problem| format!("cannot create {}: {problem}", path.display()))?;
        Ok(Self { path })
    }
}

impl Drop for ProbeDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.path);
    }
}

fn check_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.contains('=') || name.contains('\0') {
        return Err(format!("{name:?} is not a valid environment variable name"));
    }
    if looks_like_credential(name) {
        return Err(format!(
            "the variable {name} looks like a credential; credentials are never passed to commands"
        ));
    }
    Ok(())
}

async fn drain<R: tokio::io::AsyncRead + Unpin>(mut pipe: R, capture: Arc<Mutex<Capture>>) {
    let mut buffer = vec![0u8; 16 * 1024];
    loop {
        match pipe.read(&mut buffer).await {
            Ok(0) | Err(_) => return,
            Ok(read) => capture
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(&buffer[..read]),
        }
    }
}

#[cfg(unix)]
fn kill_group(pid: Option<u32>, child: &mut Child) {
    kill_pid_group(pid);
    let _ = child.start_kill();
}

/// `SIGKILL` to the process group `pid` leads (a group kill reaches the launcher and everything
/// in its group, even after the launcher exited).
#[cfg(unix)]
fn kill_pid_group(pid: Option<u32>) {
    signal_group(pid, rustix::process::Signal::KILL);
}

#[cfg(unix)]
fn signal_group(pid: Option<u32>, signal: rustix::process::Signal) {
    if let Some(pid) = unix_pid(pid) {
        let _ = rustix::process::kill_process_group(pid, signal);
    }
}

#[cfg(unix)]
fn unix_pid(pid: Option<u32>) -> Option<rustix::process::Pid> {
    pid.and_then(|pid| i32::try_from(pid).ok())
        .and_then(rustix::process::Pid::from_raw)
}

/// Windows: terminating the launcher closes its job, which ends the command's whole tree;
/// without a launcher the caller closed the command's own job first.
#[cfg(not(unix))]
fn kill_group(_pid: Option<u32>, child: &mut Child) {
    let _ = child.start_kill();
}

/// A kill-on-close job holding `child` (Windows), or `None` when one cannot be made: the
/// command then runs as before job objects, its tree not ended with it.
#[cfg(windows)]
fn own_job(child: &Child) -> Option<reins_sys::job::KillOnCloseJob> {
    let handle = child.raw_handle()?;
    let job = reins_sys::job::KillOnCloseJob::new().ok()?;
    job.assign_raw_handle(handle).ok()?;
    Some(job)
}

#[cfg(unix)]
fn exit_signal(status: &ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    status.signal()
}

#[cfg(not(unix))]
fn exit_signal(_status: &ExitStatus) -> Option<i32> {
    None
}

/// Find `program` the way the command will: a name with a `/` is taken as is, otherwise the
/// directories of `PATH` in `env` are searched for an executable file.
pub(crate) fn find_program(
    program: &str,
    env: &BTreeMap<OsString, OsString>,
) -> Result<PathBuf, ExecError> {
    find_program_from(program, Path::new("/"), env)
}

/// [`find_program`] for a command that runs in `cwd`: a relative name with a `/`
/// (`./gradlew`, `bin/test`) is found relative to `cwd`, as the command's own process would. A
/// relative directory of `PATH` counts from there too, and an empty one is `cwd`. The result is
/// absolute so that exactly the checked file is started. On Windows the rules of
/// [`resolve_windows`] apply.
pub(crate) fn find_program_from(
    program: &str,
    cwd: &Path,
    env: &BTreeMap<OsString, OsString>,
) -> Result<PathBuf, ExecError> {
    let not_found = || ExecError::NotFound(program.to_owned());
    let dirs = path_dirs(env);
    if cfg!(windows) {
        return resolve_windows(program, cwd, &dirs, &|path| is_executable_file(path))?
            .ok_or_else(not_found);
    }
    if program.contains('/') {
        let path = cwd.join(program);
        return is_executable_file(&path)
            .then_some(path)
            .ok_or_else(not_found);
    }
    dirs.iter()
        .map(|dir| cwd.join(dir).join(program))
        .find(|candidate| is_executable_file(candidate))
        .ok_or_else(not_found)
}

/// The directories of `PATH` in `env`.
fn path_dirs(env: &BTreeMap<OsString, OsString>) -> Vec<PathBuf> {
    env.get(&OsString::from("PATH"))
        .map(|path| std::env::split_paths(path).collect())
        .unwrap_or_default()
}

/// What to do about `program`, which was not found, when it is a batch file on `PATH`: on Windows
/// (`windows`) npm installs the program `x` as `x.cmd`. A pure function like [`resolve_windows`].
fn batch_file(
    program: &str,
    path_dirs: &[PathBuf],
    exists: &dyn Fn(&Path) -> bool,
    windows: bool,
) -> Option<String> {
    if !windows || program.contains(['/', '\\']) {
        return None;
    }
    let batch = path_dirs
        .iter()
        .map(|dir| dir.join(format!("{program}.cmd")))
        .find(|candidate| exists(candidate))?;
    Some(format!(
        "{program} is a batch file here ({}), which runs through cmd.exe, a shell; name the \
         program it starts (such as node and its script), or cmd.exe, and the arguments \
         explicitly",
        batch.display()
    ))
}

/// The extensions a Windows program name without one is tried with, in order: what
/// `CreateProcess` starts directly. `PATHEXT`'s other entries (`.bat`, `.cmd`, `.js`, ...) run
/// through an interpreter and are never added.
pub const WINDOWS_EXTENSIONS: [&str; 2] = [".exe", ".com"];

/// The names to try for the Windows program file `name` (the last component of a program):
/// `name` itself when it has an extension, otherwise `name` with each of
/// [`WINDOWS_EXTENSIONS`]. A batch file (`.bat`, `.cmd`, any letter case) is refused: it runs
/// through `cmd.exe`, a shell, and the executor runs argument vectors, never shell lines.
pub fn windows_candidates(name: &str) -> Result<Vec<String>, String> {
    let extension = name
        .rfind('.')
        .filter(|dot| *dot > 0)
        .map(|dot| name[dot..].to_ascii_lowercase());
    match extension.as_deref() {
        Some(".bat" | ".cmd") => Err(format!(
            "{name} is a batch file, which runs through cmd.exe, a shell; name cmd.exe and its \
             arguments explicitly"
        )),
        Some(_) => Ok(vec![name.to_owned()]),
        None => Ok(WINDOWS_EXTENSIONS
            .iter()
            .map(|extension| format!("{name}{extension}"))
            .collect()),
    }
}

/// The files a worker's or an MCP server's program at `path` may be, in order. On Windows a name
/// without an extension is tried with `.exe` first (the directory of Node.js, for one, holds a
/// shell script `npm` too), and any other name with `.exe` after it (`python3.13`); elsewhere
/// the name is taken as it is.
pub fn program_candidates(path: PathBuf, windows: bool) -> Vec<PathBuf> {
    if !windows {
        return vec![path];
    }
    let mut with_exe = path.clone().into_os_string();
    with_exe.push(".exe");
    let with_exe = PathBuf::from(with_exe);
    if path.extension().is_none() {
        vec![with_exe, path]
    } else {
        vec![path, with_exe]
    }
}

/// Whether `program` is an absolute Windows path: `C:\x`, `C:/x`, `\\server\share\x`, or
/// rooted on the current drive (`\x`). A drive-relative `C:x` counts as absolute too: it is
/// never looked up on `PATH`.
fn windows_absolute(program: &str) -> bool {
    let bytes = program.as_bytes();
    program.starts_with(['/', '\\'])
        || (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
}

/// How a Windows command's program is found, as a pure function (`exists` is the only access
/// to the file system), so the rules are tested on every platform:
///
/// * `/` and `\\` both separate; a program with a separator is not looked up on `PATH`: an
///   absolute one is taken as it is, a relative one (`.\gradlew`, `tools\x`) relative to `cwd`;
/// * a bare name is looked up in each directory of `path_dirs` in order;
/// * a name without an extension is tried with `.exe`, then `.com` ([`windows_candidates`]);
/// * a batch file is refused with [`ExecError::Invalid`].
///
/// `Ok(None)` when nothing exists.
pub fn resolve_windows(
    program: &str,
    cwd: &Path,
    path_dirs: &[PathBuf],
    exists: &dyn Fn(&Path) -> bool,
) -> Result<Option<PathBuf>, ExecError> {
    let (dir, name) = match program.rfind(['/', '\\']) {
        Some(at) => (Some(&program[..=at]), &program[at + 1..]),
        None => (None, program),
    };
    let names = windows_candidates(name).map_err(ExecError::Invalid)?;
    if name.is_empty() {
        return Ok(None);
    }
    let bases: Vec<PathBuf> = match dir {
        Some(dir) if windows_absolute(program) => vec![PathBuf::from(dir)],
        Some(dir) => {
            let mut base = cwd.to_path_buf();
            for part in dir
                .split(['/', '\\'])
                .filter(|part| !part.is_empty() && *part != ".")
            {
                base.push(part);
            }
            vec![base]
        }
        None => path_dirs.to_vec(),
    };
    Ok(bases
        .iter()
        .flat_map(|base| names.iter().map(move |name| base.join(name)))
        .find(|candidate| exists(candidate)))
}

fn is_executable_file(path: &Path) -> bool {
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && (crate::fsutil::is_executable(&meta) || !cfg!(unix)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_names() {
        for name in [
            "GITHUB_TOKEN",
            "ANTHROPIC_API_KEY",
            "AWS_SECRET_ACCESS_KEY",
            "DB_PASSWORD",
            "SSH_AUTH_SOCK",
            "NPM_TOKEN",
            "KEY",
        ] {
            assert!(looks_like_credential(name), "{name}");
        }
        for name in BASELINE {
            assert!(!looks_like_credential(name), "{name}");
        }
        let refused = Executor::with_config(ExecConfig {
            inherit: vec!["PATH".into(), "OPENAI_API_KEY".into()],
            ..ExecConfig::default()
        })
        .unwrap_err();
        assert_eq!(refused.code, reins_protocol::ErrorCode::ValidationFailed);
    }

    /// Found on Windows: a worker named by its path without `.exe` was not started.
    #[test]
    fn worker_program_candidates() {
        let candidates = |name: &str, windows| program_candidates(PathBuf::from(name), windows);
        assert_eq!(candidates("bin/x", false), [PathBuf::from("bin/x")]);
        assert_eq!(
            candidates("bin/x", true),
            [PathBuf::from("bin/x.exe"), PathBuf::from("bin/x")]
        );
        assert_eq!(
            candidates("bin/x.exe", true),
            [PathBuf::from("bin/x.exe"), PathBuf::from("bin/x.exe.exe")]
        );
        assert_eq!(
            candidates("python3.13", true),
            [PathBuf::from("python3.13"), PathBuf::from("python3.13.exe")]
        );
    }

    /// WIN-TOOLS: how a Windows command's program is found, run on every platform through the
    /// pure resolver. Revert check: without the batch refusal `.\gradlew.bat` resolves.
    #[test]
    fn windows_program_lookup() {
        let existing: std::collections::BTreeSet<PathBuf> = [
            "/path/b/cargo.exe",
            "/path/b/cargo.com",
            "/path/a/edit.com",
            "/path/a/gradlew.bat",
            "/path/a/node.js",
            "/repo/tools/x.exe",
            "/repo/gradlew.bat",
            "/repo/run.exe",
            "/opt/tool.exe",
            "/path/a/python3.13.exe",
        ]
        .into_iter()
        .map(PathBuf::from)
        .collect();
        let exists = |path: &Path| existing.contains(path);
        let dirs = [PathBuf::from("/path/a"), PathBuf::from("/path/b")];
        let cwd = Path::new("/repo");
        let resolve = |program: &str| resolve_windows(program, cwd, &dirs, &exists);
        // Compared as paths: on Windows itself `join` separates with `\\`.
        let found = |program: &str| resolve(program).unwrap();
        // `.exe` first, then `.com`, along `PATH` in order.
        assert_eq!(found("cargo"), Some("/path/b/cargo.exe".into()));
        assert_eq!(found("edit"), Some("/path/a/edit.com".into()));
        assert_eq!(found("cargo.com"), Some("/path/b/cargo.com".into()));
        // A name with an extension is taken as it is, as Windows does (`.13` is one).
        assert_eq!(found("python3.13"), None);
        assert_eq!(
            found("python3.13.exe"),
            Some("/path/a/python3.13.exe".into())
        );
        // Never `PATHEXT`'s interpreters.
        assert_eq!(found("gradlew"), None);
        assert_eq!(found("node"), None);
        // Separators: `\` and `/`, relative to the working directory, never on `PATH`.
        assert_eq!(found(r"tools\x"), Some("/repo/tools/x.exe".into()));
        assert_eq!(found("tools/x"), Some("/repo/tools/x.exe".into()));
        assert_eq!(found(r".\run"), Some("/repo/run.exe".into()));
        assert_eq!(found(r".\cargo"), None);
        assert_eq!(found("/opt/tool"), Some("/opt/tool.exe".into()));
        assert_eq!(found("missing"), None);
        assert_eq!(found(r"tools\"), None);
        // Batch files run through cmd.exe, a shell: refused, in any letter case.
        for batch in [r".\gradlew.bat", "gradlew.bat", "BUILD.CMD", r"C:\x\y.Bat"] {
            match resolve(batch) {
                Err(ExecError::Invalid(message)) => {
                    assert!(message.contains("batch file"), "{message}");
                    assert!(message.contains("cmd.exe"), "{message}");
                }
                other => panic!("{batch}: {other:?}"),
            }
        }
        assert_eq!(
            windows_candidates("cargo").unwrap(),
            ["cargo.exe", "cargo.com"]
        );
        assert_eq!(
            windows_candidates(".hidden").unwrap(),
            [".hidden.exe", ".hidden.com"]
        );
    }

    /// npm installs a server as `x.cmd` beside a shell script `x`: not found as `x`, and why.
    #[test]
    fn a_program_that_is_a_batch_file_on_windows_says_what_to_do() {
        let dirs = [PathBuf::from("/path/a"), PathBuf::from("/path/npm")];
        let shim = dirs[1].join("some-server.cmd");
        let exists = |path: &Path| path == shim;
        let message = batch_file("some-server", &dirs, &exists, true).unwrap();
        for part in [&*shim.to_string_lossy(), "cmd.exe", "node and its script"] {
            assert!(message.contains(part), "{message}");
        }
        for program in [
            "other",
            "some-server.cmd",
            r".\some-server",
            "/path/npm/some-server",
        ] {
            assert_eq!(batch_file(program, &dirs, &exists, true), None, "{program}");
        }
        assert_eq!(batch_file("some-server", &dirs, &exists, false), None);
    }

    /// WIN-TOOLS: the Windows baseline adds what Windows programs need to start (Winsock fails
    /// without `SystemRoot`) and what the toolchains need (`tests/toolchains.rs` runs them); the
    /// Unix baseline is unchanged.
    #[test]
    fn windows_baseline_has_systemroot() {
        let windows = baseline_for(true);
        for name in [
            "SystemRoot",
            "PATHEXT",
            "TEMP",
            "TMP",
            "USERPROFILE",
            "SystemDrive",
            "LOCALAPPDATA",
            "PATH",
        ] {
            assert!(windows.contains(&name), "{name}");
        }
        assert_eq!(
            baseline_for(false),
            ["PATH", "HOME", "LANG", "LC_ALL", "TZ", "TMPDIR"]
        );
        assert_eq!(BASELINE.as_slice(), baseline_for(cfg!(windows)));
        for name in windows {
            assert!(!looks_like_credential(name), "{name}");
        }
    }

    #[test]
    fn captures_keep_head_and_tail() {
        let mut capture = Capture::new(8);
        capture.push(b"0123");
        capture.push(b"456789abcdef");
        let captured = capture.captured();
        assert_eq!(captured.head, b"0123");
        assert_eq!(captured.tail, b"cdef");
        assert_eq!(captured.total, 16);
        assert!(captured.truncated());
        assert_eq!(captured.text(), "0123\n[... 8 bytes truncated ...]\ncdef");
        let mut small = Capture::new(100);
        small.push(b"hello");
        assert!(!small.captured().truncated());
        assert_eq!(small.captured().text(), "hello");
    }
}
