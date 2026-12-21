//! The `reins-runtime` binary as a subprocess: protocol on standard input and output only,
//! diagnostics on standard error only with `--log`, exit status 0 at the end of input and on
//! SIGTERM, 2 for bad arguments, 1 when it cannot be set up.

use std::process::Stdio;
use std::time::Duration;

use reins_protocol::codec::{self, Receiver};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

const WAIT: Duration = Duration::from_secs(20);

struct Process {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: Lines<BufReader<ChildStdout>>,
    seen: Vec<Value>,
}

impl Process {
    fn spawn(args: &[&str]) -> Process {
        let mut command = Command::new(env!("CARGO_BIN_EXE_reins-runtime"));
        command.args(args);
        Process::spawn_command(command)
    }

    fn spawn_command(mut command: Command) -> Process {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().unwrap()).lines();
        Process {
            child,
            stdin,
            stdout,
            seen: Vec::new(),
        }
    }

    async fn send(&mut self, message: Value) {
        let stdin = self.stdin.as_mut().unwrap();
        stdin
            .write_all(format!("{message}\n").as_bytes())
            .await
            .unwrap();
        stdin.flush().await.unwrap();
    }

    /// The next line of standard output, which must be a valid protocol message.
    async fn next(&mut self) -> Value {
        let line = tokio::time::timeout(WAIT, self.stdout.next_line())
            .await
            .expect("a line from the runtime")
            .unwrap()
            .expect("the output is open");
        let message = check(&line);
        self.seen.push(message.clone());
        message
    }

    async fn reply_to(&mut self, id: &str) -> Value {
        loop {
            let message = self.next().await;
            if message["id"] == id && message.get("op").is_none() {
                return message;
            }
        }
    }

    /// Close standard input, wait for the exit, and return the status code, the rest of
    /// standard output (checked) and standard error.
    async fn finish(mut self) -> (i32, Vec<Value>, String) {
        drop(self.stdin.take());
        self.wait().await
    }

    async fn wait(mut self) -> (i32, Vec<Value>, String) {
        let mut rest = Vec::new();
        while let Some(line) = tokio::time::timeout(WAIT, self.stdout.next_line())
            .await
            .expect("the output ends")
            .unwrap()
        {
            rest.push(check(&line));
        }
        let status = tokio::time::timeout(WAIT, self.child.wait())
            .await
            .expect("the runtime exits")
            .unwrap();
        let mut stderr = String::new();
        self.child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .await
            .unwrap();
        (status.code().unwrap_or(-1), rest, stderr)
    }
}

/// A line of standard output: a message the host can decode.
fn check(line: &str) -> Value {
    match codec::decode(line.as_bytes(), Receiver::Host) {
        Ok(Some(_)) => serde_json::from_str(line).unwrap(),
        other => panic!("not a protocol message: {line:?} ({:?})", other.err()),
    }
}

fn hello() -> Value {
    json!({"v": 1, "id": "h1", "op": "hello", "params": {
        "protocol": {"min": 1, "max": 1},
        "host": {"name": "test-host", "version": "0.0.1"},
        "capabilities": ["model", "tool", "finish", "fail"],
        "provides": {"controllers": [{"name": "ctl"}]},
    }})
}

fn start(run: &str) -> Value {
    json!({"v": 1, "id": "h2", "op": "start", "params": {
        "run": run,
        "task": {"input": {"goal": "test"}},
        "config": {"version": 1, "controller": {"kind": "host", "name": "ctl"}},
    }})
}

/// hello, start, one decide, result: the run completes.
async fn one_run(process: &mut Process) {
    process.send(hello()).await;
    let reply = process.reply_to("h1").await;
    assert_eq!(reply["result"]["protocol"], 1);
    process.send(start("r1")).await;
    let decide = loop {
        let message = process.next().await;
        if message["op"] == "decide" {
            break message;
        }
    };
    assert_eq!(decide["id"], "r1/0");
    process
        .send(json!({"v": 1, "id": decide["id"], "state": {}, "action": {"type": "finish", "output": "done"}}))
        .await;
    process
        .send(
            json!({"v": 1, "id": "h3", "op": "result", "params": {"run": "r1", "wait_ms": 10000}}),
        )
        .await;
    let result = process.reply_to("h3").await;
    assert_eq!(result["result"]["status"], "completed", "{result}");
    assert_eq!(result["result"]["output"], "done");
}

#[tokio::test]
async fn the_binary_serves_one_host_on_standard_input_and_output() {
    let mut process = Process::spawn(&[]);
    one_run(&mut process).await;
    let (code, rest, stderr) = process.finish().await;
    assert_eq!(code, 0);
    assert!(rest.is_empty(), "{rest:?}");
    assert_eq!(stderr, "", "nothing on standard error without --log");
}

/// Release test "run without a terminal": in a new session, so with no controlling terminal, and
/// with an empty environment (no `TERM`, `HOME` or `PATH`), the binary serves a host on its pipes
/// and writes nothing else.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn the_binary_needs_no_terminal_and_no_environment() {
    let setsid = ["/usr/bin/setsid", "/bin/setsid"]
        .into_iter()
        .find(|path| std::path::Path::new(path).is_file())
        .expect("setsid(1) of util-linux, to start the runtime in a new session");
    let mut command = Command::new(setsid);
    command.arg(env!("CARGO_BIN_EXE_reins-runtime")).env_clear();
    let mut process = Process::spawn_command(command);
    one_run(&mut process).await;
    // The runtime leads its own session and has no controlling terminal (tty_nr 0).
    let pid = process.child.id().unwrap();
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let fields: Vec<&str> = stat[stat.rfind(')').unwrap() + 2..].split(' ').collect();
    assert_eq!(fields[3], pid.to_string(), "session of {stat}");
    assert_eq!(fields[4], "0", "tty_nr of {stat}");
    let (code, rest, stderr) = process.finish().await;
    assert_eq!(code, 0);
    assert!(rest.is_empty(), "{rest:?}");
    assert_eq!(stderr, "");
}

#[tokio::test]
async fn with_log_diagnostics_go_to_standard_error() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let mut process = Process::spawn(&["--log", "--state-dir", state.to_str().unwrap()]);
    one_run(&mut process).await;
    let (code, rest, stderr) = process.finish().await;
    assert_eq!(code, 0);
    assert!(rest.is_empty(), "{rest:?}");
    assert!(
        stderr
            .lines()
            .all(|line| line.starts_with("reins-runtime: ")),
        "{stderr}"
    );
    assert!(stderr.contains("hello from test-host"), "{stderr}");
    assert!(stderr.contains("stopped"), "{stderr}");
    // A configured state directory stays.
    assert!(state.is_dir());
}

#[cfg(unix)]
#[tokio::test]
async fn sigterm_stops_the_binary_cleanly() {
    let mut process = Process::spawn(&[]);
    process.send(hello()).await;
    process.reply_to("h1").await;
    process.send(start("r1")).await;
    // A decide request is in flight when the signal arrives.
    loop {
        if process.next().await["op"] == "decide" {
            break;
        }
    }
    signal(&process, "-TERM");
    // Standard input stays open: the signal alone stops it.
    let stdin = process.stdin.take();
    let (code, rest, stderr) = process.wait().await;
    drop(stdin);
    assert_eq!(code, 0);
    // What is left is the cancel notification of the decide request it no longer needs.
    assert!(
        rest.iter().all(|message| message["op"] == "cancel"),
        "{rest:?}"
    );
    assert_eq!(stderr, "");
}

#[tokio::test]
async fn bad_arguments_exit_with_2_and_help_and_version_with_0() {
    let (code, rest, stderr) = Process::spawn(&["--no-such-flag"]).finish().await;
    assert_eq!(code, 2);
    assert!(rest.is_empty());
    assert!(stderr.contains("unknown argument"), "{stderr}");
    assert!(stderr.contains("usage: reins-runtime"), "{stderr}");

    let (code, _, stderr) = Process::spawn(&["--lease-ms", "0"]).finish().await;
    assert_eq!(code, 2);
    assert!(stderr.contains("--lease-ms"), "{stderr}");

    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("settings.json");
    std::fs::write(&file, r#"{"workers": {"max_restarts": 1}, "colour": true}"#).unwrap();
    let (code, _, stderr) = Process::spawn(&["--settings", file.to_str().unwrap()])
        .finish()
        .await;
    assert_eq!(code, 2);
    assert!(stderr.contains("colour"), "{stderr}");

    for (flag, expected) in [
        ("--help", "usage: reins-runtime"),
        (
            "--version",
            concat!("reins-runtime ", env!("CARGO_PKG_VERSION")),
        ),
    ] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_reins-runtime"))
            .arg(flag)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0));
        assert!(
            String::from_utf8(output.stdout)
                .unwrap()
                .starts_with(expected),
            "{flag}"
        );
        assert!(output.stderr.is_empty());
    }
}

#[tokio::test]
async fn a_runtime_that_cannot_be_set_up_exits_with_1() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a-file");
    std::fs::write(&file, "not a directory").unwrap();
    let (code, rest, stderr) = Process::spawn(&["--state-dir", file.to_str().unwrap()])
        .finish()
        .await;
    assert_eq!(code, 1);
    assert!(rest.is_empty());
    assert!(stderr.starts_with("reins-runtime: "), "{stderr}");
}

/// Windows enforces no resource limit and macOS none on address space: a setting that asks for one
/// is refused by name, not ignored.
#[cfg(any(windows, target_os = "macos"))]
#[tokio::test]
async fn a_limit_the_platform_cannot_enforce_is_refused_at_start() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("settings.json");
    let members: &[&str] = if cfg!(windows) {
        &["memory_mb", "cpu_seconds", "open_files", "file_size_mb"]
    } else {
        &["memory_mb"]
    };
    for owner in ["workers", "tools"] {
        for member in members {
            let settings = json!({owner: {"limits": {*member: 1024}}});
            std::fs::write(&file, settings.to_string()).unwrap();
            let (code, rest, stderr) = Process::spawn(&["--settings", file.to_str().unwrap()])
                .finish()
                .await;
            assert_ne!(code, 0, "{stderr}");
            assert!(rest.is_empty(), "{rest:?}");
            assert!(
                stderr.contains(&format!("{owner}.limits.{member}: "))
                    && stderr.contains("cannot enforce this limit"),
                "{stderr}"
            );
        }
    }
}

#[tokio::test]
async fn a_settings_file_and_flags_configure_the_binary() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("settings.json");
    let state = dir.path().join("state");
    std::fs::write(
        &file,
        json!({"state_dir": state, "workers": {"max_restarts": 1}}).to_string(),
    )
    .unwrap();
    let mut process = Process::spawn(&["--settings", file.to_str().unwrap(), "--log"]);
    one_run(&mut process).await;
    let (code, _, stderr) = process.finish().await;
    assert_eq!(code, 0);
    assert!(stderr.contains(state.to_str().unwrap()), "{stderr}");
}

/// The next decide request of `run`, skipping other lines.
#[cfg(unix)]
async fn decide_of(process: &mut Process, run: &str) -> Value {
    loop {
        let message = process.next().await;
        if message["op"] == "decide" && message["run"] == run {
            return message;
        }
    }
}

#[cfg(unix)]
fn signal(process: &Process, name: &str) {
    let pid = process.child.id().unwrap();
    let status = std::process::Command::new("kill")
        .args([name, &pid.to_string()])
        .status()
        .unwrap();
    assert!(status.success());
}

#[cfg(unix)]
#[tokio::test]
async fn runs_in_a_sqlite_store_outlive_the_process() {
    let dir = tempfile::tempdir().unwrap();
    let store = format!("sqlite:{}", dir.path().join("runs.db").display());
    // One durable state directory for the three processes, as recovery by another process needs
    // (a killed process cannot remove a temporary one either).
    let state = dir.path().join("state");
    let state = state.to_str().unwrap();

    // A: starts the run; SIGTERM while the decide request is in flight. A clean shutdown
    // releases the lease.
    let mut first = Process::spawn(&["--store", &store, "--state-dir", state]);
    first.send(hello()).await;
    first.reply_to("h1").await;
    first.send(start("r1")).await;
    let decide = decide_of(&mut first, "r1").await;
    signal(&first, "-TERM");
    let stdin = first.stdin.take();
    let (code, _, _) = first.wait().await;
    drop(stdin);
    assert_eq!(code, 0);

    // B: recovers the run at once and is asked the same question; then it crashes (SIGKILL)
    // and leaves its lease behind.
    let mut second = Process::spawn(&[
        "--store",
        &store,
        "--state-dir",
        state,
        "--recover",
        "--lease-ms",
        "300",
    ]);
    second.send(hello()).await;
    second.reply_to("h1").await;
    let again = decide_of(&mut second, "r1").await;
    assert_eq!(again["id"], decide["id"]);
    assert_eq!(again["event"], decide["event"]);
    signal(&second, "-KILL");
    let stdin = second.stdin.take();
    let (code, _, _) = second.wait().await;
    drop(stdin);
    assert_ne!(code, 0);

    // C: once the lease expired, recovers it again and finishes it.
    tokio::time::sleep(Duration::from_millis(1000)).await;
    let mut third = Process::spawn(&["--store", &store, "--state-dir", state, "--recover"]);
    third.send(hello()).await;
    third.reply_to("h1").await;
    let last = decide_of(&mut third, "r1").await;
    assert_eq!(last["id"], decide["id"]);
    third
        .send(json!({"v": 1, "id": last["id"], "state": {}, "action": {"type": "finish", "output": "survived"}}))
        .await;
    third
        .send(
            json!({"v": 1, "id": "h3", "op": "result", "params": {"run": "r1", "wait_ms": 10000}}),
        )
        .await;
    let result = third.reply_to("h3").await;
    assert_eq!(result["result"]["status"], "completed", "{result}");
    assert_eq!(result["result"]["output"], "survived");
    third
        .send(json!({"v": 1, "id": "h4", "op": "events", "params": {"run": "r1", "after": 0, "limit": 100}}))
        .await;
    let events = third.reply_to("h4").await;
    let resumed = events["result"]["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["type"] == "run.resumed")
        .count();
    assert_eq!(resumed, 2, "{events}");
    let (code, _, stderr) = third.finish().await;
    assert_eq!(code, 0);
    assert_eq!(stderr, "");
}

#[tokio::test]
async fn a_sqlite_store_that_cannot_be_opened_exits_with_1() {
    let dir = tempfile::tempdir().unwrap();
    let store = format!("sqlite:{}", dir.path().join("missing/runs.db").display());
    let (code, rest, stderr) = Process::spawn(&["--store", &store]).finish().await;
    assert_eq!(code, 1);
    assert!(rest.is_empty());
    assert!(stderr.contains("cannot be opened"), "{stderr}");
}

/// The `sqlite` settings: `allow_network_filesystem` is a boolean, nothing else is known, and a
/// store opened with it serves as usual. (A network file system cannot be mounted here; the
/// store's own tests refuse one through a test-only probe.)
#[tokio::test]
async fn sqlite_settings_are_validated() {
    let dir = tempfile::tempdir().unwrap();
    let store = format!("sqlite:{}", dir.path().join("runs.db").display());
    let file = dir.path().join("settings.json");
    for (bad, expected) in [
        (
            json!({"sqlite": {"allow_network_filesystem": "yes"}}),
            "invalid type",
        ),
        (json!({"sqlite": {"busy_timeout_ms": 5}}), "unknown field"),
        (json!({"sqlite": true}), "invalid type"),
    ] {
        std::fs::write(&file, bad.to_string()).unwrap();
        let (code, rest, stderr) = Process::spawn(&["--settings", file.to_str().unwrap()])
            .finish()
            .await;
        assert_eq!(code, 2, "{bad}: {stderr}");
        assert!(rest.is_empty());
        assert!(stderr.contains(expected), "{bad}: {stderr}");
    }
    std::fs::write(
        &file,
        json!({"store": store, "sqlite": {"allow_network_filesystem": true}}).to_string(),
    )
    .unwrap();
    let mut process = Process::spawn(&["--settings", file.to_str().unwrap()]);
    one_run(&mut process).await;
    let (code, _, stderr) = process.finish().await;
    assert_eq!(code, 0, "{stderr}");
}

/// `--compact` rewrites the SQLite store file, prints its size before and after and exits 0; it
/// is refused (exit status 1, `in_use`) while a runtime uses the file, and it needs an SQLite
/// store (exit status 2).
#[cfg(unix)]
#[tokio::test]
async fn compact_prints_the_sizes_and_refuses_a_store_in_use() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runs.db");
    let store = format!("sqlite:{}", path.display());
    let state = dir.path().join("state");
    let state = state.to_str().unwrap();
    let mut process = Process::spawn(&["--store", &store, "--state-dir", state]);
    one_run(&mut process).await;
    let (code, _, _) = process.finish().await;
    assert_eq!(code, 0);

    let compact = |args: &[&str]| {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_reins-runtime"))
            .args(args)
            .output()
            .unwrap();
        (
            output.status.code().unwrap_or(-1),
            String::from_utf8(output.stdout).unwrap(),
            String::from_utf8(output.stderr).unwrap(),
        )
    };
    let (code, stdout, stderr) = compact(&["--store", &store, "--compact"]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(stderr, "");
    let line = stdout.trim_end();
    assert!(line.starts_with(&format!("compacted {store}: ")), "{line}");
    let sizes: Vec<u64> = line
        .split(' ')
        .filter_map(|word| word.parse().ok())
        .collect();
    assert_eq!(sizes.len(), 2, "{line}");
    assert!(
        sizes[0] > 0 && sizes[1] > 0 && sizes[1] <= sizes[0],
        "{line}"
    );

    // The run survived, and a second process holding a run keeps the file in use.
    let mut serving = Process::spawn(&["--store", &store, "--state-dir", state]);
    serving.send(hello()).await;
    serving.reply_to("h1").await;
    serving.send(start("r2")).await;
    decide_of(&mut serving, "r2").await;
    let (code, stdout, stderr) = compact(&["--store", &store, "--compact"]);
    assert_eq!(code, 1, "{stdout} {stderr}");
    assert!(stdout.is_empty());
    assert!(
        stderr.contains("cannot be compacted") && stderr.contains("(in_use)"),
        "{stderr}"
    );
    serving
        .send(json!({"v": 1, "id": "h4", "op": "result", "params": {"run": "r1"}}))
        .await;
    let result = serving.reply_to("h4").await;
    assert_eq!(result["result"]["status"], "completed", "{result}");
    let (code, _, _) = serving.finish().await;
    assert_eq!(code, 0);

    let (code, _, stderr) = compact(&["--compact"]);
    assert_eq!(code, 2);
    assert!(stderr.contains("needs an SQLite store"), "{stderr}");
}
