//! MCP servers started through the runtime's resident launcher (`reins_tools::launch`, protocol
//! section 10.12): the launcher's limits reach the server, and the server dies with the process
//! that started it however that process ended. This binary is its own launcher, so `main` calls
//! `dispatch` first and runs a small sequential harness (`harness = false`).

mod support;

use std::process::ExitCode;

fn main() -> ExitCode {
    reins_tools::launch::dispatch();
    harness::run(TESTS)
}

struct Test {
    name: &'static str,
    run: fn(),
}

#[cfg(target_os = "linux")]
const TESTS: &[Test] = &[
    Test {
        name: "limits_reach_a_server_started_through_the_launcher",
        run: linux::limits_reach_a_server_started_through_the_launcher,
    },
    Test {
        name: "a_launched_server_dies_with_its_parent",
        run: linux::a_launched_server_dies_with_its_parent,
    },
    Test {
        name: "a_launched_server_that_exits_while_starting_says_how",
        run: linux::a_launched_server_that_exits_while_starting_says_how,
    },
    // What a server gets when it is stopped, and what is left of it.
    Test {
        name: "a_launched_server_that_is_told_to_end_has_time_to_save",
        run: linux::a_launched_server_that_is_told_to_end_has_time_to_save,
    },
    Test {
        name: "a_launched_server_that_is_killed_leaves_no_child",
        run: linux::a_launched_server_that_is_killed_leaves_no_child,
    },
];

#[cfg(not(target_os = "linux"))]
const TESTS: &[Test] = &[];

mod harness {
    use std::process::ExitCode;
    use std::time::Instant;

    use super::Test;

    /// The argument of the parent mode: `<binary> --mcp-parent <record dir>` starts the fixture
    /// server through the launcher (this binary), prints the server's process ID and waits
    /// until it is killed.
    pub const PARENT: &str = "--mcp-parent";

    /// Run the selected tests one after another; `cargo test` filters, `--exact`, `--skip` and
    /// `--list` are understood, other options ignored.
    pub fn run(tests: &[Test]) -> ExitCode {
        let args: Vec<String> = std::env::args().skip(1).collect();
        if args.first().map(String::as_str) == Some(PARENT) {
            #[cfg(target_os = "linux")]
            super::linux::parent(&args[1]);
        }
        let mut filters = Vec::new();
        let mut skips = Vec::new();
        let mut exact = false;
        let mut list = false;
        let mut rest = args.iter();
        while let Some(arg) = rest.next() {
            match arg.as_str() {
                "--exact" => exact = true,
                "--list" => list = true,
                "--skip" => skips.extend(rest.next().cloned()),
                "--test-threads" | "--color" | "--format" | "--logfile" | "-Z"
                | "--shuffle-seed" => {
                    rest.next();
                }
                option if option.starts_with('-') => {}
                filter => filters.push(filter.to_owned()),
            }
        }
        let selected: Vec<&Test> = tests
            .iter()
            .filter(|test| {
                let matches = |filter: &String| {
                    if exact {
                        test.name == filter
                    } else {
                        test.name.contains(filter.as_str())
                    }
                };
                (filters.is_empty() || filters.iter().any(matches))
                    && !skips.iter().any(|skip| test.name.contains(skip.as_str()))
            })
            .collect();
        if list {
            for test in &selected {
                println!("{}: test", test.name);
            }
            return ExitCode::SUCCESS;
        }
        println!("\nrunning {} tests", selected.len());
        let mut failed = Vec::new();
        for test in &selected {
            let started = Instant::now();
            let outcome = std::panic::catch_unwind(test.run);
            let verdict = if outcome.is_ok() { "ok" } else { "FAILED" };
            println!(
                "test {} ... {verdict} ({} ms)",
                test.name,
                started.elapsed().as_millis()
            );
            if outcome.is_err() {
                failed.push(test.name);
            }
        }
        println!(
            "\ntest result: {}. {} passed; {} failed; {} filtered out\n",
            if failed.is_empty() { "ok" } else { "FAILED" },
            selected.len() - failed.len(),
            failed.len(),
            tests.len() - selected.len()
        );
        if failed.is_empty() {
            ExitCode::SUCCESS
        } else {
            println!("failures:\n    {}\n", failed.join("\n    "));
            ExitCode::from(101)
        }
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::io::BufRead;
    use std::process::{Command, Stdio};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use reins_mcp::{Launcher, McpOptions, McpServer, ServerConfig};
    use reins_tools::launch::{end_descendants, terminate_program, Launch, Limits};
    use serde_json::{json, Value};

    use super::harness::PARENT;
    use crate::support;

    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a tokio runtime")
            .block_on(future)
    }

    /// The fixture server `fx`, recording in `dir`, started through this binary as launcher
    /// with `limits`; `extra` are more arguments of the fixture.
    fn launched(dir: &str, limits: Limits, extra: &[&str]) -> Arc<McpServer> {
        launched_with(dir, limits, extra, |_| {})
    }

    /// [`launched`] with other options.
    fn launched_with(
        dir: &str,
        limits: Limits,
        extra: &[&str],
        tweak: impl FnOnce(&mut McpOptions),
    ) -> Arc<McpServer> {
        let mut command = vec![
            json!("python3"),
            json!(support::fixture().to_str().unwrap()),
            json!("--record"),
            json!(dir),
        ];
        command.extend(extra.iter().map(|arg| json!(arg)));
        let config: ServerConfig = serde_json::from_value(json!({"command": command})).unwrap();
        let lines = Arc::new(Mutex::new(Vec::new()));
        let mut options: McpOptions = support::options(&lines);
        options.launcher = Some(Launcher {
            program: std::env::current_exe().unwrap(),
            args: Launch::new(limits).args(),
            terminate: Some(terminate_program),
            end_descendants: Some(end_descendants),
        });
        tweak(&mut options);
        McpServer::new("fx", config, options).unwrap()
    }

    /// What the fixture's `rlimit` tool answers: the limit of open files and its process ID.
    async fn rlimit(server: &Arc<McpServer>) -> Value {
        let value = support::invoke(&server.tool("rlimit").unwrap(), json!({}))
            .await
            .unwrap();
        serde_json::from_str(value["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    fn ended(pid: i32) -> bool {
        support::gone(pid as u32)
    }

    fn kill(pid: i32) {
        if let Some(pid) = rustix::process::Pid::from_raw(pid).filter(|pid| pid.as_raw_pid() > 1) {
            let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
        }
    }

    pub fn limits_reach_a_server_started_through_the_launcher() {
        if !support::python() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        block_on(async {
            let limits = Limits {
                open_files: Some(77),
                ..Limits::default()
            };
            let server = launched(dir.path().to_str().unwrap(), limits, &[]);
            server.start().await.unwrap();
            let answer = rlimit(&server).await;
            assert_eq!(answer["open_files"], json!([77, 77]), "{answer}");
            // The launcher stays resident: the process the adapter started is not the server.
            let launcher = server.pid().await.unwrap();
            assert_ne!(u64::from(launcher), answer["pid"].as_u64().unwrap());
            let server_pid = answer["pid"].as_i64().unwrap() as i32;
            server.stop().await;
            let deadline = Instant::now() + Duration::from_secs(5);
            while !ended(server_pid) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(ended(server_pid), "the server outlived stop");
        });
    }

    pub fn a_launched_server_that_exits_while_starting_says_how() {
        if !support::python() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        block_on(async {
            let dir = dir.path().to_str().unwrap();
            let server = launched(dir, Limits::default(), &["--no-such-option"]);
            let error = server.start().await.unwrap_err();
            let how = "exited during initialize (exit status: 2); ";
            assert!(error.message.contains(how), "{error}");
        });
    }

    pub fn a_launched_server_dies_with_its_parent() {
        if !support::python() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let mut parent = Command::new(std::env::current_exe().unwrap())
            .arg(PARENT)
            .arg(dir.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        std::io::BufReader::new(parent.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let server_pid: i32 = match line.trim().parse() {
            Ok(pid) => pid,
            Err(_) => {
                let _ = parent.kill();
                let _ = parent.wait();
                panic!("the parent did not report the server: {line:?}");
            }
        };
        assert!(!ended(server_pid));
        // SIGKILL: the parent gets no chance to stop anything.
        parent.kill().unwrap();
        parent.wait().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !ended(server_pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let survived = !ended(server_pid);
        if survived {
            kill(server_pid);
        }
        assert!(!survived, "the server outlived the process that started it");
    }

    /// The parent mode: start the fixture through the launcher, print the server's process ID
    /// and wait to be killed.
    pub fn parent(dir: &str) -> ! {
        block_on(async {
            // The server keeps running when its input closes and ignores SIGTERM: only the
            // launcher's kill of its group ends it.
            let server = launched(dir, Limits::default(), &["--linger", "--ignore-term"]);
            server.start().await.unwrap();
            let answer = rlimit(&server).await;
            println!("{}", answer["pid"]);
            std::future::pending::<()>().await;
        });
        unreachable!("the parent waits until it is killed")
    }

    /// The process ID of a child that the server started in a session of its own.
    async fn detached_child(server: &Arc<McpServer>) -> i32 {
        let tool = server.tool("spawn_child").unwrap();
        let value = support::invoke(&tool, json!({"detached": true}))
            .await
            .unwrap();
        let answer = value["content"][0]["text"].as_str().unwrap();
        let answer: Value = serde_json::from_str(answer).unwrap();
        answer["child"].as_i64().unwrap() as i32
    }

    /// Fail when `pid` runs on, and end it then.
    fn ends(pid: i32, what: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !ended(pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let survived = !ended(pid);
        if survived {
            kill(pid);
        }
        assert!(!survived, "{what} ran on");
    }

    /// The end of its input does not end this server; `SIGTERM` does, after it has saved its state.
    /// The launcher must not get that signal: it has no handler for it and ends at once, the adapter
    /// takes that for the end of the server, and kills what is left of its group.
    pub fn a_launched_server_that_is_told_to_end_has_time_to_save() {
        if !support::python() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().to_str().unwrap();
        let args = ["--linger", "--save-on-term"];
        let child = block_on(async {
            let server = launched_with(record, Limits::default(), &args, |options| {
                options.stop_ms = 2_000;
            });
            server.start().await.unwrap();
            let child = detached_child(&server).await;
            assert!(!ended(child));
            server.stop().await;
            child
        });
        ends(child, "the server's child in a session of its own");
        assert!(dir.path().join("saved").exists(), "the state was not saved");
    }

    /// A server that ignores both is killed, and so is one whose adapter goes away with its runtime:
    /// what it started in a session of its own goes first, while the launcher still has it.
    pub fn a_launched_server_that_is_killed_leaves_no_child() {
        if !support::python() {
            return;
        }
        for stopped in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let record = dir.path().to_str().unwrap();
            let args = ["--linger", "--ignore-term"];
            let (server, child) = block_on(async {
                let server = launched(record, Limits::default(), &args);
                server.start().await.unwrap();
                let child = detached_child(&server).await;
                assert!(!ended(child));
                let pid = rlimit(&server).await["pid"].as_i64().unwrap() as i32;
                if stopped {
                    server.stop().await;
                }
                (pid, child)
            });
            ends(child, "the server's child in a session of its own");
            ends(server, "the server");
        }
    }
}
