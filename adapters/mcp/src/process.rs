//! Starting and stopping a server process: no shell, the section 9 environment baseline, a
//! process group of its own (Unix) or a kill-on-close job object of its own (Windows), or the
//! runtime's resident launcher, which provides both and the resource limits.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
#[cfg(unix)]
use std::time::Duration;

use reins_protocol::config::EnvValue;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, ChildStderr, Command};

use crate::config::{ConfigError, EnvironmentSource, Launcher, ServerConfig};
use crate::ENV_BASELINE;

/// The longest line of a server's standard error that is passed on whole.
pub(crate) const STDERR_LINE_BYTES: usize = 8 * 1024;

/// Everything needed to start a server process.
#[derive(Clone, Debug)]
pub(crate) struct Launch {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, OsString)>,
    pub launcher: Option<Launcher>,
}

impl Launch {
    /// Resolve the program and the environment of a server. `environment` reads the caller's.
    pub fn prepare(
        server: &str,
        config: &ServerConfig,
        environment: &EnvironmentSource,
        launcher: Option<Launcher>,
    ) -> Result<Self, ConfigError> {
        config.check(server)?;
        let first = &config.command[0];
        let program = find_program(first, environment("PATH")).ok_or_else(|| {
            ConfigError::new(
                "/command/0",
                format!("the program {first:?} of the MCP server {server} is not on the PATH"),
            )
        })?;
        // Values stay OsStrings: a variable set to bytes that are not UTF-8 is copied as it is.
        let mut env: Vec<(String, OsString)> = Vec::new();
        let mut set = |key: &str, value: OsString| {
            env.retain(|(existing, _)| existing != key);
            env.push((key.to_owned(), value));
        };
        for key in ENV_BASELINE {
            if let Some(value) = environment(key) {
                set(key, value);
            }
        }
        for (key, value) in &config.env {
            let value = match value {
                EnvValue::Literal(value) => OsString::from(value),
                EnvValue::FromEnvironment(from) => {
                    environment(from.as_str()).ok_or_else(|| {
                        ConfigError::new(
                            format!("/env/{key}"),
                            format!(
                                "the variable {from} that the MCP server {server} copies into {key} is not set"
                            ),
                        )
                    })?
                }
            };
            set(key.as_str(), value);
        }
        Ok(Self {
            program,
            args: config.command[1..].to_vec(),
            env,
            launcher,
        })
    }

    /// The group of the server that [`spawn`](Self::spawn) started as `child`.
    pub fn group(&self, child: &Child) -> Group {
        let launcher = self.launcher.as_ref();
        Group {
            leader: child.id(),
            terminate: launcher.and_then(|launcher| launcher.terminate),
            end_descendants: launcher.and_then(|launcher| launcher.end_descendants),
        }
    }

    /// Spawn the process with piped standard streams, in a process group of its own (Unix). On
    /// Windows, without a launcher, it is put in a kill-on-close job object of its own right
    /// after it started (the [`Containment`], which the caller keeps until the process is gone);
    /// with a launcher the launcher has a job of its own, which ends when the launcher is
    /// terminated.
    pub fn spawn(&self) -> Result<(Child, Containment), String> {
        let mut command = match &self.launcher {
            Some(launcher) => {
                // A launcher reports a program it cannot execute only by exiting; refuse one that
                // is plainly not executable here, as a direct start would.
                if !is_executable(&self.program) {
                    return Err(format!(
                        "{} cannot be started: it is not an executable file",
                        self.program.display()
                    ));
                }
                let mut command = Command::new(&launcher.program);
                command.args(&launcher.args).arg(&self.program);
                command
            }
            None => Command::new(&self.program),
        };
        command
            .args(&self.args)
            .env_clear()
            .envs(self.env.iter().map(|(key, value)| (key, value)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        let child = command
            .spawn()
            .map_err(|error| format!("{} cannot be started: {error}", self.program.display()))?;
        #[cfg(windows)]
        let containment = Containment {
            job: match self.launcher {
                None => own_job(&child),
                Some(_) => None,
            },
        };
        #[cfg(not(windows))]
        let containment = Containment {};
        Ok((child, containment))
    }
}

/// What holds a server's process tree besides its process group: on Windows the kill-on-close job
/// object of a server started without a launcher. Dropping it ends every process left in the job.
pub(crate) struct Containment {
    #[cfg(windows)]
    job: Option<reins_sys::job::KillOnCloseJob>,
}

impl Containment {
    /// Release what holds the tree: on Windows, close the job, which ends every process left in
    /// it. Called once the server itself is gone.
    pub(crate) fn release(self) {
        #[cfg(windows)]
        drop(self.job);
    }
}

/// A kill-on-close job holding `child` (Windows), or `None` when one cannot be made: the server
/// then runs as before job objects, and only the process itself is ended with it. A process the
/// server starts between its start and the assignment escapes the job; the launcher has no such
/// window.
#[cfg(windows)]
fn own_job(child: &Child) -> Option<reins_sys::job::KillOnCloseJob> {
    let handle = child.raw_handle()?;
    let job = reins_sys::job::KillOnCloseJob::new().ok()?;
    job.assign_raw_handle(handle).ok()?;
    Some(job)
}

/// The files a server's program at `path` may be, in order, as `reins_tools::exec` tries them for a
/// worker's: on Windows a name without an extension with `.exe` first, and any other name with
/// `.exe` after it; elsewhere the name as it is.
fn candidates(path: PathBuf) -> Vec<PathBuf> {
    if !cfg!(windows) {
        return vec![path];
    }
    let mut with_exe = path.clone().into_os_string();
    with_exe.push(".exe");
    if path.extension().is_none() {
        vec![with_exe.into(), path]
    } else {
        vec![path, with_exe.into()]
    }
}

/// Look `program` up on `path` unless it holds a path separator.
pub(crate) fn find_program(program: &str, path: Option<OsString>) -> Option<PathBuf> {
    let separator = program.contains('/') || (cfg!(windows) && program.contains('\\'));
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

/// A signal for the process group of a server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Signal {
    Terminate,
    Kill,
}

/// The process group of a server: the server leads it, or the launcher it was started through.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Group {
    leader: Option<u32>,
    /// See [`Launcher::terminate`].
    terminate: Option<fn(u32)>,
    /// See [`Launcher::end_descendants`].
    end_descendants: Option<fn(u32)>,
}

impl Group {
    /// Ask the server to end.
    pub async fn terminate(self) {
        match (self.leader, self.terminate) {
            (Some(pid), Some(terminate)) => {
                let _ = tokio::task::spawn_blocking(move || terminate(pid)).await;
            }
            _ => signal_group(self.leader, Signal::Terminate),
        }
    }

    /// Kill what is left of the group of a server that has exited.
    pub fn kill_rest(self) {
        signal_group(self.leader, Signal::Kill);
    }

    /// Kill the server `child`, which leads the group and runs, with everything it started, and
    /// reap it.
    pub async fn kill(self, child: &mut Child) {
        if let (Some(pid), Some(end)) = (self.leader, self.end_descendants) {
            let _ = tokio::task::spawn_blocking(move || end(pid)).await;
        }
        self.kill_rest();
        let _ = child.kill().await;
    }
}

/// Send `signal` to every process of the group `leader` started (a server runs in a group of its
/// own). Without process groups (not Unix), a kill is left to [`Child::kill`].
#[cfg(unix)]
fn signal_group(leader: Option<u32>, signal: Signal) {
    if let Some(pid) = leader
        .and_then(|pid| i32::try_from(pid).ok())
        .and_then(rustix::process::Pid::from_raw)
    {
        let signal = match signal {
            Signal::Terminate => rustix::process::Signal::TERM,
            Signal::Kill => rustix::process::Signal::KILL,
        };
        let _ = rustix::process::kill_process_group(pid, signal);
    }
}

#[cfg(not(unix))]
fn signal_group(_leader: Option<u32>, _signal: Signal) {}

/// Wait until the process has exited, without reaping it (Unix), so that its process group can
/// still be signalled by its id.
#[cfg(unix)]
pub(crate) async fn exited(child: &mut Child) {
    let Some(pid) = child
        .id()
        .and_then(|pid| i32::try_from(pid).ok())
        .and_then(rustix::process::Pid::from_raw)
    else {
        return;
    };
    let mut pause = Duration::from_millis(1);
    loop {
        match rustix::process::waitid(
            rustix::process::WaitId::Pid(pid),
            rustix::process::WaitIdOptions::EXITED
                | rustix::process::WaitIdOptions::NOWAIT
                | rustix::process::WaitIdOptions::NOHANG,
        ) {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) => {}
        }
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(Duration::from_millis(50));
    }
}

#[cfg(not(unix))]
pub(crate) async fn exited(child: &mut Child) {
    let _ = child.wait().await;
}

/// Kills a server and everything it started when dropped while armed, so that nothing of it
/// outlives the task that owns it.
pub(crate) struct GroupGuard(pub Option<Group>);

impl Drop for GroupGuard {
    fn drop(&mut self) {
        let Some(group) = self.0 else { return };
        if let (Some(pid), Some(end)) = (group.leader, group.end_descendants) {
            end(pid);
        }
        group.kill_rest();
    }
}

/// Pass a server's standard error on line by line until it ends. Every byte is read, so the
/// server never blocks on a full pipe; bytes that are not UTF-8 are replaced, and a line longer
/// than [`STDERR_LINE_BYTES`] is cut there.
pub(crate) async fn pass_stderr(mut stderr: ChildStderr, say: impl Fn(&str)) {
    let mut chunk = vec![0u8; 16 * 1024];
    let mut line: Vec<u8> = Vec::new();
    let mut cut = 0usize;
    let emit = |line: &mut Vec<u8>, cut: &mut usize| {
        let text = String::from_utf8_lossy(line.strip_suffix(b"\r").unwrap_or(line));
        if *cut > 0 {
            say(&format!("{text} ... ({cut} more bytes)"));
        } else {
            say(&text);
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
                emit(&mut line, &mut cut);
            }
        }
    }
    if !line.is_empty() || cut > 0 {
        emit(&mut line, &mut cut);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use serde_json::json;

    use super::*;

    fn environment(pairs: &[(&str, &str)]) -> EnvironmentSource {
        let map: HashMap<String, OsString> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), OsString::from(value)))
            .collect();
        Arc::new(move |key: &str| map.get(key).cloned())
    }

    fn config(value: serde_json::Value) -> ServerConfig {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn the_environment_is_the_baseline_and_env() {
        let source = environment(&[
            ("PATH", "/usr/bin:/bin"),
            ("HOME", "/home/someone"),
            ("SECRET", "s3"),
            ("OTHER", "o"),
        ]);
        let launch = Launch::prepare(
            "fx",
            &config(json!({
                "command": ["/bin/sh", "-c", "exit 0"],
                "env": {"A": "1", "COPIED": {"from": "SECRET"}, "HOME": "/elsewhere"}
            })),
            &source,
            None,
        )
        .unwrap();
        let env: HashMap<&str, &OsString> = launch
            .env
            .iter()
            .map(|(key, value)| (key.as_str(), value))
            .collect();
        assert_eq!(env.len(), 4, "{env:?}");
        assert_eq!(env["PATH"], "/usr/bin:/bin");
        assert_eq!(env["HOME"], "/elsewhere", "env overrides the baseline");
        assert_eq!(env["A"], "1");
        assert_eq!(env["COPIED"], "s3");
        assert!(!env.contains_key("OTHER"));
        assert_eq!(launch.args, ["-c", "exit 0"]);
    }

    #[test]
    fn a_missing_variable_or_program_is_a_configuration_error() {
        let source = environment(&[("PATH", "/nonexistent-dir")]);
        let error = Launch::prepare(
            "fx",
            &config(json!({"command": ["/bin/sh"], "env": {"X": {"from": "UNSET_VARIABLE"}}})),
            &source,
            None,
        )
        .unwrap_err();
        assert_eq!(error.path, "/env/X");
        assert!(error.message.contains("UNSET_VARIABLE"), "{error}");
        let error = Launch::prepare(
            "fx",
            &config(json!({"command": ["no-such-program-reins-mcp"]})),
            &source,
            None,
        )
        .unwrap_err();
        assert_eq!(error.path, "/command/0");
    }

    #[cfg(unix)]
    #[test]
    fn programs_are_found_on_path_unless_they_hold_a_separator() {
        let found = find_program("sh", Some(OsString::from("/nonexistent:/bin:/usr/bin"))).unwrap();
        assert!(found.ends_with("sh"));
        assert_eq!(
            find_program("./x", None).unwrap(),
            PathBuf::from("./x"),
            "a path is used as it is"
        );
        assert!(find_program("sh", None).is_none());
    }
}
