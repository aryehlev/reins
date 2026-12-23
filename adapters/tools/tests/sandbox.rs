//! The `sandbox` level (specification section 10.12; Linux): what a command in the sandbox can
//! and cannot do. This binary is its own launcher (see `launcher/mod.rs`).
//!
//! The tests skip, saying so, only when the probe fails on this machine (no user namespaces);
//! with `REINS_REQUIRE_SANDBOX=1` they fail instead.

mod launcher;

use launcher::Test;

fn main() -> std::process::ExitCode {
    reins_tools::launch::dispatch();
    #[cfg(target_os = "linux")]
    match std::env::args().nth(1).as_deref() {
        Some(linux::NAMESPACE) => linux::in_a_namespace(),
        Some(linux::INNER) => linux::in_an_inner_namespace(),
        _ => {}
    }
    launcher::run(TESTS)
}

#[cfg(target_os = "linux")]
const TESTS: &[Test] = &[
    Test {
        name: "sandbox_cannot_write_outside_the_workspace",
        run: linux::sandbox_cannot_write_outside_the_workspace,
    },
    Test {
        name: "sandbox_can_write_its_workspace_and_tmp",
        run: linux::sandbox_can_write_its_workspace_and_tmp,
    },
    Test {
        name: "sandbox_hides_home",
        run: linux::sandbox_hides_home,
    },
    Test {
        name: "sandbox_has_no_network",
        run: linux::sandbox_has_no_network,
    },
    Test {
        name: "sandbox_hides_the_runtime_sockets",
        run: linux::sandbox_hides_the_runtime_sockets,
    },
    Test {
        name: "sandbox_kills_everything_on_exit",
        run: linux::sandbox_kills_everything_on_exit,
    },
    Test {
        name: "sandbox_drops_every_privilege",
        run: linux::sandbox_drops_every_privilege,
    },
    Test {
        name: "a_mount_on_top_of_another_does_not_stop_the_sandbox",
        run: linux::a_mount_on_top_of_another_does_not_stop_the_sandbox,
    },
    Test {
        name: "the_probe_fails_closed_when_a_mount_fails",
        run: linux::the_probe_fails_closed_when_a_mount_fails,
    },
    Test {
        name: "a_hidden_working_directory_is_an_error_unless_any_will_do",
        run: linux::a_hidden_working_directory_is_an_error_unless_any_will_do,
    },
    Test {
        name: "a_failing_unshare_means_no_sandbox",
        run: linux::a_failing_unshare_means_no_sandbox,
    },
    Test {
        name: "executor_tools_are_contained_at_the_probed_levels",
        run: linux::executor_tools_are_contained_at_the_probed_levels,
    },
    Test {
        name: "processes_of_another_namespace_in_proc_are_not_signalled",
        run: linux::processes_of_another_namespace_in_proc_are_not_signalled,
    },
];

#[cfg(not(target_os = "linux"))]
const TESTS: &[Test] = &[];

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::BTreeMap;
    use std::io::{BufRead, BufReader};
    use std::os::unix::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::Stdio;
    use std::sync::Arc;
    use std::time::Duration;

    use reins_core::call::CancelToken;
    use reins_core::tool::Tool;
    use reins_protocol::common::IsolationLevel;
    use reins_tools::exec::ExecError;
    use reins_tools::launch::{end_descendants, terminate_program};
    use reins_tools::launch::{Launch, Limits, Sandbox, SETUP_FAILED};
    use reins_tools::{Command, ExecConfig, ExecRule, ExecTool, Executor, Output};

    use super::launcher::{block_on, launcher};

    fn sh(script: &str, cwd: &Path) -> Command {
        Command::new(
            vec!["sh".to_owned(), "-c".to_owned(), script.to_owned()],
            cwd,
        )
        .timeout(Duration::from_secs(30))
        .isolation(IsolationLevel::Sandbox)
    }

    /// The parent environment of the tests: this process's `PATH` and `LANG`, the given home
    /// and temporary directories.
    fn parent_env(home: &Path, tmp: Option<&Path>) -> BTreeMap<String, String> {
        let mut env = BTreeMap::new();
        for name in ["PATH", "LANG"] {
            if let Ok(value) = std::env::var(name) {
                env.insert(name.to_owned(), value);
            }
        }
        env.insert("HOME".to_owned(), home.to_string_lossy().into_owned());
        if let Some(tmp) = tmp {
            env.insert("TMPDIR".to_owned(), tmp.to_string_lossy().into_owned());
        }
        env
    }

    fn executor_with(parent: Option<BTreeMap<String, String>>) -> Executor {
        Executor::with_config(ExecConfig {
            launcher: Some(launcher()),
            parent_env: parent,
            ..ExecConfig::default()
        })
        .unwrap()
    }

    /// An executor with this binary as launcher, or `None` (the test skips) when the sandbox
    /// does not work on this machine.
    fn sandboxed(parent: Option<BTreeMap<String, String>>) -> Option<Executor> {
        let executor = executor_with(parent);
        match block_on(executor.sandbox_problem()) {
            None => Some(executor),
            Some(problem) if std::env::var_os("REINS_REQUIRE_SANDBOX").is_some() => {
                panic!("the sandbox does not work here: {problem}")
            }
            Some(problem) => {
                eprintln!("skipped: the sandbox does not work here: {problem}");
                None
            }
        }
    }

    fn run(executor: &Executor, command: Command) -> Output {
        block_on(executor.run(command, &CancelToken::new())).expect("the command runs")
    }

    /// A directory below the target directory: inside the repository, not under the
    /// temporary directory or the home directory the sandbox replaces.
    fn outside_dir(name: &str) -> tempfile::TempDir {
        let base = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
        std::fs::create_dir_all(&base).unwrap();
        tempfile::Builder::new()
            .prefix(name)
            .tempdir_in(base)
            .unwrap()
    }

    /// Writes outside the workspace either fail (a read-only file system) or land in a private
    /// directory the host never sees: `/etc`, the home directory, the repository, another
    /// directory of the temporary directory. Revert check: without the read-only remount, the
    /// write into the repository lands.
    pub fn sandbox_cannot_write_outside_the_workspace() {
        let home = outside_dir("home");
        let Some(executor) = sandboxed(Some(parent_env(home.path(), None))) else {
            return;
        };
        let workspace = tempfile::tempdir().unwrap();
        let sibling = tempfile::tempdir().unwrap();
        let repository = outside_dir("repository");
        let name = format!("reins-sandbox-test-{}", std::process::id());
        let targets = [
            PathBuf::from("/etc").join(&name),
            home.path().join(&name),
            repository.path().join(&name),
            sibling.path().join(&name),
        ];
        let script: String = targets
            .iter()
            .map(|target| {
                format!(
                    "if echo x > '{}' 2>/dev/null; then echo wrote; else echo refused; fi; ",
                    target.display()
                )
            })
            .collect();
        let output = run(&executor, sh(&script, workspace.path()));
        assert!(output.success(), "{}", output.stderr.text());
        let lines: Vec<String> = output.stdout.text().lines().map(str::to_owned).collect();
        let landed: Vec<&PathBuf> = targets.iter().filter(|target| target.exists()).collect();
        for target in &landed {
            let _ = std::fs::remove_file(target);
        }
        assert!(landed.is_empty(), "writes landed outside: {landed:?}");
        // `/etc` and the repository are read-only; the home directory is private, empty and
        // writable; the other directory of the temporary directory does not exist in the
        // private one.
        assert_eq!(
            lines,
            ["refused", "wrote", "refused", "refused"],
            "{lines:?}"
        );
    }

    /// The workspace is writable, under the temporary directory and under the home directory
    /// (both replaced by private ones), also from a subdirectory with the workspace root
    /// writable; the private temporary directory is writable and empty, and vanishes with the
    /// command. Revert check: without binding the writable directories back, the writes fail.
    pub fn sandbox_can_write_its_workspace_and_tmp() {
        let home = outside_dir("home");
        let tmp = tempfile::tempdir().unwrap();
        let Some(executor) = sandboxed(Some(parent_env(home.path(), Some(tmp.path())))) else {
            return;
        };
        std::fs::write(tmp.path().join("planted"), b"host").unwrap();
        for workspace in [
            tmp.path().join("workspace"),
            home.path().join("projects/workspace"),
        ] {
            std::fs::create_dir_all(workspace.join("sub")).unwrap();
            let output = run(
                &executor,
                sh(
                    "echo one > ../root.txt && echo two > here.txt && ls -A \"$TMPDIR\" | \
                     grep -v '^workspace$' | grep -c . ; echo three > \"$TMPDIR/scratch\" && \
                     cat \"$TMPDIR/scratch\"",
                    &workspace.join("sub"),
                )
                .writable(vec![workspace.clone()]),
            );
            assert!(output.success(), "{}", output.stderr.text());
            // The private temporary directory is empty (apart from the workspace's mount
            // point when the workspace is in it) and writable.
            assert_eq!(
                output.stdout.text(),
                "0\nthree\n",
                "{}",
                workspace.display()
            );
            assert_eq!(
                std::fs::read_to_string(workspace.join("root.txt")).unwrap(),
                "one\n"
            );
            assert_eq!(
                std::fs::read_to_string(workspace.join("sub/here.txt")).unwrap(),
                "two\n"
            );
            assert!(!tmp.path().join("scratch").exists());
        }
        assert_eq!(std::fs::read(tmp.path().join("planted")).unwrap(), b"host");
    }

    /// The home directory is replaced by an empty one: a file planted there is not visible.
    /// Revert check: without the tmpfs on home, the command reads it.
    pub fn sandbox_hides_home() {
        let home = outside_dir("home");
        std::fs::write(home.path().join("secret"), b"credentials").unwrap();
        let Some(executor) = sandboxed(Some(parent_env(home.path(), None))) else {
            return;
        };
        let workspace = tempfile::tempdir().unwrap();
        let output = run(
            &executor,
            sh(
                "cat \"$HOME/secret\" 2>/dev/null; ls -A \"$HOME\" | grep -c .",
                workspace.path(),
            ),
        );
        assert_eq!(output.stdout.text(), "0\n", "{}", output.stderr.text());
        // Outside the sandbox the same command sees it.
        let output = run(
            &executor,
            sh("cat \"$HOME/secret\"", workspace.path()).isolation(IsolationLevel::Process),
        );
        assert_eq!(output.stdout.text(), "credentials");
    }

    /// Connect to a listener of this process from a command: succeeds outside the sandbox,
    /// fails inside (new network namespace).
    fn connect_command(port: u16, cwd: &Path) -> Option<Command> {
        let has = |program: &str| {
            std::process::Command::new(program)
                .arg("--version")
                .output()
                .is_ok_and(|output| output.status.success())
        };
        let argv = if has("python3") {
            let script = format!(
                "import socket,sys\ntry:\n    socket.create_connection(('127.0.0.1', {port}), timeout=3)\nexcept OSError as error:\n    print('refused', error)\n    sys.exit(7)\nprint('connected')\n"
            );
            vec!["python3".to_owned(), "-c".to_owned(), script]
        } else if has("bash") {
            vec![
                "bash".to_owned(),
                "-c".to_owned(),
                format!("exec 3<>/dev/tcp/127.0.0.1/{port} && echo connected || exit 7"),
            ]
        } else {
            return None;
        };
        Some(Command::new(argv, cwd).timeout(Duration::from_secs(20)))
    }

    /// No network: connecting to a listening loopback port of this process fails in the
    /// sandbox and succeeds outside. Revert check: without `--net`, it connects.
    pub fn sandbox_has_no_network() {
        let Some(executor) = sandboxed(None) else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let Some(connect) = connect_command(port, dir.path()) else {
            eprintln!("skipped: neither python3 nor bash is installed");
            return;
        };
        let outside = run(&executor, connect.clone());
        assert_eq!(outside.stdout.text(), "connected\n");
        let inside = run(&executor, connect.isolation(IsolationLevel::Sandbox));
        assert_eq!(
            inside.code,
            Some(7),
            "{} {}",
            inside.stdout.text(),
            inside.stderr.text()
        );
    }

    /// The sockets of the machine and the session are out of reach: a listener in the session's
    /// runtime directory (`XDG_RUNTIME_DIR`, here outside the temporary and home directories)
    /// and, when this process may create one, a listener under `/run` accept a connection
    /// outside the sandbox and are not there inside it; the variables that name them are gone,
    /// and the links at the top of `/run` stay (review finding S8P3-ROBUST-01: a session bus
    /// under `/run/user` let a sandboxed command start processes outside it). Revert check:
    /// without the `tmpfs` on the runtime directories, the command connects.
    pub fn sandbox_hides_the_runtime_sockets() {
        let has_python = std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_ok_and(|output| output.status.success());
        if !has_python {
            eprintln!("skipped: python3 is not installed");
            return;
        }
        let home = outside_dir("home");
        let Some(executor) = sandboxed(Some(parent_env(home.path(), None))) else {
            return;
        };
        let session = outside_dir("xdg");
        let bus = session.path().join("bus");
        let mut listeners = vec![std::os::unix::net::UnixListener::bind(&bus).unwrap()];
        let mut sockets = vec![bus.clone()];
        let machine = PathBuf::from(format!("/run/reins-sandbox-test-{}", std::process::id()));
        let _cleanup = Removed(machine.clone());
        if std::fs::create_dir(&machine).is_ok() {
            let socket = machine.join("daemon.sock");
            listeners.push(std::os::unix::net::UnixListener::bind(&socket).unwrap());
            sockets.push(socket);
        } else {
            eprintln!("/run is not writable here: only the session's directory is checked");
        }
        let links: Vec<(String, String)> = std::fs::read_dir("/run")
            .map(|entries| {
                entries
                    .flatten()
                    .filter_map(|entry| {
                        let target = std::fs::read_link(entry.path()).ok()?;
                        Some((
                            entry.path().display().to_string(),
                            target.display().to_string(),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let script = format!(
            "import os,socket\n\
             for path in {sockets:?}:\n\
             \x20   client = socket.socket(socket.AF_UNIX)\n\
             \x20   try:\n\
             \x20       client.connect(path)\n\
             \x20       print('connected')\n\
             \x20   except OSError:\n\
             \x20       print('refused')\n\
             for name in ('XDG_RUNTIME_DIR', 'DBUS_SESSION_BUS_ADDRESS'):\n\
             \x20   print(name in os.environ)\n\
             for path in {paths:?}:\n\
             \x20   print(os.readlink(path))\n",
            sockets = sockets
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>(),
            paths = links.iter().map(|(path, _)| path).collect::<Vec<_>>(),
        );
        let workspace = tempfile::tempdir().unwrap();
        let command = Command::new(
            vec!["python3".to_owned(), "-c".to_owned(), script],
            workspace.path(),
        )
        .timeout(Duration::from_secs(30))
        .env("XDG_RUNTIME_DIR", &session.path().display().to_string())
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            &format!("unix:path={}", bus.display()),
        );
        let expected = |connected: &str, named: &str| -> Vec<String> {
            let mut lines = vec![connected.to_owned(); sockets.len()];
            lines.extend([named.to_owned(), named.to_owned()]);
            lines.extend(links.iter().map(|(_, target)| target.clone()));
            lines
        };
        let outside = run(
            &executor,
            command.clone().isolation(IsolationLevel::Process),
        );
        let lines: Vec<String> = outside.stdout.text().lines().map(str::to_owned).collect();
        assert_eq!(
            lines,
            expected("connected", "True"),
            "{}",
            outside.stderr.text()
        );
        let inside = run(&executor, command.isolation(IsolationLevel::Sandbox));
        let lines: Vec<String> = inside.stdout.text().lines().map(str::to_owned).collect();
        assert_eq!(
            lines,
            expected("refused", "False"),
            "{}",
            inside.stderr.text()
        );
        drop(listeners);
    }

    /// Removes a directory when dropped.
    struct Removed(PathBuf);

    impl Drop for Removed {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A child that starts a new session leaves the command's process group, which a group
    /// kill does not reach; in the sandbox it dies with the command all the same (its own PID
    /// namespace). Revert check: without `--pid`, it survives and writes its file.
    pub fn sandbox_kills_everything_on_exit() {
        let Some(executor) = sandboxed(None) else {
            return;
        };
        let has_setsid = std::process::Command::new("setsid")
            .arg("true")
            .status()
            .is_ok_and(|status| status.success());
        if !has_setsid {
            eprintln!("skipped: setsid is not installed");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let output = run(
            &executor,
            sh(
                "setsid sh -c 'sleep 1; touch survived' >/dev/null 2>&1 & sleep 0.3",
                dir.path(),
            ),
        );
        assert!(output.success(), "{}", output.stderr.text());
        std::thread::sleep(Duration::from_millis(2500));
        assert!(!dir.path().join("survived").exists());
    }

    /// The command runs with no capability in any set, `no_new_privs` and a fresh `/proc` of
    /// its own PID namespace; it cannot make the file system writable again. Revert check:
    /// without dropping the capabilities, the remount succeeds.
    pub fn sandbox_drops_every_privilege() {
        let Some(executor) = sandboxed(None) else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let output = run(
            &executor,
            sh(
                "grep -E '^(CapInh|CapPrm|CapEff|CapBnd|CapAmb|NoNewPrivs):' /proc/self/status; \
                 ls /proc | grep -c '^[0-9]'; \
                 if mount -o remount,rw / 2>/dev/null; then echo remounted; else echo refused; fi; \
                 if mount -t tmpfs none /mnt 2>/dev/null; then echo mounted; else echo refused; fi",
                dir.path(),
            ),
        );
        let text = output.stdout.text();
        let fields: BTreeMap<&str, &str> = text
            .lines()
            .filter_map(|line| line.split_once(':'))
            .map(|(name, value)| (name, value.trim()))
            .collect();
        for set in ["CapInh", "CapPrm", "CapEff", "CapBnd", "CapAmb"] {
            assert_eq!(fields.get(set), Some(&"0000000000000000"), "{set}: {text}");
        }
        assert_eq!(fields.get("NoNewPrivs"), Some(&"1"), "{text}");
        let rest: Vec<&str> = text.lines().filter(|line| !line.contains(':')).collect();
        // Only the processes of the sandbox's own PID namespace: sh, grep... at most a few.
        let processes: usize = rest[0].parse().unwrap();
        assert!(processes <= 4, "{text}");
        assert_eq!(rest[1..], ["refused", "refused"], "{text}");
    }

    /// Mounts that lie under other mounts, as systemd's automount points do, are no obstacle: the
    /// first test of this file passes in a mount namespace that has them. Revert check: with every
    /// line of `mountinfo` remounted by its path, the kernel refuses the setup.
    pub fn a_mount_on_top_of_another_does_not_stop_the_sandbox() {
        const INNER: &str = "REINS_TEST_STACKED_MOUNTS";
        if sandboxed(None).is_none() || std::env::var_os(INNER).is_some() {
            return;
        }
        let dir = outside_dir("stacked");
        // `stack` gets a second mount on top, with flags the kernel locks; `cover` hides a mount
        // below it.
        let script = r#"
            set -e
            mkdir -p "$1/stack" "$1/cover/below"
            mount -t tmpfs under "$1/stack"
            mount -t tmpfs -o nosuid,nodev,noexec top "$1/stack"
            mount -t tmpfs below "$1/cover/below"
            mount -t tmpfs -o nosuid,nodev,noexec cover "$1/cover"
            exec "$2" --exact sandbox_cannot_write_outside_the_workspace
        "#;
        let output = std::process::Command::new("unshare")
            .args(["--user", "--map-root-user", "--mount", "--", "sh", "-c"])
            .args([script, "sh"])
            .arg(dir.path())
            .arg(launcher())
            .env(INNER, "1")
            .env("REINS_REQUIRE_SANDBOX", "1")
            .output()
            .expect("unshare runs");
        let said = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && said.contains("1 passed"),
            "{said}{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// A machine where a step of the setup fails does not offer `sandbox`: here the home
    /// directory is a regular file, so its tmpfs cannot be mounted. `available` lacks it, the
    /// probe says why, and a sandboxed command fails with `isolation_unavailable` without
    /// running. Revert check: with the probe's verdict ignored, `sandbox` is listed.
    pub fn the_probe_fails_closed_when_a_mount_fails() {
        let dir = outside_dir("probe");
        let home = dir.path().join("home-is-a-file");
        std::fs::write(&home, b"").unwrap();
        let executor = executor_with(Some(parent_env(&home, None)));
        assert!(!block_on(executor.sandbox_available()));
        assert_eq!(
            block_on(executor.available()),
            [IsolationLevel::None, IsolationLevel::Process]
        );
        let problem = block_on(executor.sandbox_problem()).unwrap();
        // Where the machine refuses user namespaces, the setup fails before it gets to the mount.
        assert!(
            ["home directory", "user namespace", "unshare:"]
                .iter()
                .any(|reason| problem.contains(reason)),
            "{problem}"
        );
        let workspace = tempfile::tempdir().unwrap();
        let error = block_on(executor.run(sh("touch ran", workspace.path()), &CancelToken::new()))
            .unwrap_err();
        assert_eq!(
            error,
            ExecError::IsolationUnavailable(IsolationLevel::Sandbox)
        );
        let object = error.into_tool_error("exec.run");
        assert_eq!(object.code, reins_protocol::ErrorCode::IsolationUnavailable);
        let data = object.data.unwrap();
        assert_eq!(data["reason"], "machine");
        assert_eq!(data["tool"], "exec.run");
        assert_eq!(data["isolation"], "sandbox");
        assert!(!workspace.path().join("ran").exists());
        // The probe leaves no scratch directory behind.
        assert!(std::fs::read_dir(std::env::temp_dir())
            .unwrap()
            .flatten()
            .all(|entry| !entry
                .file_name()
                .to_string_lossy()
                .starts_with(&format!("reins-sandbox-probe-{}-", std::process::id()))));
    }

    /// A program whose working directory the sandbox hides (here a project below the home
    /// directory) does not run, because a command belongs in its directory; with
    /// `Sandbox::any_directory`, for a worker that only inherited it, it starts in `/`. A
    /// directory the sandbox shows is kept either way.
    pub fn a_hidden_working_directory_is_an_error_unless_any_will_do() {
        if sandboxed(None).is_none() {
            return;
        }
        let home = outside_dir("home");
        let hidden = home.path().join("project");
        std::fs::create_dir(&hidden).unwrap();
        let (shown, tmp) = (outside_dir("shown"), outside_dir("tmp"));
        let unshare = std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .map(|dir| dir.join("unshare"))
            .find(|path| path.is_file())
            .expect("unshare is on the PATH");
        let pwd = |cwd: &Path, any_directory: bool| {
            let how = Launch::new(Limits::default()).sandbox(Sandbox {
                unshare: unshare.clone(),
                writable: Vec::new(),
                home: Some(home.path().to_owned()),
                tmp: tmp.path().to_owned(),
                any_directory,
            });
            let output = std::process::Command::new(launcher())
                .args(how.args())
                .args(["sh", "-c", "pwd -P"])
                .current_dir(cwd)
                .output()
                .unwrap();
            (
                output.status.code(),
                String::from_utf8(output.stdout).unwrap(),
                String::from_utf8(output.stderr).unwrap(),
            )
        };
        let (code, said, why) = pwd(&hidden, false);
        assert_eq!((code, said.as_str()), (Some(SETUP_FAILED), ""), "{why}");
        assert!(why.contains("cannot enter the working directory"), "{why}");
        assert_eq!(
            pwd(&hidden, true),
            (Some(0), "/\n".to_owned(), String::new())
        );
        let kept = format!("{}\n", shown.path().canonicalize().unwrap().display());
        for any in [false, true] {
            let (code, said, why) = pwd(shown.path(), any);
            assert_eq!((code, &said), (Some(0), &kept), "{why}");
        }
    }

    /// An `unshare` that exists but cannot create namespaces counts as unavailable too.
    pub fn a_failing_unshare_means_no_sandbox() {
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("fake-unshare");
        std::fs::write(&fake, "#!/bin/sh\nexit 1\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let executor = Executor::with_config(ExecConfig {
            launcher: Some(launcher()),
            unshare: fake,
            ..ExecConfig::default()
        })
        .unwrap();
        assert!(!block_on(executor.sandbox_available()));
        let missing = Executor::with_config(ExecConfig {
            launcher: Some(launcher()),
            unshare: PathBuf::from("/nonexistent/reins/unshare"),
            ..ExecConfig::default()
        })
        .unwrap();
        assert!(!block_on(missing.sandbox_available()));
        assert!(block_on(missing.sandbox_problem())
            .unwrap()
            .contains("not on the PATH"));
    }

    /// The executor's tools report the levels at which the executor contains their commands:
    /// unknown (the engine's machine levels) before the probe, then what it found.
    pub fn executor_tools_are_contained_at_the_probed_levels() {
        let executor = Arc::new(executor_with(None));
        let tool = ExecTool::new(executor.clone(), vec![ExecRule::prefix(&["sh"])]);
        assert_eq!(tool.contained(), None);
        let available = block_on(executor.available());
        assert_eq!(tool.contained(), Some(available.clone()));
        assert_eq!(executor.contained(), Some(available));
        let plain = Arc::new(Executor::new());
        let tool = ExecTool::new(plain, Vec::new());
        assert_eq!(
            tool.contained(),
            Some(vec![IsolationLevel::None, IsolationLevel::Process])
        );
    }

    /// The first argument of this binary as the first process of a PID namespace, and of one in it
    /// that has the `/proc` of the first (`unshare --pid` without `--mount-proc`).
    pub const NAMESPACE: &str = "--test-namespace";
    pub const INNER: &str = "--test-inner-namespace";

    /// Where `/proc` shows the processes of another namespace, their IDs are not signalled: they
    /// are those of others here. Revert check: without the look at `/proc/self`, eight of the
    /// others are killed, and the program is not told.
    pub fn processes_of_another_namespace_in_proc_are_not_signalled() {
        if sandboxed(None).is_none() {
            return;
        }
        let status = std::process::Command::new("unshare")
            .args(["--user", "--map-root-user", "--mount-proc"])
            .args(["--pid", "--fork", "--kill-child"])
            .arg(launcher())
            .arg(NAMESPACE)
            .status()
            .unwrap();
        assert!(status.success(), "{status}");
    }

    fn said(lines: &mut impl BufRead) -> String {
        let mut line = String::new();
        lines.read_line(&mut line).unwrap();
        line.trim().to_owned()
    }

    /// Process IDs count from 1 in each namespace: 2 has the children 3 to 10 here.
    pub fn in_a_namespace() -> ! {
        let script = "for i in 1 2 3 4 5 6 7 8; do sleep 60 & done; echo ready; wait";
        let mut parent = std::process::Command::new("sh")
            .args(["-c", script])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        assert_eq!(parent.id(), 2);
        let mut lines = BufReader::new(parent.stdout.take().unwrap());
        assert_eq!(said(&mut lines), "ready");
        let status = std::process::Command::new("unshare")
            .args(["--pid", "--fork", "--kill-child"])
            .arg(launcher())
            .arg(INNER)
            .status()
            .unwrap();
        std::process::exit(status.code().unwrap_or(1))
    }

    pub fn in_an_inner_namespace() -> ! {
        let sleep = |_| std::process::Command::new("sleep").arg("60").spawn();
        let mut others: Vec<_> = (0..20).map(sleep).map(Result::unwrap).collect();
        assert_eq!((others[0].id(), others[19].id()), (2, 21));
        end_descendants(2);
        others.retain_mut(|other| other.try_wait().unwrap().is_none());
        assert_eq!(others.len(), 20, "others were killed");
        // The whole group gets the signal instead.
        let script = "trap 'echo told; exit' TERM; echo ready
            i=0; while [ $i -lt 500 ]; do sleep 0.01; i=$((i+1)); done; echo not told";
        let mut program = std::process::Command::new(launcher())
            .args(Launch::new(Limits::default()).args())
            .args(["sh", "-c", script])
            .stdout(Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(program.stdout.take().unwrap());
        assert_eq!(said(&mut lines), "ready");
        terminate_program(program.id());
        assert_eq!(said(&mut lines), "told");
        std::process::exit(0)
    }
}
