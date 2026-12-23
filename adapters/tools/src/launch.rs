//! The resident launcher (specification section 10.12): how the runtime and the [`Executor`]
//! start a process so that it ends with them, runs under resource limits and, at the
//! `sandbox` level, runs in the sandbox.
//!
//! A program becomes a launcher by calling [`dispatch`] first thing in `main`: the runtime
//! binary does, and so do this crate's launcher tests. It is then started as
//!
//! ```text
//! <launcher> --launch <parent pid> [options] -- <program> [arguments]
//! ```
//!
//! with the arguments [`Launch::args`] gives, by a parent whose process ID is `<parent pid>`.
//! On Unix the parent starts it in a process group of its own (`process_group(0)`), so that a
//! kill of that group reaches the launcher and everything it started.
//!
//! **Unix** (Linux, macOS, the BSDs; one code path). The launcher stays resident:
//!
//! * it leads its own process group (it creates one if its parent did not), so that it never
//!   signals its parent's group;
//! * it sets `RLIMIT_CORE` on itself so that neither it nor anything it starts dumps core: 1 on
//!   Linux, 0 elsewhere. On Linux 0 stops only core files; where `core_pattern` pipes crashes to
//!   a handler, the kernel ignores it and treats 1 as the refusal. No core file fits in one byte,
//!   so 1 stops both. An unprivileged launcher that inherits a hard limit of 0 cannot raise it and
//!   keeps 0;
//! * it refuses to start anything when its parent is already gone;
//! * it starts the program in its process group with its own standard input, output and error,
//!   environment and working directory. With [`Limits`], it starts it through an exec stage, a
//!   second instance of the launcher (`--limit-exec`) that sets the limits on itself and then
//!   replaces itself with the program, so the program runs under them from its first
//!   instruction while the resident launcher does not (a memory limit would otherwise bound the
//!   launcher too). With a [`Sandbox`] the exec stage runs inside new namespaces, through
//!   `unshare(1)` and `--sandbox-exec` (the crate's private `sandbox` module);
//! * it asks for its parent process every [`PARENT_POLL`]; when the parent is gone, however it
//!   ended, it kills its whole process group with `SIGKILL`, itself included;
//! * when the program ends, it kills what is left of its group (Linux; on other Unix systems the
//!   caller's kill of the group after the launcher exits does that, as the executor, the
//!   runtime and reins-mcp all do), and ends the way the program ended: the same exit code, or
//!   the same signal raised on itself, so that callers see the program's own status. A signal
//!   the launcher ignores (`SIGPIPE`) becomes exit code 128 plus the signal number.
//!
//! A process that leaves the group (`setsid`) is not reached by the group kills. On Linux the
//! launcher is therefore also a **child subreaper** (`PR_SET_CHILD_SUBREAPER`, set before it
//! starts the program): a descendant whose parent ends is reparented to the launcher instead of
//! to init, and the launcher reaps every such orphan that ends. When the program ends, and
//! before it kills its group because its parent is gone, the launcher kills with `SIGKILL`
//! every process that descends from it, inside its group or not ([`end_descendants`], through
//! `/proc`), and reaps them. The executor calls [`end_descendants`] on the launcher at the
//! deadline and on cancellation, before it kills the group, while the launcher is still there
//! to adopt the orphans. Not reached: the descendants of a launcher that is killed outright (a
//! signal to it or to its group that it does not survive), which are reparented above it, a
//! process that is not a descendant (one started on the command's behalf by a daemon), and one
//! that left the group where `/proc` shows another PID namespace.
//! macOS has no subreaper: there a `setsid` descendant is not reached. In the sandbox it is
//! (the sandbox has its own PID namespace).
//!
//! **Windows**: the launcher creates a kill-on-close job object (`reins-sys`), assigns itself
//! to it and only then starts the program, which is therefore in the job from its first
//! instruction; when the launcher ends, however it ends (terminating it is how the executor
//! and the runtime end the tree), the job's handle closes and Windows ends every process in
//! it. Windows has no `getppid`: the launcher ends with its parent when the parent's own job
//! ends it (the runtime puts itself in a kill-on-close job at start; an embedder calls
//! `reins_sys::job::contain_current_process`). Resource limits and the sandbox are refused.
//!
//! Exit codes of the launcher itself: [`SETUP_FAILED`] (125) when it could not set up (bad
//! arguments, a limit it cannot set, its parent already gone, a sandbox step that failed: one
//! line on standard error says which), 127 when the program does not exist, 126 when it cannot
//! be executed.
//!
//! [`Executor`]: crate::exec::Executor

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

/// The argument that makes a program call [`dispatch`] act as the resident launcher.
pub const LAUNCH: &str = "--launch";

/// The argument of the exec stage that sets resource limits and becomes the program.
pub const LIMIT_EXEC: &str = "--limit-exec";

/// The argument of the exec stage that sets up the sandbox (inside the namespaces `unshare`
/// created), sets the resource limits and becomes the program.
pub const SANDBOX_EXEC: &str = "--sandbox-exec";

/// How often the launcher asks whether its parent is still there (a constant, not a setting:
/// nothing needs to tune it).
pub const PARENT_POLL: Duration = Duration::from_millis(100);

/// The exit code of a launcher that could not set up; nothing of the program ran.
pub const SETUP_FAILED: i32 = 125;

/// Kill with `SIGKILL` every process that descends from the process `pid`, not `pid` itself,
/// and return once none is left, or after a bounded number of passes or some seconds (Linux,
/// through `/proc`; elsewhere, and where `/proc` shows another PID namespace, it does nothing).
///
/// Call it on a running launcher before killing its process group: the descendants that left
/// the group (`setsid`) and whose parent ended were reparented to the launcher, a child
/// subreaper, so they are still its descendants; once the launcher itself is killed they are
/// reparented above it and out of reach. Called on another program that runs, it does not find
/// those whose parent has already ended. Each process is stopped before it is killed. It is
/// opened as a pidfd and checked again before it is signalled, so a reused process ID is never
/// hit. It reads `/proc` and sleeps between passes: call it off the async threads.
pub fn end_descendants(pid: u32) {
    #[cfg(target_os = "linux")]
    if let Some(pid) = i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    {
        unix::end_descendants(pid);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = pid;
}

/// `SIGTERM` to what the launcher `pid` started: to its process group, but on Linux not to the
/// launcher itself, which has no handler for it and would end before the program does. Elsewhere,
/// and where `/proc` shows another PID namespace, it gets the signal and ends at once; on Windows
/// there is no such signal, and nothing happens. It reads `/proc`: call it off the async threads.
pub fn terminate_program(pid: u32) {
    #[cfg(unix)]
    if let Some(group) = i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    {
        #[cfg(target_os = "linux")]
        if unix::own_proc() {
            unix::signal_members(group, rustix::process::Signal::TERM);
            return;
        }
        let _ = rustix::process::kill_process_group(group, rustix::process::Signal::TERM);
    }
    #[cfg(not(unix))]
    let _ = pid;
}

/// The options of `unshare(1)` the sandbox uses: new user, network, mount and PID namespaces;
/// the command is PID 1 of its PID namespace, so when it exits (or `unshare` is killed:
/// `--kill-child`) every process it started dies with it, those that left its process group
/// included.
pub const SANDBOX_ARGS: [&str; 7] = [
    "--user",
    "--map-root-user",
    "--net",
    "--mount",
    "--pid",
    "--fork",
    "--kill-child",
];

/// Resource limits of a launched process (settings `workers.limits` and `tools.limits`). Each
/// member is optional; an absent one leaves the limit the launcher inherited. A limit is set as
/// both the soft and the hard limit, lowered to the inherited hard limit when that is lower.
/// `RLIMIT_CORE` is not a member: core files are always disabled, and crash handlers too unless
/// the launcher inherits a hard limit of 0 (see the module).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Limits {
    /// The address space in MiB (`RLIMIT_AS`). Linux and the BSDs; refused on macOS, which
    /// does not enforce it, and on Windows.
    pub memory_mb: Option<u64>,
    /// CPU time in seconds over the whole life of the process (`RLIMIT_CPU`); the kernel ends
    /// the process when it is used up.
    pub cpu_seconds: Option<u64>,
    /// Open file descriptors (`RLIMIT_NOFILE`).
    pub open_files: Option<u64>,
    /// The largest file the process may write, in MiB (`RLIMIT_FSIZE`).
    pub file_size_mb: Option<u64>,
}

/// A limit that is out of its bounds, unknown, or that the platform cannot enforce. A settings
/// error names [`member`](LimitError::member).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LimitError {
    /// The member, as the settings name it (`memory_mb`, ...).
    pub member: String,
    /// What is wrong with it.
    pub message: String,
}

impl fmt::Display for LimitError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "limits.{}: {}", self.member, self.message)
    }
}

impl std::error::Error for LimitError {}

/// A platform, for the question which [`Limits`] it can enforce. A pure value, so the rules of
/// every platform are tested on every platform.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Platform {
    /// Linux.
    Linux,
    /// macOS: `RLIMIT_AS` is accepted but not enforced, so `memory_mb` is refused.
    MacOs,
    /// Another Unix system (the BSDs).
    OtherUnix,
    /// Windows: job objects through `reins-sys` end process trees, but `win32job` offers no
    /// memory or CPU limits, so every member is refused.
    Windows,
}

impl Platform {
    /// The platform this program was built for.
    pub const fn current() -> Self {
        if cfg!(windows) {
            Platform::Windows
        } else if cfg!(target_os = "linux") {
            Platform::Linux
        } else if cfg!(target_os = "macos") {
            Platform::MacOs
        } else {
            Platform::OtherUnix
        }
    }

    /// A name for messages.
    pub const fn name(self) -> &'static str {
        match self {
            Platform::Linux => "Linux",
            Platform::MacOs => "macOS",
            Platform::OtherUnix => "this Unix system",
            Platform::Windows => "Windows",
        }
    }

    /// Whether this platform enforces the [`Limits`] member `member`.
    pub fn enforces(self, member: &str) -> bool {
        match self {
            Platform::Windows => false,
            Platform::MacOs => member != "memory_mb",
            // OpenBSD has no RLIMIT_AS.
            Platform::OtherUnix => member != "memory_mb" || !cfg!(target_os = "openbsd"),
            Platform::Linux => true,
        }
    }
}

impl Limits {
    /// The members, in the order settings errors are reported.
    pub const MEMBERS: [&'static str; 4] =
        ["memory_mb", "cpu_seconds", "open_files", "file_size_mb"];

    /// The inclusive bounds of `member`, or `None` for an unknown member.
    pub fn bounds(member: &str) -> Option<(u64, u64)> {
        match member {
            "memory_mb" => Some((16, 1_048_576)),
            "cpu_seconds" => Some((1, 2_592_000)),
            "open_files" => Some((16, 1_048_576)),
            "file_size_mb" => Some((1, 1_048_576)),
            _ => None,
        }
    }

    /// No member is set.
    pub fn is_empty(&self) -> bool {
        self.members().next().is_none()
    }

    /// The value of `member`.
    pub fn get(&self, member: &str) -> Option<u64> {
        match member {
            "memory_mb" => self.memory_mb,
            "cpu_seconds" => self.cpu_seconds,
            "open_files" => self.open_files,
            "file_size_mb" => self.file_size_mb,
            _ => None,
        }
    }

    /// Set `member` to `value`, which must be within its [`bounds`](Limits::bounds). For a
    /// settings parser: an unknown member or a value out of bounds is an error naming it.
    pub fn set(&mut self, member: &str, value: u64) -> Result<(), LimitError> {
        let error = |message: String| LimitError {
            member: member.to_owned(),
            message,
        };
        let Some((low, high)) = Limits::bounds(member) else {
            return Err(error(format!(
                "unknown limit; the limits are {}",
                Limits::MEMBERS.join(", ")
            )));
        };
        if !(low..=high).contains(&value) {
            return Err(error(format!("{value} is not within {low} ..= {high}")));
        }
        let slot = match member {
            "memory_mb" => &mut self.memory_mb,
            "cpu_seconds" => &mut self.cpu_seconds,
            "open_files" => &mut self.open_files,
            _ => &mut self.file_size_mb,
        };
        *slot = Some(value);
        Ok(())
    }

    /// The set members, in [`MEMBERS`](Limits::MEMBERS) order.
    pub fn members(&self) -> impl Iterator<Item = (&'static str, u64)> + '_ {
        Limits::MEMBERS
            .into_iter()
            .filter_map(|member| self.get(member).map(|value| (member, value)))
    }

    /// Every set member is within its bounds and enforced on `platform`; otherwise an error
    /// naming the first member that is not. Settings call this at load with
    /// [`Platform::current`], so a limit is refused, never ignored.
    pub fn check(&self, platform: Platform) -> Result<(), LimitError> {
        for (member, value) in self.members() {
            let mut copy = Limits::default();
            copy.set(member, value)?;
            if !platform.enforces(member) {
                return Err(LimitError {
                    member: member.to_owned(),
                    message: format!(
                        "{} cannot enforce this limit; remove it from the settings",
                        platform.name()
                    ),
                });
            }
        }
        Ok(())
    }

    /// The launcher options that carry these limits (`--memory-mb 512`, ...).
    pub fn args(&self) -> Vec<OsString> {
        self.members()
            .flat_map(|(member, value)| {
                [OsString::from(option_of(member)), value.to_string().into()]
            })
            .collect()
    }
}

fn option_of(member: &str) -> String {
    format!("--{}", member.replace('_', "-"))
}

fn member_of(option: &str) -> Option<&'static str> {
    Limits::MEMBERS
        .into_iter()
        .find(|member| option_of(member) == option)
}

/// The sandbox of a launched process (Linux): new namespaces through `unshare`, and a file
/// system that is read-only except `writable`, with `home` and `tmp` replaced by empty private
/// directories (the crate's private `sandbox` module).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sandbox {
    /// The `unshare(1)` program, as an absolute path.
    pub unshare: PathBuf,
    /// The directories the process may write (each with what is below it), usually the
    /// workspace roots. They must be absolute; `/` is refused.
    pub writable: Vec<PathBuf>,
    /// The home directory to hide, usually the parent's `HOME`; `None` (or `/`) hides none.
    pub home: Option<PathBuf>,
    /// The temporary directory replaced by a private one (`TMPDIR`, or `/tmp`).
    pub tmp: PathBuf,
    /// Start in `/` when the sandbox hides the working directory, for a process that only
    /// inherited it (a worker, whose runtime was started in a project below the home directory).
    /// Without it that is an error: a command belongs in its directory.
    pub any_directory: bool,
}

impl Sandbox {
    fn args(&self) -> Vec<OsString> {
        let mut args = Vec::new();
        for path in &self.writable {
            args.push(OsString::from("--write"));
            args.push(path.clone().into_os_string());
        }
        if let Some(home) = &self.home {
            args.push(OsString::from("--home"));
            args.push(home.clone().into_os_string());
        }
        args.push(OsString::from("--tmp"));
        args.push(self.tmp.clone().into_os_string());
        if self.any_directory {
            args.push(OsString::from("--any-directory"));
        }
        args
    }
}

/// How to launch a process: the arguments of the launcher before the program.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Launch {
    /// The process ID of the launcher's parent, the process that starts it.
    pub parent: u32,
    /// The resource limits of the program.
    pub limits: Limits,
    /// The sandbox, or `None` to run the program without one.
    pub sandbox: Option<Sandbox>,
}

impl Launch {
    /// A launch by this process (its ID is the parent's) with `limits` and no sandbox.
    pub fn new(limits: Limits) -> Self {
        Self {
            parent: std::process::id(),
            limits,
            sandbox: None,
        }
    }

    /// Run the program in `sandbox`.
    #[must_use]
    pub fn sandbox(mut self, sandbox: Sandbox) -> Self {
        self.sandbox = Some(sandbox);
        self
    }

    /// The launcher's arguments before the program and its arguments:
    ///
    /// ```text
    /// --launch <parent> [--memory-mb N] ... [--sandbox <unshare> [--write <dir>]... [--home <dir>] --tmp <dir> [--any-directory]] --
    /// ```
    ///
    /// Start `<launcher> <these> <program> <arguments>` with `process_group(0)` on Unix.
    pub fn args(&self) -> Vec<OsString> {
        let mut args = vec![OsString::from(LAUNCH), self.parent.to_string().into()];
        args.extend(self.limits.args());
        if let Some(sandbox) = &self.sandbox {
            args.push(OsString::from("--sandbox"));
            args.push(sandbox.unshare.clone().into_os_string());
            args.extend(sandbox.args());
        }
        args.push(OsString::from("--"));
        args
    }

    /// Read the arguments after [`LAUNCH`]: the launch, the program and its arguments.
    pub fn parse(args: &[OsString]) -> Result<(Launch, OsString, Vec<OsString>), String> {
        let Some((parent, rest)) = args.split_first() else {
            return Err(format!(
                "usage: {LAUNCH} <parent pid> [options] -- <program> [arguments]"
            ));
        };
        let parent = parent
            .to_str()
            .and_then(|text| text.parse::<u32>().ok())
            .filter(|pid| *pid > 0)
            .ok_or_else(|| format!("{parent:?} is not a process ID"))?;
        let parsed = Options::parse(rest, true)?;
        let sandbox = match parsed.unshare {
            Some(unshare) => Some(Sandbox {
                unshare,
                writable: parsed.writable,
                home: parsed.home,
                tmp: parsed
                    .tmp
                    .ok_or_else(|| "--sandbox needs --tmp".to_owned())?,
                any_directory: parsed.any_directory,
            }),
            None if !parsed.describes_a_sandbox() => None,
            None => {
                return Err(
                    "--write, --home, --tmp and --any-directory go with --sandbox".to_owned(),
                )
            }
        };
        Ok((
            Launch {
                parent,
                limits: parsed.limits,
                sandbox,
            },
            parsed.program,
            parsed.args,
        ))
    }
}

/// The options of the launcher and of its exec stages, up to `--`.
#[derive(Debug, Default)]
pub(crate) struct Options {
    pub(crate) limits: Limits,
    pub(crate) unshare: Option<PathBuf>,
    pub(crate) writable: Vec<PathBuf>,
    pub(crate) home: Option<PathBuf>,
    pub(crate) tmp: Option<PathBuf>,
    pub(crate) any_directory: bool,
    pub(crate) program: OsString,
    pub(crate) args: Vec<OsString>,
}

impl Options {
    /// Whether an option that only a sandbox has was given.
    fn describes_a_sandbox(&self) -> bool {
        !self.writable.is_empty() || self.home.is_some() || self.tmp.is_some() || self.any_directory
    }

    pub(crate) fn parse(args: &[OsString], launch: bool) -> Result<Options, String> {
        let mut options = Options::default();
        let mut rest = args.iter();
        loop {
            let Some(option) = rest.next() else {
                return Err("the arguments end before `--` and the program".to_owned());
            };
            if option == "--" {
                break;
            }
            let name = option.to_string_lossy().into_owned();
            let mut value = || {
                rest.next()
                    .cloned()
                    .ok_or_else(|| format!("{name} needs a value"))
            };
            let path = |value: OsString| {
                let path = PathBuf::from(value);
                if path.is_absolute() {
                    Ok(path)
                } else {
                    Err(format!(
                        "{name} needs an absolute path, not {}",
                        path.display()
                    ))
                }
            };
            if let Some(member) = member_of(&name) {
                let value = value()?;
                let number = value
                    .to_str()
                    .and_then(|text| text.parse::<u64>().ok())
                    .ok_or_else(|| format!("{name} needs a number, not {value:?}"))?;
                options
                    .limits
                    .set(member, number)
                    .map_err(|error| error.to_string())?;
                continue;
            }
            match name.as_str() {
                "--sandbox" if launch => options.unshare = Some(path(value()?)?),
                "--write" => {
                    let dir = path(value()?)?;
                    if dir.parent().is_none() {
                        return Err(
                            "the root directory cannot be writable in the sandbox".to_owned()
                        );
                    }
                    options.writable.push(dir);
                }
                "--home" => options.home = Some(path(value()?)?),
                "--tmp" => options.tmp = Some(path(value()?)?),
                "--any-directory" => options.any_directory = true,
                _ => return Err(format!("unknown option {name}")),
            }
        }
        options.program = rest
            .next()
            .cloned()
            .ok_or_else(|| "no program follows `--`".to_owned())?;
        options.args = rest.cloned().collect();
        Ok(options)
    }
}

/// Act as the launcher when this program was started as one: when its first argument is
/// [`LAUNCH`], [`LIMIT_EXEC`] or [`SANDBOX_EXEC`], this never returns (the process becomes the
/// program, or exits like it). Otherwise it returns at once and `main` goes on.
///
/// Call it first in `main`, before anything else runs (no threads, no async runtime, no
/// `PR_SET_DUMPABLE`): the launcher is the same binary started again.
pub fn dispatch() {
    let mut args = std::env::args_os().skip(1);
    let Some(mode) = args.next() else {
        return;
    };
    let rest: Vec<OsString> = args.collect();
    if mode == LAUNCH {
        launch_main(&rest)
    } else if mode == LIMIT_EXEC {
        stage_main(&rest, false)
    } else if mode == SANDBOX_EXEC {
        stage_main(&rest, true)
    }
}

/// One line on standard error, then exit with [`SETUP_FAILED`].
pub(crate) fn fail(message: impl fmt::Display) -> ! {
    eprintln!("reins launcher: {message}");
    std::process::exit(SETUP_FAILED)
}

/// The exit code for a program that could not be started: 127 when it does not exist, 126
/// otherwise (the shells' convention).
fn cannot_start(program: &OsStr, error: &std::io::Error) -> ! {
    eprintln!(
        "reins launcher: cannot start {}: {error}",
        std::path::Path::new(program).display()
    );
    std::process::exit(if error.kind() == std::io::ErrorKind::NotFound {
        127
    } else {
        126
    })
}

#[cfg(unix)]
fn launch_main(args: &[OsString]) -> ! {
    use rustix::process::{getpgrp, getpid, setpgid, Signal};

    let (launch, program, program_args) = Launch::parse(args).unwrap_or_else(|error| fail(error));
    launch
        .limits
        .check(Platform::current())
        .unwrap_or_else(|error| fail(error));
    let me = getpid();
    if getpgrp() != me {
        setpgid(None, None)
            .unwrap_or_else(|error| fail(format!("cannot start a process group: {error}")));
    }
    unix::disable_core_dumps()
        .unwrap_or_else(|error| fail(format!("cannot disable core dumps: {error}")));
    // Orphaned descendants (a `setsid` child whose parent ended) are reparented here, where
    // they are reaped and, when the program ends, killed.
    #[cfg(target_os = "linux")]
    rustix::process::set_child_subreaper(Some(me))
        .unwrap_or_else(|error| fail(format!("cannot become a child subreaper: {error}")));
    if std::os::unix::process::parent_id() != launch.parent {
        fail(format!(
            "its parent process {} has already ended; nothing was started",
            launch.parent
        ));
    }
    let mut command = unix::child_command(&launch, &program, &program_args);
    let program_pid = match command.spawn() {
        Ok(child) => child.id(),
        Err(error) => cannot_start(&program, &error),
    };
    let (sender, receiver) = std::sync::mpsc::channel();
    let waiter = std::thread::Builder::new()
        .name("reins-launcher-wait".to_owned())
        .stack_size(64 * 1024)
        .spawn(move || {
            let _ = sender.send(unix::wait_for(program_pid));
        });
    if let Err(error) = waiter {
        eprintln!("reins launcher: cannot wait for the program: {error}");
        unix::kill_all(me);
    }
    let status = loop {
        match receiver.recv_timeout(PARENT_POLL) {
            Ok(Ok(status)) => break status,
            Ok(Err(error)) => {
                eprintln!("reins launcher: cannot wait for the program: {error}");
                unix::kill_all(me);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if std::os::unix::process::parent_id() != launch.parent {
                    // The parent is gone, however it ended: nothing of the group outlives it.
                    unix::kill_all(me);
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => unix::kill_all(me),
        }
    };
    #[cfg(target_os = "linux")]
    {
        unix::end_leftovers(me);
        unix::end_descendants(me);
        unix::reap();
    }
    if let Some(code) = status.exit_status() {
        std::process::exit(code);
    }
    let raw = status.terminating_signal().unwrap_or(0);
    if let Some(signal) = Signal::from_named_raw(raw) {
        // Rust's own handlers (stack overflow detection) take the first SIGSEGV or SIGBUS and
        // restore the default, hence the repeats.
        for _ in 0..3 {
            let _ = rustix::process::kill_process(getpid(), signal);
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    std::process::exit(128 + raw)
}

#[cfg(unix)]
fn stage_main(args: &[OsString], sandboxed: bool) -> ! {
    use std::os::unix::process::CommandExt;

    let options = Options::parse(args, false).unwrap_or_else(|error| fail(error));
    options
        .limits
        .check(Platform::current())
        .unwrap_or_else(|error| fail(error));
    if sandboxed {
        #[cfg(target_os = "linux")]
        crate::sandbox::enter(&crate::sandbox::Setup {
            writable: options.writable.clone(),
            home: options.home.clone(),
            tmp: options
                .tmp
                .clone()
                .unwrap_or_else(|| fail("--sandbox-exec needs --tmp")),
            any_directory: options.any_directory,
        })
        .unwrap_or_else(|error| fail(format!("cannot set up the sandbox: {error}")));
        #[cfg(not(target_os = "linux"))]
        fail("the sandbox exists on Linux only");
    } else if options.describes_a_sandbox() {
        fail("--write, --home, --tmp and --any-directory go with --sandbox-exec");
    }
    // Everything the exec needs is allocated before the limits are set.
    let mut command = std::process::Command::new(&options.program);
    command.args(&options.args);
    #[cfg(target_os = "linux")]
    if sandboxed {
        // The sockets they name are hidden; a program should not look for them.
        for name in crate::sandbox::SESSION_VARIABLES {
            command.env_remove(name);
        }
    }
    unix::apply(&options.limits).unwrap_or_else(|error| fail(error));
    let error = command.exec();
    cannot_start(&options.program, &error)
}

#[cfg(windows)]
fn launch_main(args: &[OsString]) -> ! {
    let (launch, program, program_args) = Launch::parse(args).unwrap_or_else(|error| fail(error));
    launch
        .limits
        .check(Platform::Windows)
        .unwrap_or_else(|error| fail(error));
    if launch.sandbox.is_some() {
        fail("the sandbox exists on Linux only");
    }
    // The job first: the program starts in it, so nothing it starts can escape it.
    let job = reins_sys::job::KillOnCloseJob::new()
        .unwrap_or_else(|error| fail(format!("cannot create a job object: {error}")));
    job.assign_current()
        .unwrap_or_else(|error| fail(format!("cannot enter the job object: {error}")));
    let status = match std::process::Command::new(&program)
        .args(&program_args)
        .status()
    {
        Ok(status) => status,
        Err(error) => cannot_start(&program, &error),
    };
    // Exiting closes the job's only handle: Windows ends what is left of the tree.
    job.keep_until_exit();
    std::process::exit(status.code().unwrap_or(1))
}

#[cfg(windows)]
fn stage_main(_args: &[OsString], _sandboxed: bool) -> ! {
    fail("the exec stages exist on Unix only")
}

#[cfg(unix)]
mod unix {
    use std::ffi::{OsStr, OsString};
    use std::process::Command;

    use rustix::process::{Pid, Resource, Rlimit, Signal, WaitOptions, WaitStatus};

    use super::{Launch, Limits, LIMIT_EXEC, SANDBOX_ARGS, SANDBOX_EXEC};

    /// This launcher's program, for its exec stage. `/proc/self/exe` on Linux names it even
    /// after its file was replaced; `unshare` cannot use that (it would name `unshare`), and
    /// it cannot read `/proc/<launcher>/exe` from inside the user namespace either, so the
    /// sandbox gets the path.
    fn own_program(for_unshare: bool) -> OsString {
        if cfg!(target_os = "linux") && !for_unshare {
            return OsString::from("/proc/self/exe");
        }
        match std::env::current_exe() {
            Ok(path) => path.into_os_string(),
            Err(error) => super::fail(format!("cannot find the launcher's own program: {error}")),
        }
    }

    /// The command the launcher starts: the program, or the exec stage that becomes it.
    pub(super) fn child_command(launch: &Launch, program: &OsStr, args: &[OsString]) -> Command {
        let mut command;
        if let Some(sandbox) = &launch.sandbox {
            command = Command::new(&sandbox.unshare);
            command
                .args(SANDBOX_ARGS)
                .arg("--")
                .arg(own_program(true))
                .arg(SANDBOX_EXEC)
                .args(launch.limits.args())
                .args(sandbox.args())
                .arg("--");
        } else if !launch.limits.is_empty() {
            command = Command::new(own_program(false));
            command.arg(LIMIT_EXEC).args(launch.limits.args()).arg("--");
        } else {
            return {
                let mut command = Command::new(program);
                command.args(args);
                command
            };
        }
        command.arg(program).args(args);
        command
    }

    /// The `RLIMIT_CORE` that disables core dumps. Linux applies 0 only to core files: with a
    /// `core_pattern` that pipes crashes to a program it would still dump, unless the limit is 1
    /// (`do_coredump` in the kernel; `core(5)`), which is also too small for any core file.
    pub(super) const NO_CORE: u64 = if cfg!(target_os = "linux") { 1 } else { 0 };

    /// Set `resource` to `value` as both limits, lowered to the current hard limit.
    pub(super) fn set_limit(resource: Resource, value: u64) -> rustix::io::Result<()> {
        let value = match rustix::process::getrlimit(resource).maximum {
            Some(maximum) => value.min(maximum),
            None => value,
        };
        rustix::process::setrlimit(
            resource,
            Rlimit {
                current: Some(value),
                maximum: Some(value),
            },
        )
    }

    /// Set the limit that disables core dumps. A hard limit cannot be raised without privilege,
    /// so below an inherited hard limit of 0 it stays 0: no core file, but on Linux a handler
    /// that `core_pattern` pipes crashes to still gets them, as without the launcher.
    pub(super) fn disable_core_dumps() -> rustix::io::Result<()> {
        let limit = Rlimit {
            current: Some(NO_CORE),
            maximum: Some(NO_CORE),
        };
        rustix::process::setrlimit(Resource::Core, limit)
            .or_else(|_| set_limit(Resource::Core, NO_CORE))
    }

    /// Set `limits` on this process and disable its core dumps.
    pub(super) fn apply(limits: &Limits) -> Result<(), String> {
        const MIB: u64 = 1024 * 1024;
        disable_core_dumps().map_err(|error| format!("cannot disable core dumps: {error}"))?;
        for (member, value) in limits.members() {
            let (resource, value) = match member {
                #[cfg(not(target_os = "openbsd"))]
                "memory_mb" => (Resource::As, value.saturating_mul(MIB)),
                "cpu_seconds" => (Resource::Cpu, value),
                "open_files" => (Resource::Nofile, value),
                "file_size_mb" => (Resource::Fsize, value.saturating_mul(MIB)),
                _ => return Err(format!("limits.{member} cannot be enforced here")),
            };
            set_limit(resource, value)
                .map_err(|error| format!("cannot set limits.{member}: {error}"))?;
        }
        Ok(())
    }

    /// `SIGKILL` to every descendant of the launcher (Linux), then to its process group, the
    /// launcher included.
    pub(super) fn kill_all(me: Pid) -> ! {
        #[cfg(target_os = "linux")]
        end_descendants(me);
        let _ = rustix::process::kill_process_group(me, Signal::KILL);
        super::fail("its process group was killed")
    }

    /// Wait for the program `pid` and return how it ended. Every other child the launcher
    /// reaps on the way is an orphaned descendant reparented to it (it is a child subreaper on
    /// Linux): its status is dropped.
    pub(super) fn wait_for(pid: u32) -> rustix::io::Result<WaitStatus> {
        loop {
            match rustix::process::wait(WaitOptions::empty()) {
                Ok(Some((child, status))) if child.as_raw_pid().unsigned_abs() == pid => {
                    return Ok(status)
                }
                Ok(_) | Err(rustix::io::Errno::INTR) => {}
                Err(error) => return Err(error),
            }
        }
    }

    /// Reap the children that already ended, without waiting.
    #[cfg(target_os = "linux")]
    pub(super) fn reap() {
        while let Ok(Some(_)) = rustix::process::wait(WaitOptions::NOHANG) {}
    }

    /// How many times the launcher looks for members of its group left behind by the program.
    #[cfg(target_os = "linux")]
    const LEFTOVER_PASSES: usize = 64;

    /// Kill every process of the group `group` except the launcher (Linux, through `/proc`):
    /// the launcher cannot signal its own group without ending itself before it reports the
    /// program's status.
    #[cfg(target_os = "linux")]
    pub(super) fn end_leftovers(group: Pid) {
        for _ in 0..LEFTOVER_PASSES {
            if !signal_members(group, Signal::KILL) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    /// Send `signal` to every process of the group of the launcher `group` except the launcher,
    /// and return whether there was one.
    #[cfg(target_os = "linux")]
    pub(super) fn signal_members(group: Pid, signal: Signal) -> bool {
        let members = group_members(group);
        for pid in &members {
            signal_while(*pid, signal, || in_group(*pid, group));
        }
        !members.is_empty()
    }

    /// Send `signal` to the process `pid` if it is `still` the one that was meant. It is opened as
    /// a pidfd first and asked about after that, so a reused process ID is never hit.
    #[cfg(target_os = "linux")]
    fn signal_while(pid: Pid, signal: Signal, still: impl Fn() -> bool) {
        match rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty()) {
            Ok(pidfd) => {
                if still() {
                    let _ = rustix::process::pidfd_send_signal(&pidfd, signal);
                }
            }
            Err(rustix::io::Errno::NOSYS) => {
                if still() {
                    let _ = rustix::process::kill_process(pid, signal);
                }
            }
            Err(_) => {}
        }
    }

    #[cfg(target_os = "linux")]
    fn in_group(pid: Pid, group: Pid) -> bool {
        stat_of(pid.as_raw_pid())
            .is_some_and(|stat| stat.pgrp == group.as_raw_pid() && alive(stat.state))
    }

    /// The `/proc/<pid>/stat` fields of a process, or `None` when it is gone.
    #[cfg(target_os = "linux")]
    fn stat_of(pid: i32) -> Option<Stat> {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|stat| parse_stat(&stat))
    }

    /// How many passes [`end_descendants`] makes at most; a pass is needed again for what was
    /// started while the previous one ran.
    #[cfg(target_os = "linux")]
    const DESCENDANT_PASSES: usize = 64;

    /// When [`end_descendants`] makes no other pass: on a busy machine one takes long.
    #[cfg(target_os = "linux")]
    const DESCENDANT_LIMIT: std::time::Duration = std::time::Duration::from_secs(5);

    /// Kill every live process that descends from `root` (not `root` itself), pass after pass
    /// until none is found (Linux, through `/proc`). All are stopped before the first is killed:
    /// one that runs on can start others when its children end. Every one that was stopped is
    /// killed at the end, also when it descends from `root` no longer because its parent ended.
    #[cfg(target_os = "linux")]
    pub(super) fn end_descendants(root: Pid) {
        let began = std::time::Instant::now();
        let mut stopped = Vec::new();
        let send = |signal: Signal, (pid, start): (i32, u64)| {
            if let Some(id) = Pid::from_raw(pid) {
                signal_while(id, signal, || {
                    stat_of(pid).is_some_and(|stat| stat.start == start)
                });
            }
        };
        for _ in 0..DESCENDANT_PASSES {
            let found = descendants(root.as_raw_pid());
            if found.is_empty() {
                break;
            }
            let before = stopped.len();
            for process in found {
                if !stopped.contains(&process) {
                    send(Signal::STOP, process);
                    stopped.push(process);
                }
            }
            if stopped.len() == before {
                stopped
                    .iter()
                    .for_each(|&process| send(Signal::KILL, process));
            }
            if root == rustix::process::getpid() {
                reap();
            }
            if began.elapsed() > DESCENDANT_LIMIT {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        stopped
            .iter()
            .for_each(|&process| send(Signal::KILL, process));
    }

    /// The live processes whose chain of parents reaches `root`, with their start times, from one
    /// reading of `/proc`.
    #[cfg(target_os = "linux")]
    fn descendants(root: i32) -> Vec<(i32, u64)> {
        let table: std::collections::HashMap<i32, Stat> = processes()
            .into_iter()
            .filter_map(|pid| Some((pid, stat_of(pid)?)))
            .collect();
        let mut children: std::collections::HashMap<i32, Vec<i32>> =
            std::collections::HashMap::new();
        for (pid, stat) in &table {
            // A parent that is younger than its child got the process ID of the real one.
            let parent = table.get(&stat.ppid);
            if parent.is_none_or(|parent| parent.start <= stat.start) {
                children.entry(stat.ppid).or_default().push(*pid);
            }
        }
        let mut found = Vec::new();
        let mut queue = vec![root];
        let mut seen = std::collections::HashSet::from([root]);
        while let Some(parent) = queue.pop() {
            for child in children.get(&parent).into_iter().flatten() {
                if seen.insert(*child) {
                    queue.push(*child);
                    if alive(table[child].state) {
                        found.push((*child, table[child].start));
                    }
                }
            }
        }
        found
    }

    #[cfg(target_os = "linux")]
    fn group_members(group: Pid) -> Vec<Pid> {
        processes()
            .into_iter()
            .filter_map(Pid::from_raw)
            .filter(|pid| *pid != group && in_group(*pid, group))
            .collect()
    }

    /// The process IDs in `/proc`, none when it is not [`own_proc`]. All are read before the first
    /// is looked at: where processes start faster than they are looked at, there is no last one.
    #[cfg(target_os = "linux")]
    fn processes() -> Vec<i32> {
        let entries = own_proc().then(|| std::fs::read_dir("/proc").ok());
        let entries = entries.flatten().into_iter().flatten().flatten();
        entries
            .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
            .collect()
    }

    /// Whether `/proc` is there and shows the PID namespace of this process. In that of another
    /// one the process IDs are those of other processes.
    #[cfg(target_os = "linux")]
    pub(super) fn own_proc() -> bool {
        let own = rustix::process::getpid().as_raw_pid().to_string();
        std::fs::read_link("/proc/self").is_ok_and(|shown| shown.as_os_str() == own.as_str())
    }

    /// Whether a process in `state` can still run (not a zombie, not dead).
    #[cfg(target_os = "linux")]
    fn alive(state: char) -> bool {
        !matches!(state, 'Z' | 'X' | 'x')
    }

    /// The fields of a `/proc/<pid>/stat` line the launcher reads.
    #[cfg(any(target_os = "linux", test))]
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) struct Stat {
        pub(crate) state: char,
        pub(crate) ppid: i32,
        pub(crate) pgrp: i32,
        /// When it started: with the process ID, this names a process for good.
        pub(crate) start: u64,
    }

    /// Fields 3, 4, 5 and 22 of a `/proc/<pid>/stat` line. The command name, in parentheses, may
    /// itself contain spaces and parentheses: the fields follow the last `)`.
    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn parse_stat(stat: &str) -> Option<Stat> {
        let rest = &stat[stat.rfind(')')? + 1..];
        let mut fields = rest.split_ascii_whitespace();
        let state = fields.next()?.chars().next()?;
        let ppid = fields.next()?.parse().ok()?;
        let pgrp = fields.next()?.parse().ok()?;
        let start = fields.nth(16)?.parse().ok()?;
        Some(Stat {
            state,
            ppid,
            pgrp,
            start,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(parts: &[&str]) -> Vec<OsString> {
        parts.iter().map(OsString::from).collect()
    }

    /// An absolute path of this platform.
    #[cfg(not(windows))]
    macro_rules! abs {
        ($path:literal) => {
            $path
        };
    }
    #[cfg(windows)]
    macro_rules! abs {
        ($path:literal) => {
            concat!("C:", $path)
        };
    }

    #[test]
    fn launch_arguments_round_trip() {
        let mut limits = Limits::default();
        limits.set("open_files", 64).unwrap();
        limits.set("memory_mb", 512).unwrap();
        let launch = Launch {
            parent: 42,
            limits,
            sandbox: Some(Sandbox {
                unshare: PathBuf::from(abs!("/usr/bin/unshare")),
                writable: vec![PathBuf::from(abs!("/w/a b")), PathBuf::from(abs!("/w/c"))],
                home: Some(PathBuf::from(abs!("/home/me"))),
                tmp: PathBuf::from(abs!("/tmp")),
                any_directory: true,
            }),
        };
        let args = launch.args();
        assert_eq!(
            args,
            os(&[
                "--launch",
                "42",
                "--memory-mb",
                "512",
                "--open-files",
                "64",
                "--sandbox",
                abs!("/usr/bin/unshare"),
                "--write",
                abs!("/w/a b"),
                "--write",
                abs!("/w/c"),
                "--home",
                abs!("/home/me"),
                "--tmp",
                abs!("/tmp"),
                "--any-directory",
                "--",
            ])
        );
        let mut full = args[1..].to_vec();
        full.extend(os(&["prog", "--memory-mb", "--"]));
        let (parsed, program, rest) = Launch::parse(&full).unwrap();
        assert_eq!(parsed, launch);
        assert_eq!(program, "prog");
        // What follows the program is the program's, options and `--` included.
        assert_eq!(rest, os(&["--memory-mb", "--"]));

        let plain = Launch::new(Limits::default());
        assert_eq!(plain.parent, std::process::id());
        let mut full = plain.args()[1..].to_vec();
        full.push("p".into());
        assert_eq!(Launch::parse(&full).unwrap().0, plain);
    }

    #[test]
    fn bad_launch_arguments_are_refused() {
        for (args, wanted) in [
            (&[][..], "usage"),
            (&["0", "--", "p"][..], "not a process ID"),
            (&["x", "--", "p"][..], "not a process ID"),
            (&["1", "p"][..], "unknown option p"),
            (&["1", "--"][..], "no program"),
            (&["1", "--open-files"][..], "needs a value"),
            (&["1", "--open-files", "8", "--", "p"][..], "not within 16"),
            (
                &["1", "--open-files", "many", "--", "p"][..],
                "needs a number",
            ),
            (
                &["1", "--write", abs!("/w"), "--", "p"][..],
                "go with --sandbox",
            ),
            (
                &["1", "--any-directory", "--", "p"][..],
                "go with --sandbox",
            ),
            (
                &["1", "--sandbox", abs!("/u"), "--", "p"][..],
                "needs --tmp",
            ),
            (
                &["1", "--sandbox", "u", "--tmp", abs!("/t"), "--", "p"][..],
                "absolute path",
            ),
            (
                &[
                    "1",
                    "--sandbox",
                    abs!("/u"),
                    "--tmp",
                    abs!("/t"),
                    "--write",
                    abs!("/"),
                    "--",
                    "p",
                ][..],
                "root",
            ),
        ] {
            let error = Launch::parse(&os(args)).unwrap_err();
            assert!(error.contains(wanted), "{args:?}: {error}");
        }
        // The exec stages take no unshare program.
        let error = Options::parse(&os(&["--sandbox", abs!("/u"), "--", "p"]), false).unwrap_err();
        assert!(error.contains("unknown option --sandbox"), "{error}");
    }

    /// The limits a platform cannot enforce are refused, naming the member; every member on
    /// Windows (win32job offers no memory or CPU limits), `memory_mb` on macOS. Revert check:
    /// with Windows enforcing everything, the Windows half fails.
    #[test]
    fn limits_the_platform_cannot_enforce_are_refused_naming_the_member() {
        for member in Limits::MEMBERS {
            let (low, high) = Limits::bounds(member).unwrap();
            let mut limits = Limits::default();
            limits.set(member, low).unwrap();
            limits.set(member, high).unwrap();
            assert_eq!(limits.get(member), Some(high));
            assert!(limits.set(member, high + 1).is_err());
            assert!(limits.set(member, low - 1).is_err());
            assert!(limits.check(Platform::Linux).is_ok());
            let error = limits.check(Platform::Windows).unwrap_err();
            assert_eq!(error.member, member);
            assert!(error.message.contains("Windows"), "{error}");
            assert!(error.to_string().starts_with(&format!("limits.{member}:")));
            assert_eq!(
                limits.check(Platform::MacOs).is_ok(),
                member != "memory_mb",
                "{member}"
            );
        }
        assert!(Limits::default().check(Platform::Windows).is_ok());
        assert!(Limits::default().is_empty());
        let mut limits = Limits::default();
        assert_eq!(limits.set("nproc", 10).unwrap_err().member, "nproc");
        limits.set("cpu_seconds", 5).unwrap();
        limits.set("memory_mb", 64).unwrap();
        // The first member in MEMBERS order is reported.
        assert_eq!(
            limits.check(Platform::Windows).unwrap_err().member,
            "memory_mb"
        );
        // Out of bounds values set directly are caught too.
        let direct = Limits {
            open_files: Some(1),
            ..Limits::default()
        };
        assert_eq!(
            direct.check(Platform::Linux).unwrap_err().member,
            "open_files"
        );
        assert_eq!(Platform::current() == Platform::Windows, cfg!(windows));
    }

    #[cfg(unix)]
    #[test]
    fn stat_lines_are_read_after_the_last_parenthesis() {
        let stat = |state, ppid, pgrp| {
            let start = 8901;
            Some(unix::Stat {
                state,
                ppid,
                pgrp,
                start,
            })
        };
        let rest = "0 -1 4194304 95 0 0 0 1 2 3 4 20 0 1 0 8901 2912256 228";
        let read = |stat: &str| unix::parse_stat(&format!("{stat} {rest}"));
        assert_eq!(read("123 (sleep) S 1 4567 4567"), stat('S', 1, 4567));
        assert_eq!(read("9 (a) b) (c) Z 31 77 77"), stat('Z', 31, 77));
        assert_eq!(unix::parse_stat("9 (x"), None);
        assert_eq!(unix::parse_stat("9 (x) R 1"), None);
        assert_eq!(unix::parse_stat("9 (x) R 1 2 2"), None);
        assert_eq!(read("9 (x) R one 2 2"), None);
    }
}
