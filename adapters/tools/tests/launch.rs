//! The resident launcher (specification section 10.12, level `process`): what it guarantees
//! about the processes it starts. This binary is its own launcher (see `launcher/mod.rs`).

mod launcher;

use launcher::Test;

fn main() -> std::process::ExitCode {
    reins_tools::launch::dispatch();
    launcher::run(TESTS)
}

#[cfg(unix)]
const TESTS: &[Test] = &[
    #[cfg(target_os = "linux")]
    Test {
        name: "a_launched_group_dies_with_its_parent",
        run: unix::a_launched_group_dies_with_its_parent,
    },
    #[cfg(target_os = "linux")]
    Test {
        name: "an_executor_command_dies_with_its_parent",
        run: unix::an_executor_command_dies_with_its_parent,
    },
    #[cfg(target_os = "linux")]
    Test {
        name: "limits_are_applied_before_the_program_runs",
        run: unix::limits_are_applied_before_the_program_runs,
    },
    Test {
        name: "exit_codes_and_signals_are_forwarded",
        run: unix::exit_codes_and_signals_are_forwarded,
    },
    #[cfg(target_os = "linux")]
    Test {
        name: "core_dumps_are_disabled",
        run: unix::core_dumps_are_disabled,
    },
    #[cfg(target_os = "linux")]
    Test {
        name: "leftovers_of_the_group_die_when_the_program_exits",
        run: unix::leftovers_of_the_group_die_when_the_program_exits,
    },
    Test {
        name: "the_launcher_refuses_a_parent_that_is_already_gone",
        run: unix::the_launcher_refuses_a_parent_that_is_already_gone,
    },
    #[cfg(target_os = "linux")]
    Test {
        name: "the_launcher_leads_its_own_process_group",
        run: unix::the_launcher_leads_its_own_process_group,
    },
    #[cfg(target_os = "linux")]
    Test {
        name: "children_in_a_new_session_die_when_the_command_ends",
        run: unix::children_in_a_new_session_die_when_the_command_ends,
    },
    #[cfg(target_os = "linux")]
    Test {
        name: "children_in_a_new_session_die_at_the_deadline",
        run: unix::children_in_a_new_session_die_at_the_deadline,
    },
    #[cfg(target_os = "linux")]
    Test {
        name: "children_in_a_new_session_die_when_the_caller_gives_up",
        run: unix::children_in_a_new_session_die_when_the_caller_gives_up,
    },
    #[cfg(target_os = "linux")]
    Test {
        name: "children_in_a_new_session_die_with_a_started_program",
        run: unix::children_in_a_new_session_die_with_a_started_program,
    },
    #[cfg(target_os = "linux")]
    Test {
        name: "children_in_a_new_session_die_with_the_parent",
        run: unix::children_in_a_new_session_die_with_the_parent,
    },
    Test {
        name: "limits_need_a_launcher_and_their_bounds",
        run: unix::limits_need_a_launcher_and_their_bounds,
    },
    // A program without a launcher.
    #[cfg(target_os = "linux")]
    Test {
        name: "a_program_that_starts_others_all_the_time_leaves_none",
        run: unix::a_program_that_starts_others_all_the_time_leaves_none,
    },
    #[cfg(target_os = "linux")]
    Test {
        name: "a_child_that_was_stopped_ends_when_its_parent_has_left",
        run: unix::a_child_that_was_stopped_ends_when_its_parent_has_left,
    },
];

#[cfg(not(unix))]
const TESTS: &[Test] = &[];

#[cfg(unix)]
mod unix {
    #[cfg(target_os = "linux")]
    use std::io::BufRead;
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::path::Path;
    use std::process::{Command, Stdio};
    #[cfg(target_os = "linux")]
    use std::time::Duration;

    use reins_core::call::CancelToken;
    #[cfg(target_os = "linux")]
    use reins_tools::launch::end_descendants;
    use reins_tools::launch::{Launch, Limits};
    use reins_tools::{ExecConfig, Executor};

    #[cfg(target_os = "linux")]
    use super::launcher::{self, eventually, read_pid};
    use super::launcher::{block_on, launcher};

    fn sh(script: &str) -> [String; 3] {
        ["sh".to_owned(), "-c".to_owned(), script.to_owned()]
    }

    /// The launcher started directly by this process (its parent), in a group of its own.
    fn launch(limits: Limits, dir: &Path, argv: &[String]) -> Command {
        let mut command = Command::new(launcher());
        command
            .args(Launch::new(limits).args())
            .args(argv)
            .current_dir(dir)
            .stdin(Stdio::null())
            .process_group(0);
        command
    }

    fn executor(limits: Limits) -> Executor {
        Executor::with_config(ExecConfig {
            launcher: Some(launcher()),
            limits,
            ..ExecConfig::default()
        })
        .expect("an executor with a launcher")
    }

    /// Start `<this binary> --test-parent <args>` in `dir`, which writes the process IDs of
    /// its programs to `bg` and `fg`; kill it with SIGKILL once they are written and return
    /// those IDs and whether both ended within 2 s (the launcher polls every 100 ms).
    #[cfg(target_os = "linux")]
    fn kill_the_parent(dir: &Path, args: &[&str]) -> (i32, i32, bool) {
        let mut parent = Command::new(launcher())
            .arg(launcher::PARENT)
            .args(args)
            .current_dir(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .expect("the parent helper starts");
        let (bg, fg) = (dir.join("bg"), dir.join("fg"));
        assert!(
            eventually(Duration::from_secs(20), || read_pid(&bg).is_some()
                && read_pid(&fg).is_some()),
            "the program did not start"
        );
        let (bg, fg) = (read_pid(&bg).unwrap(), read_pid(&fg).unwrap());
        assert!(!launcher::ended(bg) && !launcher::ended(fg));
        parent.kill().unwrap();
        parent.wait().unwrap();
        let gone = eventually(Duration::from_secs(2), || {
            launcher::ended(bg) && launcher::ended(fg)
        });
        if !gone {
            launcher::kill(bg);
            launcher::kill(fg);
        }
        (bg, fg, gone)
    }

    /// `sh -c 'sleep 600 & ...; exec sleep 600'` under a launcher whose parent is killed with
    /// SIGKILL: the program and its background child both end. Revert check: without the
    /// parent poll, both sleeps survive.
    #[cfg(target_os = "linux")]
    pub fn a_launched_group_dies_with_its_parent() {
        let dir = tempfile::tempdir().unwrap();
        let mut args = vec!["launch"];
        let script = sh("sleep 600 & echo $! > bg; echo $$ > fg; exec sleep 600");
        args.extend(script.iter().map(String::as_str));
        let (bg, fg, gone) = kill_the_parent(dir.path(), &args);
        assert!(gone, "{bg} or {fg} outlived the launcher's parent");
    }

    /// The same through the executor: a command of an executor whose process is killed ends,
    /// background children included.
    #[cfg(target_os = "linux")]
    pub fn an_executor_command_dies_with_its_parent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_string_lossy().into_owned();
        let (bg, fg, gone) = kill_the_parent(
            dir.path(),
            &[
                "executor",
                &path,
                "sleep 600 & echo $! > bg; echo $$ > fg; exec sleep 600",
            ],
        );
        assert!(gone, "{bg} or {fg} outlived the executor's process");
    }

    #[cfg(target_os = "linux")]
    fn limit_line<'a>(limits: &'a str, name: &str) -> (&'a str, &'a str) {
        let line = limits
            .lines()
            .find(|line| line.starts_with(name))
            .unwrap_or_else(|| panic!("no {name} in {limits}"));
        let mut fields = line[name.len()..].split_whitespace();
        (fields.next().unwrap(), fields.next().unwrap())
    }

    /// The core limit the launcher sets: 1, or 0 where the tests run below a hard limit of 0 that
    /// they may not raise.
    #[cfg(target_os = "linux")]
    fn core_limit() -> &'static str {
        let allowed = Command::new("sh")
            .args(["-c", "ulimit -c 1 2>/dev/null"])
            .status()
            .unwrap();
        if allowed.success() {
            "1"
        } else {
            "0"
        }
    }

    /// The limits are those of the program from its first instruction: `/proc/self/limits` of
    /// the program itself shows them as soft and hard limits, and a write past `file_size_mb`
    /// fails. Revert check: without the exec stage's `apply`, the limits are unlimited.
    #[cfg(target_os = "linux")]
    pub fn limits_are_applied_before_the_program_runs() {
        let dir = tempfile::tempdir().unwrap();
        let mut limits = Limits::default();
        limits.set("open_files", 64).unwrap();
        limits.set("cpu_seconds", 600).unwrap();
        limits.set("file_size_mb", 1).unwrap();
        limits.set("memory_mb", 4096).unwrap();
        let executor = executor(limits);
        let output = block_on(executor.run(
            reins_tools::Command::new(
                vec!["cat".to_owned(), "/proc/self/limits".to_owned()],
                dir.path(),
            ),
            &CancelToken::new(),
        ))
        .unwrap();
        assert!(output.success(), "{}", output.stderr.text());
        let text = output.stdout.text();
        assert_eq!(limit_line(&text, "Max open files"), ("64", "64"));
        assert_eq!(limit_line(&text, "Max cpu time"), ("600", "600"));
        assert_eq!(limit_line(&text, "Max file size"), ("1048576", "1048576"));
        assert_eq!(
            limit_line(&text, "Max address space"),
            ("4294967296", "4294967296")
        );
        let core = core_limit();
        assert_eq!(limit_line(&text, "Max core file size"), (core, core));
        // The limit bites: a 2 MiB write stops at 1 MiB.
        let output = block_on(executor.run(
            reins_tools::Command::new(sh("head -c 2097152 /dev/zero > big").to_vec(), dir.path()),
            &CancelToken::new(),
        ))
        .unwrap();
        assert!(!output.success());
        assert!(std::fs::metadata(dir.path().join("big")).unwrap().len() <= 1 << 20);
        // Directly through the launcher, with the same limits.
        let output = launch(limits, dir.path(), &sh("ulimit -n"))
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "64");
    }

    /// The program's exit code, or the signal that ended it, is the launcher's, so callers see
    /// the program's own status, with limits (through the exec stage) or without. Revert check:
    /// without the signal raised again, a signal becomes exit code 128 + n.
    pub fn exit_codes_and_signals_are_forwarded() {
        let dir = tempfile::tempdir().unwrap();
        let mut limited = Limits::default();
        limited.set("open_files", 256).unwrap();
        for limits in [Limits::default(), limited] {
            let status = |script: &str| launch(limits, dir.path(), &sh(script)).status().unwrap();
            assert_eq!(status("exit 0").code(), Some(0));
            assert_eq!(status("exit 3").code(), Some(3));
            assert_eq!(status("exit 255").code(), Some(255));
            for signal in [15, 9, 11, 6] {
                let status = status(&format!("kill -{signal} $$"));
                assert_eq!(status.signal(), Some(signal), "{status:?}");
                assert_eq!(status.code(), None);
            }
            // A program that does not exist: 127, as a shell says.
            let status = launch(
                limits,
                dir.path(),
                &["/nonexistent/reins-program".to_owned()],
            )
            .status()
            .unwrap();
            assert_eq!(status.code(), Some(127));
        }
        // The executor reports the program's signal.
        let output = block_on(executor(Limits::default()).run(
            reins_tools::Command::new(sh("kill -TERM $$").to_vec(), dir.path()),
            &CancelToken::new(),
        ))
        .unwrap();
        assert_eq!((output.code, output.signal), (None, Some(15)));
    }

    /// Core dumps are disabled even when the caller allows them: the launcher sets the soft and
    /// hard `RLIMIT_CORE` to 1 (see [`core_limit`]), so a crashing program neither leaves a core file nor is piped to
    /// the handler `core_pattern` may name. Revert checks: without that, the program inherits
    /// this process's limit and the crash dumps core; with 0, it dumps core where `core_pattern`
    /// is a pipe (Ubuntu's default).
    #[cfg(target_os = "linux")]
    pub fn core_dumps_are_disabled() {
        use rustix::process::{getrlimit, setrlimit, Resource, Rlimit};
        let dir = tempfile::tempdir().unwrap();
        let mut allowed = getrlimit(Resource::Core);
        allowed.current = allowed.maximum;
        let _ = setrlimit(Resource::Core, allowed);
        let output = launch(
            Limits::default(),
            dir.path(),
            &["cat".into(), "/proc/self/limits".into()],
        )
        .output()
        .unwrap();
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        let core = core_limit();
        assert_eq!(limit_line(&text, "Max core file size"), (core, core));
        let status = launch(Limits::default(), dir.path(), &sh("kill -SEGV $$"))
            .status()
            .unwrap();
        assert_eq!(status.signal(), Some(11));
        assert!(!status.core_dumped(), "{status:?}");
        let cores: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name())
            .collect();
        assert!(cores.is_empty(), "{cores:?}");
        let _ = setrlimit(
            Resource::Core,
            Rlimit {
                current: Some(0),
                maximum: allowed.maximum,
            },
        );
    }

    /// When the program exits, the launcher kills what is left of its group before it exits
    /// itself, so a background child does not outlive it even when the caller does not kill
    /// the group. Revert check: without `end_leftovers`, the background sleep survives.
    #[cfg(target_os = "linux")]
    pub fn leftovers_of_the_group_die_when_the_program_exits() {
        let dir = tempfile::tempdir().unwrap();
        let status = launch(
            Limits::default(),
            dir.path(),
            &sh("sleep 600 >/dev/null 2>&1 & echo $! > bg"),
        )
        .status()
        .unwrap();
        assert_eq!(status.code(), Some(0));
        let bg = read_pid(&dir.path().join("bg")).unwrap();
        let gone = eventually(Duration::from_millis(500), || launcher::ended(bg));
        if !gone {
            launcher::kill(bg);
        }
        assert!(gone, "the background child {bg} outlived the launcher");
    }

    /// Whether `setsid(1)` is there; the session tests are skipped without it.
    #[cfg(target_os = "linux")]
    fn has_setsid() -> bool {
        let found = Command::new("setsid")
            .arg("true")
            .status()
            .is_ok_and(|status| status.success());
        if !found {
            eprintln!("setsid is not installed; skipping");
        }
        found
    }

    /// Whether the process whose ID a script wrote to `file` ends within `limit`; it is killed
    /// when it does not, so that a failed test leaves nothing behind.
    #[cfg(target_os = "linux")]
    fn ends_within(file: &Path, limit: Duration) -> (i32, bool) {
        assert!(
            eventually(Duration::from_secs(20), || read_pid(file).is_some()),
            "{} was not written",
            file.display()
        );
        let pid = read_pid(file).unwrap();
        let gone = eventually(limit, || launcher::ended(pid));
        if !gone {
            launcher::kill(pid);
        }
        (pid, gone)
    }

    /// Phase-3 leftover, closed: a child that starts a new session leaves the command's process
    /// group, but on Linux the launcher is a child subreaper, so once its parent (the command)
    /// has ended the child is the launcher's, which kills it before it exits. Revert check:
    /// without `set_child_subreaper` the child is reparented to init and outlives the command.
    #[cfg(target_os = "linux")]
    pub fn children_in_a_new_session_die_when_the_command_ends() {
        if !has_setsid() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let output = block_on(
            executor(Limits::default()).run(
                reins_tools::Command::new(
                    // The pause lets the child leave the group before the command ends.
                    sh(
                        "setsid sh -c 'echo $$ > session; exec sleep 600' >/dev/null 2>&1 & \
                    sleep 0.3",
                    )
                    .to_vec(),
                    dir.path(),
                )
                .timeout(Duration::from_secs(20)),
                &CancelToken::new(),
            ),
        )
        .unwrap();
        assert!(output.success(), "{}", output.stderr.text());
        let (pid, gone) = ends_within(&dir.path().join("session"), Duration::from_secs(2));
        assert!(
            gone,
            "the child in a new session {pid} outlived the command"
        );
        // Directly through the launcher, too.
        let status = launch(
            Limits::default(),
            dir.path(),
            &sh("setsid sh -c 'echo $$ > direct; exec sleep 600' >/dev/null 2>&1 & sleep 0.3"),
        )
        .status()
        .unwrap();
        assert_eq!(status.code(), Some(0));
        let (pid, gone) = ends_within(&dir.path().join("direct"), Duration::from_secs(2));
        assert!(
            gone,
            "the child in a new session {pid} outlived the launcher"
        );
    }

    /// At the deadline the command is still running and so is its child in a new session; the
    /// executor has every descendant of the launcher killed before it kills the group. Revert
    /// check: without that call (`end_descendants` in `Executor::run`), the group kill ends the
    /// launcher and the child is reparented to init and survives.
    #[cfg(target_os = "linux")]
    pub fn children_in_a_new_session_die_at_the_deadline() {
        if !has_setsid() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let output = block_on(
            executor(Limits::default()).run(
                reins_tools::Command::new(
                    sh(
                        "setsid sh -c 'echo $$ > session; exec sleep 600' >/dev/null 2>&1 & \
                    exec sleep 600",
                    )
                    .to_vec(),
                    dir.path(),
                )
                .timeout(Duration::from_millis(1500)),
                &CancelToken::new(),
            ),
        )
        .unwrap();
        assert!(output.timed_out, "{output:?}");
        let (pid, gone) = ends_within(&dir.path().join("session"), Duration::from_secs(2));
        assert!(
            gone,
            "the child in a new session {pid} outlived the deadline"
        );
        // Cancellation takes the same path.
        let cancel = CancelToken::new();
        let trigger = cancel.clone();
        let session = dir.path().join("cancelled");
        let executor = executor(Limits::default());
        let output = block_on(async {
            let run = executor.run(
                reins_tools::Command::new(
                    sh(
                        "setsid sh -c 'echo $$ > cancelled; exec sleep 600' >/dev/null 2>&1 & \
                        exec sleep 600",
                    )
                    .to_vec(),
                    dir.path(),
                )
                .timeout(Duration::from_secs(60)),
                &cancel,
            );
            let stop = async {
                while read_pid(&session).is_none() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                trigger.cancel();
            };
            tokio::join!(run, stop).0
        });
        assert!(output.is_err(), "{output:?}");
        let (pid, gone) = ends_within(&session, Duration::from_secs(2));
        assert!(
            gone,
            "the child in a new session {pid} outlived the cancellation"
        );
    }

    /// A caller that goes away while the command runs (its future is dropped) takes the
    /// command's descendants with it, as the deadline does.
    #[cfg(target_os = "linux")]
    pub fn children_in_a_new_session_die_when_the_caller_gives_up() {
        if !has_setsid() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("session");
        let (executor, cancel) = (executor(Limits::default()), CancelToken::new());
        let script = "setsid sh -c 'echo $$ > session; exec sleep 600' >/dev/null 2>&1 & \
                      exec sleep 600";
        block_on(async {
            let command = reins_tools::Command::new(sh(script).to_vec(), dir.path())
                .timeout(Duration::from_secs(60));
            let started = async {
                while read_pid(&session).is_none() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            };
            tokio::select! {
                output = executor.run(command, &cancel) => panic!("{output:?}"),
                () = started => {}
            }
        });
        let (pid, gone) = ends_within(&session, Duration::from_secs(2));
        assert!(gone, "the child in a new session {pid} outlived the call");
    }

    /// However a program that stays is ended: by `SIGTERM`, which `sleep` obeys; by `SIGKILL`, since
    /// it was told to ignore the first (a program inherits that); or because it is dropped. Revert
    /// checks: when the launcher gets the `SIGTERM` too, it ends without its descendants and the
    /// child is reparented above it and survives; so it does after the `SIGKILL` without
    /// `end_descendants` in `Running::kill`. Without a launcher, only a program that still runs when
    /// it is killed takes the child along.
    #[cfg(target_os = "linux")]
    pub fn children_in_a_new_session_die_with_a_started_program() {
        if !has_setsid() {
            return;
        }
        let (launched, plain) = (executor(Limits::default()), Executor::new());
        for (executor, trap, dropped) in [
            (&launched, "", false),
            (&launched, "trap '' TERM;", false),
            (&launched, "", true),
            (&plain, "trap '' TERM;", false),
            (&plain, "", true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let session = dir.path().join("session");
            let script = format!(
                "{trap} setsid sh -c 'echo $$ > session; exec sleep 600' >/dev/null 2>&1 & \
                 exec sleep 600"
            );
            block_on(async {
                let command = reins_tools::Command::new(sh(&script).to_vec(), dir.path());
                let process = executor.start(command).await.unwrap();
                while read_pid(&session).is_none() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                if dropped {
                    drop(process);
                } else {
                    process.stop(Duration::from_millis(500)).await;
                }
            });
            let (pid, gone) = ends_within(&session, Duration::from_secs(2));
            assert!(
                gone,
                "the child in a new session {pid} outlived the program ({}, {trap:?}, {dropped})",
                if std::ptr::eq(executor, &launched) {
                    "launched"
                } else {
                    "plain"
                }
            );
        }
    }

    /// When the launcher's parent is killed, the launcher kills every descendant before its
    /// group, so a child in a new session dies too, even while its own parent still runs.
    /// Revert check: without `end_descendants` in the launcher's `kill_all`, it survives.
    #[cfg(target_os = "linux")]
    pub fn children_in_a_new_session_die_with_the_parent() {
        if !has_setsid() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let mut args = vec!["launch"];
        let script = sh(
            "setsid sh -c 'echo $$ > bg; exec sleep 600' >/dev/null 2>&1 & echo $$ > fg; \
             exec sleep 600",
        );
        args.extend(script.iter().map(String::as_str));
        let (bg, fg, gone) = kill_the_parent(dir.path(), &args);
        assert!(gone, "{bg} or {fg} outlived the launcher's parent");
    }

    /// A launcher whose parent is not the process its arguments name (the parent ended before
    /// the launcher started) starts nothing and exits with 125. Revert check: without the
    /// check, the program runs.
    pub fn the_launcher_refuses_a_parent_that_is_already_gone() {
        let dir = tempfile::tempdir().unwrap();
        let mut gone = Launch::new(Limits::default());
        // No process has this ID as this one's child: the parent it names is gone.
        gone.parent = std::process::id() + 1_000_000;
        let output = Command::new(launcher())
            .args(gone.args())
            .args(sh("touch ran"))
            .current_dir(dir.path())
            .process_group(0)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(125));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("has already ended"), "{stderr}");
        assert!(!dir.path().join("ran").exists());
    }

    /// The launcher leads a process group of its own even when its parent did not make one,
    /// so its group kill never reaches the parent's group. Revert check: without `setpgid`,
    /// the program is in this process's group.
    #[cfg(target_os = "linux")]
    pub fn the_launcher_leads_its_own_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let mut child = Command::new(launcher())
            .args(Launch::new(Limits::default()).args())
            .args(sh("cut -d' ' -f5 /proc/self/stat"))
            .current_dir(dir.path())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        std::io::BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let status = child.wait().unwrap();
        assert!(status.success());
        assert_eq!(line.trim(), child.id().to_string());
    }

    /// Limits without a launcher would be ignored, so they are refused; so are values out of
    /// bounds, naming the member.
    pub fn limits_need_a_launcher_and_their_bounds() {
        let mut limits = Limits::default();
        limits.set("open_files", 64).unwrap();
        let error = Executor::with_config(ExecConfig {
            limits,
            ..ExecConfig::default()
        })
        .unwrap_err();
        assert!(error.message.contains("launcher"), "{}", error.message);
        let error = Executor::with_config(ExecConfig {
            launcher: Some(launcher()),
            limits: Limits {
                cpu_seconds: Some(0),
                ..Limits::default()
            },
            ..ExecConfig::default()
        })
        .unwrap_err();
        assert!(
            error.message.contains("limits.cpu_seconds"),
            "{}",
            error.message
        );
    }

    /// Without a launcher nothing adopts the children of a process that has ended, so whoever starts
    /// others must be stopped before the first of them ends, and end after the last. The program
    /// and a child of it in a session of its own keep many processes running, each in a session of
    /// its own, and start another when the one they wait for ends. Revert checks: killed at once,
    /// or parents first, some survive.
    #[cfg(target_os = "linux")]
    pub fn a_program_that_starts_others_all_the_time_leaves_none() {
        if !has_setsid() {
            return;
        }
        let script = "\
            start() { setsid sleep 600 >/dev/null 2>&1 & echo $! >> $1; }
            echo $$ >> $1
            i=0; while [ $i -lt 20 ]; do start $1; i=$((i+1)); done
            while :; do start $1; touch $1.ready; wait $!; done";
        for dropped in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("start.sh"), script).unwrap();
            block_on(async {
                let program = sh("trap '' TERM; setsid sh start.sh inner & exec sh start.sh outer");
                let command = reins_tools::Command::new(program.to_vec(), dir.path());
                let process = Executor::new().start(command).await.unwrap();
                for who in ["inner", "outer"] {
                    while !dir.path().join(format!("{who}.ready")).exists() {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                }
                if dropped {
                    drop(process);
                } else {
                    process.stop(Duration::from_millis(100)).await;
                }
            });
            let started: Vec<i32> = ["inner", "outer"]
                .iter()
                .flat_map(|who| {
                    let pids = std::fs::read_to_string(dir.path().join(who)).unwrap();
                    pids.lines()
                        .map(|pid| pid.parse().unwrap())
                        .collect::<Vec<_>>()
                })
                .collect();
            let left = || started.iter().copied().filter(|&pid| !launcher::ended(pid));
            let gone = eventually(Duration::from_secs(2), || left().next().is_none());
            let left: Vec<i32> = left().collect();
            left.iter().copied().for_each(launcher::kill);
            assert!(gone, "{left:?} of {} outlived it", started.len());
        }
    }

    /// A server that ends by itself while its descendants are being stopped, as when its input was
    /// closed right before: its child, in a session of its own, has another parent then. Revert
    /// check: when only what still descends from the server is killed, the child stays stopped.
    #[cfg(target_os = "linux")]
    pub fn a_child_that_was_stopped_ends_when_its_parent_has_left() {
        if !has_setsid() {
            return;
        }
        for _ in 0..5 {
            let dir = tempfile::tempdir().unwrap();
            let mut server = Command::new(launcher())
                .args([launcher::PARENT, "leave", "setsid"])
                .args(sh("echo $$ > child; exec sleep 600"))
                .current_dir(dir.path())
                .spawn()
                .unwrap();
            let child = dir.path().join("child");
            assert!(eventually(Duration::from_secs(20), || read_pid(&child).is_some()));
            end_descendants(server.id());
            let (pid, gone) = ends_within(&child, Duration::from_secs(2));
            assert!(gone, "the child {pid} was stopped and stayed so");
            assert!(server.wait().unwrap().success(), "the server was killed");
        }
    }
}
