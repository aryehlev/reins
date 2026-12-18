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
//!   `start_new_session=True`, daemons) is not reached by this at the `none` and `process`
//!   levels and can outlive the command; at the `sandbox` level the command runs as PID 1 of
//!   its own PID namespace, and every process in it is killed when the command ends;
//! * **output caps**: each of stdout and stderr keeps its first and last bytes up to
//!   [`ExecConfig::max_output_bytes`] and counts the rest, with a truncation marker in between;
//! * **cancellation** through core's [`CancelToken`]: the group is killed and the call returns
//!   `cancelled`.
//!
//! Isolation levels: `none` and `process` both get everything above (the executor never runs a
//! command with less). `sandbox` additionally runs the command in new user, network, mount
//! and PID namespaces through `unshare(1)` (Linux): the command has no network (only a
//! loopback interface that is down), its mounts are private and nothing it starts outlives
//! it. Whether `sandbox` works on this machine is detected by actually running `unshare`
//! once ([`Executor::available`]); when it does not,
//! a command that requires it fails with `isolation_unavailable` and nothing runs. The sandbox
//! does not hide the file system: confinement of files is the workspace's (and the tools')
//! business, not the executor's.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use reins_core::call::CancelToken;
use reins_core::error::errors;
use reins_protocol::common::IsolationLevel;
use reins_protocol::ErrorObject;
use serde_json::{json, Value};
use tokio::io::AsyncReadExt;
use tokio::sync::OnceCell;

use crate::error;

/// The variables inherited by default: the baseline of specification section 9.
#[cfg(not(windows))]
pub const BASELINE: [&str; 6] = UNIX_BASELINE;

/// The variables inherited by default: the baseline of specification section 9, plus what
/// Windows programs need to start at all (`SystemRoot`: without it Winsock fails in the child)
/// and to find their temporary and profile directories.
#[cfg(windows)]
pub const BASELINE: [&str; 11] = WINDOWS_BASELINE;

const UNIX_BASELINE: [&str; 6] = ["PATH", "HOME", "LANG", "LC_ALL", "TZ", "TMPDIR"];

const WINDOWS_BASELINE: [&str; 11] = [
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
    /// host (or a test) state exactly what a command could inherit.
    pub parent_env: Option<BTreeMap<String, String>>,
}

impl Default for ExecConfig {
    fn default() -> Self {
        Self {
            inherit: BASELINE.iter().map(|name| (*name).to_owned()).collect(),
            env: BTreeMap::new(),
            max_output_bytes: 8 << 20,
            unshare: PathBuf::from("unshare"),
            parent_env: None,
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
    /// Time after which the process group is killed.
    pub timeout: Duration,
    /// The isolation the command requires.
    pub isolation: IsolationLevel,
    /// Literal variables for this command (checked like [`ExecConfig::env`]).
    pub env: BTreeMap<String, String>,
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
        }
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
            .with_data("isolation", level.as_str()),
            ExecError::Cancelled => errors::cancelled("the command"),
            ExecError::Invalid(reason) => error::invalid(reason),
            ExecError::Io(message) => errors::internal(message),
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
    sandbox: OnceCell<bool>,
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
    /// looks like a credential.
    pub fn with_config(config: ExecConfig) -> Result<Self, ErrorObject> {
        for name in config.inherit.iter().chain(config.env.keys()) {
            check_name(name).map_err(error::config)?;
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

    /// Whether the `sandbox` level works here: `unshare` is run once with new user, network and
    /// mount namespaces, and the answer is kept.
    pub async fn sandbox_available(&self) -> bool {
        *self
            .sandbox
            .get_or_init(|| async { self.probe_sandbox().await })
            .await
    }

    /// The isolation levels this executor provides on this machine, for
    /// `EngineBuilder::isolation`.
    pub async fn available(&self) -> Vec<IsolationLevel> {
        let mut levels = vec![IsolationLevel::None, IsolationLevel::Process];
        if self.sandbox_available().await {
            levels.push(IsolationLevel::Sandbox);
        }
        levels
    }

    async fn probe_sandbox(&self) -> bool {
        if !cfg!(target_os = "linux") {
            return false;
        }
        let env = self.environment(&BTreeMap::new());
        let Ok(unshare) = find_program(&self.config.unshare.to_string_lossy(), &env) else {
            return false;
        };
        let Ok(truth) = find_program("true", &env) else {
            return false;
        };
        let mut command = tokio::process::Command::new(unshare);
        command
            .args(SANDBOX_ARGS)
            .arg("--")
            .arg(truth)
            .env_clear()
            .envs(&env)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let Ok(mut child) = command.spawn() else {
            return false;
        };
        matches!(
            tokio::time::timeout(Duration::from_secs(10), child.wait()).await,
            Ok(Ok(status)) if status.success()
        )
    }

    fn environment(&self, extra: &BTreeMap<String, String>) -> BTreeMap<OsString, OsString> {
        let mut env: BTreeMap<OsString, OsString> = BTreeMap::new();
        for name in &self.config.inherit {
            let value = match &self.config.parent_env {
                Some(parent) => parent.get(name).map(OsString::from),
                None => std::env::var_os(name),
            };
            if let Some(value) = value {
                env.insert(OsString::from(name), value);
            }
        }
        for (name, value) in self.config.env.iter().chain(extra.iter()) {
            env.insert(OsString::from(name), OsString::from(value));
        }
        env
    }

    /// Run `command`. Returns its output however it exited (a non-zero code and a timeout are
    /// outputs, not errors).
    pub async fn run(&self, command: Command, cancel: &CancelToken) -> Result<Output, ExecError> {
        let Some(program) = command.argv.first() else {
            return Err(ExecError::Invalid("the command is empty".to_owned()));
        };
        for name in command.env.keys() {
            check_name(name).map_err(ExecError::Invalid)?;
        }
        if !command.cwd.is_absolute() || !command.cwd.is_dir() {
            return Err(ExecError::Invalid(format!(
                "the working directory {} does not exist",
                command.cwd.display()
            )));
        }
        let sandbox = command.isolation == IsolationLevel::Sandbox;
        if sandbox && !self.sandbox_available().await {
            return Err(ExecError::IsolationUnavailable(IsolationLevel::Sandbox));
        }
        if cancel.is_cancelled() {
            return Err(ExecError::Cancelled);
        }
        let env = self.environment(&command.env);
        let resolved = find_program_from(program, &command.cwd, &env)?;
        let mut process = if sandbox {
            let unshare = find_program(&self.config.unshare.to_string_lossy(), &env)
                .map_err(|_| ExecError::IsolationUnavailable(IsolationLevel::Sandbox))?;
            let mut process = tokio::process::Command::new(unshare);
            process.args(SANDBOX_ARGS).arg("--").arg(&resolved);
            process
        } else {
            tokio::process::Command::new(&resolved)
        };
        process
            .args(&command.argv[1..])
            .current_dir(&command.cwd)
            .env_clear()
            .envs(&env)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        process.process_group(0);
        let started = Instant::now();
        let mut child = process.spawn().map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => ExecError::NotFound(program.clone()),
            _ => ExecError::Io(format!("cannot start {program}: {error}")),
        })?;
        let pid = child.id();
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
            Exited(std::process::ExitStatus),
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
        kill_group(pid, &mut child);
        let status = match &ended {
            Ended::Exited(status) => Some(*status),
            _ => child.wait().await.ok(),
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
        let duration = started.elapsed();
        match ended {
            Ended::Cancelled => return Err(ExecError::Cancelled),
            Ended::Failed(message) => {
                return Err(ExecError::Io(format!(
                    "waiting for {program} failed: {message}"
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

/// New user, network, mount and PID namespaces; the command is PID 1 of its PID namespace, so
/// when it exits (or `unshare` is killed: `--kill-child`) every process it started dies with
/// it, those that left its process group included.
const SANDBOX_ARGS: [&str; 7] = [
    "--user",
    "--map-root-user",
    "--net",
    "--mount",
    "--pid",
    "--fork",
    "--kill-child",
];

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
fn kill_group(pid: Option<u32>, child: &mut tokio::process::Child) {
    if let Some(pid) = pid
        .and_then(|pid| i32::try_from(pid).ok())
        .and_then(rustix::process::Pid::from_raw)
    {
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
    }
    let _ = child.start_kill();
}

#[cfg(not(unix))]
fn kill_group(_pid: Option<u32>, child: &mut tokio::process::Child) {
    let _ = child.start_kill();
}

#[cfg(unix)]
fn exit_signal(status: &std::process::ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    status.signal()
}

#[cfg(not(unix))]
fn exit_signal(_status: &std::process::ExitStatus) -> Option<i32> {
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
/// (`./gradlew`, `bin/test`) is found relative to `cwd`, as the command's own process would,
/// and the result is absolute so that exactly the checked file is started. On Windows the rules
/// of [`resolve_windows`] apply.
pub(crate) fn find_program_from(
    program: &str,
    cwd: &Path,
    env: &BTreeMap<OsString, OsString>,
) -> Result<PathBuf, ExecError> {
    let not_found = || ExecError::NotFound(program.to_owned());
    let dirs: Vec<PathBuf> = env
        .get(&OsString::from("PATH"))
        .map(|path| std::env::split_paths(path).collect())
        .unwrap_or_default();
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
        .map(|dir| dir.join(program))
        .find(|candidate| is_executable_file(candidate))
        .ok_or_else(not_found)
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
        let found = |program: &str| resolve(program).unwrap().map(PathBuf::into_os_string);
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

    /// WIN-TOOLS: the Windows baseline adds what Windows programs need to start (Winsock fails
    /// without `SystemRoot`); the Unix baseline is unchanged.
    #[test]
    fn windows_baseline_has_systemroot() {
        let windows = baseline_for(true);
        for name in [
            "SystemRoot",
            "PATHEXT",
            "TEMP",
            "TMP",
            "USERPROFILE",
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
