//! How the processes the runtime starts die with it (protocol section 10.12, revision 1.4).
//!
//! [`plan`] is the choice of mechanism, a pure function of the platform, whether a launcher is
//! set ([`RuntimeOptions::worker_launcher`](crate::RuntimeOptions::worker_launcher)) and, on
//! Windows, whether the runtime could put itself in a kill-on-close job object
//! ([`RuntimeOptions::kill_on_exit_job`](crate::RuntimeOptions::kill_on_exit_job)), so that the
//! table is tested on every platform.

use std::path::PathBuf;
use std::sync::Arc;

use reins_tools::launch::{Limits, Sandbox};
use reins_tools::{DirWorkspaces, Executor};

use crate::log::Log;
use crate::worker::{Containment, SandboxMemo};

/// An operating system, for [`plan`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Os {
    /// Linux.
    Linux,
    /// macOS.
    MacOs,
    /// Another Unix system (the BSDs).
    OtherUnix,
    /// Windows.
    Windows,
}

impl Os {
    /// The system this program was built for.
    pub const fn current() -> Self {
        if cfg!(windows) {
            Os::Windows
        } else if cfg!(target_os = "linux") {
            Os::Linux
        } else if cfg!(target_os = "macos") {
            Os::MacOs
        } else {
            Os::OtherUnix
        }
    }
}

/// What ends a worker (and an MCP server, and a command of the built-in tools) when the
/// runtime is gone, however it ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Supervision {
    /// Windows with the launcher and the runtime in its kill-on-close job: the runtime's job
    /// ends every launcher, and each launcher's own job ends the tree it started.
    ResidentJob,
    /// Windows without a launcher: each process is put in a kill-on-close job of its own right
    /// after it started; the job's handle is the runtime's, so the tree ends with the runtime
    /// (a process started in the microseconds before the assignment can escape).
    ChildJob,
    /// Unix with the launcher: it leads a process group, polls its parent every 100 ms and
    /// kills the group when the runtime is gone.
    ProcessGroup,
    /// Nothing ends the process when the runtime is killed: it sees its standard input end and
    /// is expected to exit (Unix without a launcher; Windows with a launcher when the runtime
    /// could not join a job).
    StdinOnly,
}

/// The mechanism on `os`, with or without a `launcher`, when the runtime's own kill-on-close job
/// was (`job_ok`) or was not created (Windows only; ignored elsewhere).
pub fn plan(os: Os, launcher: bool, job_ok: bool) -> Supervision {
    match (os, launcher, job_ok) {
        (Os::Windows, true, true) => Supervision::ResidentJob,
        (Os::Windows, true, false) => Supervision::StdinOnly,
        (Os::Windows, false, _) => Supervision::ChildJob,
        (Os::Linux | Os::MacOs | Os::OtherUnix, true, _) => Supervision::ProcessGroup,
        (Os::Linux | Os::MacOs | Os::OtherUnix, false, _) => Supervision::StdinOnly,
    }
}

/// Put the runtime in a kill-on-close job object (Windows), so that everything it starts dies
/// with it. Whether that worked; one line on standard error when it did not. Elsewhere: true,
/// with nothing to do (the launcher watches its parent).
pub(crate) fn contain_runtime(log: Log) -> bool {
    #[cfg(windows)]
    {
        match reins_sys::job::contain_current_process() {
            Ok(()) => {
                log.say(format_args!(
                    "the runtime is in a kill-on-close job object: what it starts ends with it"
                ));
                true
            }
            Err(error) => {
                eprintln!(
                    "reins-runtime: cannot put the runtime in a kill-on-close job object ({error}); \
                     workers end when their input closes"
                );
                false
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = log;
        true
    }
}

/// The containment of worker processes: the launcher, `workers.limits`, and the sandbox when
/// the executor's probe found that it works here. A sandboxed worker may write the directory of
/// its own run's workspace copies (`<state>/runs/<run>` of `workspaces`), which is created for
/// it, and no other run's.
pub(crate) async fn containment(
    launcher: Option<PathBuf>,
    limits: Limits,
    executor: &Executor,
    workspaces: &DirWorkspaces,
) -> Containment {
    let mut sandbox = None;
    if launcher.is_some() && executor.sandbox_available().await {
        sandbox = worker_sandbox(executor);
    }
    Containment {
        launcher,
        limits,
        sandbox,
        workspaces: Some(workspaces.clone()),
        memo: Arc::new(SandboxMemo::default()),
    }
}

/// The sandbox template of workers: the executor's `unshare`, the parent's `HOME` hidden and a
/// private `TMPDIR` (or `/tmp`); nothing writable yet (each run adds its own directories).
fn worker_sandbox(executor: &Executor) -> Option<Sandbox> {
    let config = executor.config();
    let path = std::env::var_os("PATH");
    let unshare = if config.unshare.is_absolute() {
        Some(config.unshare.clone())
    } else {
        path.as_ref().and_then(|path| {
            std::env::split_paths(path)
                .filter(|dir| dir.is_absolute())
                .map(|dir| dir.join(&config.unshare))
                .find(|candidate| candidate.is_file())
        })
    }?;
    let absolute = |name: &str| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    Some(Sandbox {
        unshare,
        writable: Vec::new(),
        home: absolute("HOME").filter(|home| home.parent().is_some()),
        tmp: absolute("TMPDIR").unwrap_or_else(|| PathBuf::from("/tmp")),
        // A worker's working directory is the runtime's, often a project below the home directory.
        any_directory: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every combination, and what it gives.
    #[test]
    fn the_plan_covers_every_platform_and_case() {
        let table = [
            (Os::Linux, true, true, Supervision::ProcessGroup),
            (Os::Linux, true, false, Supervision::ProcessGroup),
            (Os::Linux, false, true, Supervision::StdinOnly),
            (Os::Linux, false, false, Supervision::StdinOnly),
            (Os::MacOs, true, true, Supervision::ProcessGroup),
            (Os::MacOs, true, false, Supervision::ProcessGroup),
            (Os::MacOs, false, true, Supervision::StdinOnly),
            (Os::MacOs, false, false, Supervision::StdinOnly),
            (Os::OtherUnix, true, true, Supervision::ProcessGroup),
            (Os::OtherUnix, true, false, Supervision::ProcessGroup),
            (Os::OtherUnix, false, true, Supervision::StdinOnly),
            (Os::OtherUnix, false, false, Supervision::StdinOnly),
            (Os::Windows, true, true, Supervision::ResidentJob),
            (Os::Windows, true, false, Supervision::StdinOnly),
            (Os::Windows, false, true, Supervision::ChildJob),
            (Os::Windows, false, false, Supervision::ChildJob),
        ];
        for (os, launcher, job_ok, expected) in table {
            assert_eq!(
                plan(os, launcher, job_ok),
                expected,
                "{os:?}, launcher {launcher}, job {job_ok}"
            );
        }
    }

    #[test]
    fn the_current_system_is_named() {
        let os = Os::current();
        assert_eq!(os == Os::Windows, cfg!(windows));
        assert_eq!(os == Os::Linux, cfg!(target_os = "linux"));
    }
}
