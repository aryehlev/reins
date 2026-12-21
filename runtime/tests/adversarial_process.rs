//! The `reins-runtime` binary under stress: SIGTERM while tool calls are in flight and while the
//! host reads nothing, a worker's standard error that is not text, and credentials planted in
//! the runtime's environment, looked for in everything the runtime writes and stores.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader as StdBufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

use reins_protocol::codec::{self, Receiver};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::task::JoinHandle;

const WAIT: Duration = Duration::from_secs(30);

/// Stand-ins for credentials, planted in the runtime's environment. Not credentials of anything.
const ANTHROPIC_KEY: &str = "reins-planted-anthropic-value-4c1d";
const OPENAI_KEY: &str = "reins-planted-openai-value-9e2b";
const OTHER_SECRET: &str = "reins-planted-other-value-77aa";
const SECRETS: [&str; 3] = [ANTHROPIC_KEY, OPENAI_KEY, OTHER_SECRET];

/// What the baseline environment of a worker holds on Windows besides the names of Unix. (Python
/// shows every name in capitals there.)
const WINDOWS_BASELINE: &[&str] = if cfg!(windows) {
    &["SYSTEMROOT", "PATHEXT", "TEMP", "TMP", "USERPROFILE"]
} else {
    &[]
};

struct Process {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: Lines<BufReader<ChildStdout>>,
    stderr: JoinHandle<Vec<u8>>,
    /// Every line of standard output read so far, as it was written.
    raw: Vec<String>,
    stash: Vec<Value>,
}

impl Process {
    fn spawn(args: &[&str], env: &[(&str, &str)]) -> Process {
        Self::spawn_wrapped(&[], args, env)
    }

    /// The runtime started through `wrapper` (a program and its arguments, which then run the
    /// runtime with `args`).
    fn spawn_wrapped(wrapper: &[&str], args: &[&str], env: &[(&str, &str)]) -> Process {
        let binary = env!("CARGO_BIN_EXE_reins-runtime");
        let mut command = match wrapper.split_first() {
            Some((program, rest)) => {
                let mut command = Command::new(program);
                command.args(rest).arg(binary);
                command
            }
            None => Command::new(binary),
        };
        command
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for (key, value) in env {
            command.env(key, value);
        }
        let mut child = command.spawn().unwrap();
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().unwrap()).lines();
        // Standard error is drained all along: a runtime with --log must never wait for it.
        let mut stderr = child.stderr.take().unwrap();
        let stderr = tokio::spawn(async move {
            let mut bytes = Vec::new();
            let _ = stderr.read_to_end(&mut bytes).await;
            bytes
        });
        Process {
            child,
            stdin,
            stdout,
            stderr,
            raw: Vec::new(),
            stash: Vec::new(),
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

    async fn line(&mut self) -> Option<Value> {
        let line = tokio::time::timeout(WAIT, self.stdout.next_line())
            .await
            .expect("a line from the runtime")
            .unwrap()?;
        let message = match codec::decode(line.as_bytes(), Receiver::Host) {
            Ok(Some(_)) => serde_json::from_str(&line).unwrap(),
            other => panic!("not a protocol message: {line:?} ({:?})", other.err()),
        };
        self.raw.push(line);
        Some(message)
    }

    async fn take(&mut self, condition: impl Fn(&Value) -> bool) -> Value {
        if let Some(index) = self.stash.iter().position(&condition) {
            return self.stash.remove(index);
        }
        loop {
            let message = self.line().await.expect("the output is open");
            if condition(&message) {
                return message;
            }
            self.stash.push(message);
        }
    }

    async fn request(&mut self, id: &str, op: &str, params: Value) -> Value {
        self.send(json!({"v": 1, "id": id, "op": op, "params": params}))
            .await;
        self.take(|message| message["id"] == id && message.get("op").is_none())
            .await
    }

    async fn decide_of(&mut self, run: &str) -> Value {
        self.take(|message| message["op"] == "decide" && message["run"] == run)
            .await
    }

    async fn decide(&mut self, request: &Value, action: Value) {
        self.send(json!({"v": 1, "id": request["id"], "state": {}, "action": action}))
            .await;
    }

    /// Wait for the exit (without closing standard input); the status code, the rest of
    /// standard output and standard error.
    async fn wait(mut self) -> (i32, Vec<Value>, String) {
        let mut rest: Vec<Value> = std::mem::take(&mut self.stash);
        while let Some(message) = self.line().await {
            rest.push(message);
        }
        let status = tokio::time::timeout(WAIT, self.child.wait())
            .await
            .expect("the runtime exits")
            .unwrap();
        let stderr = tokio::time::timeout(WAIT, self.stderr)
            .await
            .unwrap()
            .unwrap();
        (
            status.code().unwrap_or(-1),
            rest,
            String::from_utf8_lossy(&stderr).into_owned(),
        )
    }

    async fn finish(mut self) -> (i32, Vec<Value>, String, Vec<String>) {
        drop(self.stdin.take());
        let raw_before = self.raw.clone();
        let mut process = self;
        let mut rest = std::mem::take(&mut process.stash);
        while let Some(message) = process.line().await {
            rest.push(message);
        }
        let raw = process.raw.clone();
        let (code, more, stderr) = process.wait().await;
        rest.extend(more);
        let _ = raw_before;
        (code, rest, stderr, raw)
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

fn hello(provides: Value) -> Value {
    json!({
        "protocol": {"min": 1, "max": 1},
        "host": {"name": "adversarial-host", "version": "0.0.1"},
        "capabilities": ["model", "tool", "finish", "fail"],
        "provides": provides,
    })
}

#[cfg(unix)]
fn tool(name: &str, idempotent: bool) -> Value {
    json!({
        "name": name,
        "description": "A test tool.",
        "input_schema": {"type": "object"},
        "effects": [],
        "idempotent": idempotent,
    })
}

/// An allowed endpoint that may receive no credential.
const KEYLESS: &str = "http://127.0.0.1:9/v1";

/// Whether this process has CAP_SYS_PTRACE, with which it may read any process's /proc entries.
#[cfg(target_os = "linux")]
fn has_ptrace_capability() -> bool {
    const CAP_SYS_PTRACE: u32 = 19;
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let effective = status
        .lines()
        .find_map(|line| line.strip_prefix("CapEff:"))
        .and_then(|hex| u64::from_str_radix(hex.trim(), 16).ok())
        .unwrap();
    effective & (1 << CAP_SYS_PTRACE) != 0
}

fn test_worker(name: &str, log: &Path) -> Value {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/workers/{name}"));
    json!({
        "command": ["python3", "-I", script.to_str().unwrap()],
        "env": {"WORKER_LOG": log.to_str().unwrap()},
    })
}

fn start(run: &str, config: Value) -> Value {
    let mut full = json!({"version": 1, "controller": {"kind": "host", "name": "ctl"}});
    for (key, value) in config.as_object().unwrap() {
        full[key] = value.clone();
    }
    json!({"run": run, "task": {"input": {"goal": "test"}}, "config": full})
}

/// Every message the test worker read: `(pid, message)`.
#[cfg(unix)]
fn worker_log(log: &Path) -> Vec<(u64, Value)> {
    let Ok(text) = std::fs::read_to_string(log) else {
        return Vec::new();
    };
    text.lines()
        .map(|line| {
            let entry: Value = serde_json::from_str(line).unwrap();
            (entry["pid"].as_u64().unwrap(), entry["message"].clone())
        })
        .collect()
}

#[cfg(unix)]
async fn logged(log: &Path, condition: impl Fn(&Value) -> bool) -> (u64, Value) {
    for _ in 0..800 {
        if let Some(entry) = worker_log(log)
            .into_iter()
            .find(|(_, message)| condition(message))
        {
            return entry;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the worker never logged it: {:#?}", worker_log(log));
}

/// What the system says about a process.
#[cfg(unix)]
struct Entry {
    state: String,
    parent: String,
    group: String,
    command: String,
}

#[cfg(target_os = "linux")]
fn entry(pid: &str) -> Option<Entry> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let command = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
    Some(Entry {
        state: fields.next()?.to_owned(),
        parent: fields.next()?.to_owned(),
        group: fields.next()?.to_owned(),
        command: String::from_utf8_lossy(&command).replace('\0', " "),
    })
}

/// There is no `/proc`: `ps` says it.
#[cfg(all(unix, not(target_os = "linux")))]
fn entry(pid: &str) -> Option<Entry> {
    let output = std::process::Command::new("ps")
        .args(["-ww", "-o", "stat=,ppid=,pgid=,command=", "-p", pid])
        .output()
        .expect("ps runs");
    let line = String::from_utf8_lossy(&output.stdout).into_owned();
    let mut fields = line.split_whitespace();
    Some(Entry {
        state: fields.next()?.to_owned(),
        parent: fields.next()?.to_owned(),
        group: fields.next()?.to_owned(),
        command: fields.collect::<Vec<_>>().join(" "),
    })
}

#[cfg(unix)]
async fn ends(pid: u64) {
    for _ in 0..400 {
        if entry(&pid.to_string()).is_none_or(|entry| entry.state.starts_with(['Z', 'X'])) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the process {pid} is still running");
}

#[cfg(unix)]
#[tokio::test]
async fn sigterm_during_tool_calls_stops_cleanly_and_the_next_process_takes_over() {
    let dir = tempfile::tempdir().unwrap();
    let store = format!("sqlite:{}", dir.path().join("runs.db").display());
    let state = dir.path().join("state");
    let state = state.to_str().unwrap();
    let log = dir.path().join("worker.log");
    let provides = json!({"controllers": [{"name": "ctl"}], "tools": [tool("slow", false)]});

    // A: a worker tool (idempotent) and a host tool (not idempotent) are in flight.
    let mut first = Process::spawn(&["--store", &store, "--state-dir", state], &[]);
    first.request("h1", "hello", hello(provides.clone())).await;
    let worker_config = json!({
        "workers": {"tw": test_worker("tool_worker.py", &log)},
        "tools": ["hang"],
        "policy": {"default": "allow"},
    });
    first
        .request("h2", "start", start("r1", worker_config))
        .await;
    let decide = first.decide_of("r1").await;
    first
        .decide(&decide, json!({"type": "tool", "name": "hang", "args": {}}))
        .await;
    let (worker, invoke) = logged(&log, |message| message["capability"] == "tool:hang").await;
    let host_config = json!({"tools": ["slow"], "policy": {"default": "allow"}});
    first.request("h3", "start", start("r2", host_config)).await;
    let decide = first.decide_of("r2").await;
    first
        .decide(&decide, json!({"type": "tool", "name": "slow", "args": {}}))
        .await;
    let slow = first
        .take(|message| message["op"] == "invoke" && message["capability"] == "tool:slow")
        .await;

    signal(&first, "-TERM");
    let stdin = first.stdin.take();
    let (code, rest, stderr) = first.wait().await;
    drop(stdin);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(stderr, "");
    // The host is told that its tool call is no longer needed; nothing else is written.
    assert!(
        rest.iter().all(|message| message["op"] == "cancel"),
        "{rest:?}"
    );
    assert!(
        rest.iter().any(|message| message["id"] == slow["id"]),
        "{rest:?}"
    );
    ends(worker).await;

    // B: recovers both. The idempotent worker call is sent again to a new worker; the host
    // call that is not idempotent has an unknown outcome, which the controller is told.
    let mut second = Process::spawn(&["--store", &store, "--state-dir", state, "--recover"], &[]);
    second.request("h1", "hello", hello(provides)).await;
    let decide = second.decide_of("r2").await;
    assert_eq!(
        decide["event"]["error"]["code"], "unknown_outcome",
        "{decide}"
    );
    let (again, resent) = logged(&log, |message| {
        message["capability"] == "tool:hang" && message["id"] != invoke["id"]
    })
    .await;
    assert_ne!(again, worker);
    assert_eq!(resent["effect"], invoke["effect"]);
    second
        .decide(&decide, json!({"type": "finish", "output": "after"}))
        .await;
    let result = second
        .request("h2", "result", json!({"run": "r2", "wait_ms": 10_000}))
        .await;
    assert_eq!(result["result"]["output"], "after", "{result}");
    let cancelled = second.request("h3", "cancel", json!({"run": "r1"})).await;
    assert_eq!(cancelled["result"]["status"], "cancelled");
    let (code, _, stderr, _) = second.finish().await;
    assert_eq!(code, 0, "{stderr}");
    ends(again).await;
}

/// A runtime killed with SIGKILL cannot stop anything; its workers end with it all the same
/// (they are started through the binary's resident launcher, which sees its parent go within
/// 100 ms and kills its process group), even one that is
/// busy in a tool call and never sees its input end. Otherwise it would go on acting on a
/// workspace while another process recovers the run.
#[cfg(unix)]
#[tokio::test]
async fn a_worker_does_not_outlive_a_runtime_that_is_killed_nor_does_its_grandchild() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("worker.log");
    let mut runtime = Process::spawn(&[], &[]);
    runtime
        .request(
            "h1",
            "hello",
            hello(json!({"controllers": [{"name": "ctl"}]})),
        )
        .await;
    let mut worker = test_worker("adversarial_worker.py", &log);
    worker["env"]["WORKER_IGNORE_EOF"] = json!("1");
    let config = json!({"workers": {"w": worker}, "tools": ["stall", "spawn"],
        "policy": {"default": "allow"}});
    runtime.request("h2", "start", start("r1", config)).await;
    // The worker starts a process of its own (a grandchild of the runtime), then stalls.
    let decide = runtime.decide_of("r1").await;
    runtime
        .decide(
            &decide,
            json!({"type": "tool", "name": "spawn", "args": {}}),
        )
        .await;
    let decide = runtime.decide_of("r1").await;
    let grandchild = decide["event"]["value"]["pid"]
        .as_u64()
        .unwrap_or_else(|| panic!("{decide}"));
    runtime
        .decide(
            &decide,
            json!({"type": "tool", "name": "stall", "args": {}}),
        )
        .await;
    let (pid, _) = logged(&log, |message| message["capability"] == "tool:stall").await;
    // The worker is the child of the runtime's resident launcher, which is the runtime's child
    // and leads the process group of both.
    let worker = entry(&pid.to_string()).expect("the worker runs");
    let launcher = worker.parent;
    let resident = entry(&launcher).expect("the launcher runs");
    let runtime_pid = runtime.child.id().unwrap();
    assert_eq!(
        resident.parent,
        runtime_pid.to_string(),
        "the launcher's parent"
    );
    assert_eq!(
        worker.group, launcher,
        "the process group is the launcher's"
    );
    assert!(
        resident
            .command
            .split_whitespace()
            .any(|arg| arg == "--launch"),
        "the worker's parent is the launcher: {}",
        resident.command
    );

    signal(&runtime, "-KILL");
    tokio::time::timeout(WAIT, runtime.child.wait())
        .await
        .expect("the runtime is killed")
        .unwrap();
    ends(pid).await;
    ends(launcher.parse().unwrap()).await;
    // So does what the worker started: the launcher kills its whole process group.
    ends(grandchild).await;
}

#[cfg(unix)]
#[tokio::test]
async fn sigterm_stops_the_runtime_while_the_host_reads_nothing() {
    let mut process = Process::spawn(&[], &[]);
    process
        .request(
            "h1",
            "hello",
            hello(json!({"controllers": [{"name": "ctl"}]})),
        )
        .await;
    process.request("h2", "start", start("r1", json!({}))).await;
    let decide = process.decide_of("r1").await;
    process
        .decide(
            &decide,
            json!({"type": "finish", "output": "o".repeat(512 * 1024)}),
        )
        .await;
    let result = process
        .request("h3", "result", json!({"run": "r1", "wait_ms": 10_000}))
        .await;
    assert_eq!(result["result"]["status"], "completed");
    // 64 replies of 512 KiB that the host never reads: far more than the pipe holds.
    for index in 0..64 {
        process
            .send(
                json!({"v": 1, "id": format!("x{index}"), "op": "result", "params": {"run": "r1"}}),
            )
            .await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let signalled = Instant::now();
    signal(&process, "-TERM");
    let status = tokio::time::timeout(WAIT, process.child.wait())
        .await
        .expect("the runtime exits although its output is full")
        .unwrap();
    assert_eq!(status.code(), Some(0));
    // At most the 5 s it gives a host to read what is queued.
    assert!(
        signalled.elapsed() < Duration::from_secs(12),
        "{:?}",
        signalled.elapsed()
    );
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn a_workers_standard_error_that_is_not_text_is_logged_and_never_blocks_it() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("worker.log");
    let mut process = Process::spawn(&["--log"], &[]);
    process
        .request(
            "h1",
            "hello",
            hello(json!({"controllers": [{"name": "ctl"}]})),
        )
        .await;
    let config = json!({
        "workers": {"aw": test_worker("adversarial_worker.py", &log)},
        "tools": ["stderr"],
        "policy": {"default": "allow"},
    });
    process.request("h2", "start", start("r1", config)).await;
    let decide = process.decide_of("r1").await;
    process
        .decide(
            &decide,
            json!({"type": "tool", "name": "stderr", "args": {}}),
        )
        .await;
    let decide = process.decide_of("r1").await;
    assert_eq!(decide["event"]["value"], json!({"ok": true}), "{decide}");
    process
        .decide(&decide, json!({"type": "finish", "output": 1}))
        .await;
    let result = process
        .request("h3", "result", json!({"run": "r1", "wait_ms": 10_000}))
        .await;
    assert_eq!(result["result"]["status"], "completed");
    let (code, _, stderr, _) = process.finish().await;
    assert_eq!(code, 0);
    let prefix = "reins-runtime: [the worker aw of run r1] ";
    assert!(
        stderr.contains(&format!("{prefix}not UTF-8: \u{FFFD}\u{FFFD}")),
        "{}",
        &stderr[..stderr.len().min(2000)]
    );
    assert!(
        stderr.contains(&format!(
            "{prefix}line 065535 of the flood on standard error"
        )),
        "the flood was not read to its end"
    );
    assert!(stderr.contains(&format!("{prefix}the last line has no line feed")));
    let long = stderr
        .lines()
        .find(|line| line.starts_with(&format!("{prefix}xxx")))
        .expect("the long line");
    assert!(long.len() < 9 * 1024, "{} bytes", long.len());
    assert!(
        long.ends_with("more bytes)"),
        "{}",
        &long[long.len() - 40..]
    );
}

/// A request the upstream received: its headers (name, value) and its body.
type Recorded = (Vec<(String, String)>, String);

/// A server for the Anthropic adapter on 127.0.0.1 that records every request and answers with
/// the next of `answers` (status line, content type, body).
struct Upstream {
    url: String,
    requests: Arc<Mutex<Vec<Recorded>>>,
}

impl Upstream {
    fn start(answers: Vec<(&'static str, &'static str, String)>) -> Upstream {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests: Arc<Mutex<Vec<Recorded>>> = Arc::default();
        let recorded = requests.clone();
        std::thread::spawn(move || {
            let mut answers = answers.into_iter();
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut reader = StdBufReader::new(stream.try_clone().unwrap());
                let mut headers = Vec::new();
                let mut length = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let line = line.trim_end().to_owned();
                    if line.is_empty() {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':') {
                        let (name, value) = (name.trim().to_lowercase(), value.trim().to_owned());
                        if name == "content-length" {
                            length = value.parse().unwrap_or(0);
                        }
                        headers.push((name, value));
                    }
                }
                let mut body = vec![0u8; length];
                let _ = reader.read_exact(&mut body);
                let key = headers
                    .iter()
                    .find(|(name, _)| name == "x-api-key")
                    .map(|(_, value)| value.clone())
                    .unwrap_or_default();
                recorded
                    .lock()
                    .unwrap()
                    .push((headers, String::from_utf8_lossy(&body).into_owned()));
                let (status, kind, body) = answers.next().unwrap_or((
                    "500 Internal Server Error",
                    "application/json",
                    "{}".to_owned(),
                ));
                // A hostile or broken endpoint: it repeats the credential it was sent.
                let body = body.replace("{KEY}", &key);
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\ncontent-type: {kind}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.flush();
            }
        });
        Upstream { url, requests }
    }
}

fn sse(events: &[Value]) -> String {
    events
        .iter()
        .map(|event| {
            format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap()
            )
        })
        .collect()
}

fn streamed_text(text: &str) -> String {
    sse(&[
        json!({"type": "message_start", "message": {"id": "msg_1", "type": "message", "role": "assistant",
            "model": "claude-test", "content": [], "stop_reason": null, "stop_sequence": null,
            "usage": {"input_tokens": 3, "output_tokens": 1}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn", "stop_sequence": null},
            "usage": {"output_tokens": 4}}),
        json!({"type": "message_stop"}),
    ])
}

/// Every artifact reference in `value`, at any depth.
fn artifact_refs(value: &Value, refs: &mut BTreeSet<String>) {
    match value {
        Value::Object(members) => {
            for (key, member) in members {
                if key.ends_with("_ref") || key == "ref" {
                    if let Some(reference) = member.as_str() {
                        refs.insert(reference.to_owned());
                    }
                }
                artifact_refs(member, refs);
            }
        }
        Value::Array(items) => items.iter().for_each(|item| artifact_refs(item, refs)),
        _ => {}
    }
}

fn files_under(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            files_under(&path, found);
        } else {
            found.push(path);
        }
    }
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn planted_credentials_appear_in_no_message_event_error_log_artifact_or_worker() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("runs.db");
    let store = format!("sqlite:{}", db.display());
    let state = dir.path().join("state");
    let log = dir.path().join("worker.log");
    let upstream = Upstream::start(vec![
        (
            "401 Unauthorized",
            "application/json",
            r#"{"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key: {KEY}"}}"#.to_owned(),
        ),
        ("200 OK", "text/event-stream", streamed_text("you sent {KEY}")),
    ]);
    // The runtime runs as an unprivileged user does. A process with CAP_SYS_PTRACE (root here)
    // may read any process's /proc entries, and a worker with fewer capabilities than its
    // runtime may read none, so the test drops them all, for the runtime and so its workers.
    #[cfg(target_os = "linux")]
    let wrapper: &[&str] = if has_ptrace_capability() {
        &[
            "setpriv",
            "--inh-caps=-all",
            "--ambient-caps=-all",
            "--bounding-set=-all",
            "--",
        ]
    } else {
        &[]
    };
    #[cfg(not(target_os = "linux"))]
    let wrapper: &[&str] = &[];
    let mut process = Process::spawn_wrapped(
        wrapper,
        &[
            "--log",
            "--store",
            &store,
            "--state-dir",
            state.to_str().unwrap(),
            // The upstream may receive the Anthropic key, and nothing else.
            "--allow-endpoint-key",
            &format!("ANTHROPIC_API_KEY={}", upstream.url),
            // A keyless endpoint (a local server); never contacted.
            "--allow-endpoint",
            KEYLESS,
            "--allow-env-from",
            "PATH",
        ],
        &[
            ("ANTHROPIC_API_KEY", ANTHROPIC_KEY),
            ("OPENAI_API_KEY", OPENAI_KEY),
            ("REINS_ADVERSARIAL_OTHER_SECRET", OTHER_SECRET),
        ],
    );
    process
        .request(
            "h1",
            "hello",
            hello(json!({"controllers": [{"name": "ctl"}]})),
        )
        .await;

    // A configuration may not pick another variable of the runtime's environment.
    let refused = process
        .request(
            "h2",
            "start",
            start(
                "r0",
                json!({"models": {"coder": {"provider": "anthropic", "model": "claude-test",
                    "options": {"base_url": upstream.url, "api_key_env": "REINS_ADVERSARIAL_OTHER_SECRET"}}}}),
            ),
        )
        .await;
    assert_eq!(refused["error"]["code"], "denied", "{refused}");
    assert_eq!(refused["error"]["data"]["reason"], "key_env_not_allowed");
    // Nor send a key to an endpoint, or through an adapter, it is not allowed for.
    for (index, (models, path)) in [
        (
            json!({"coder": {"provider": "openai", "model": "m",
                "options": {"base_url": KEYLESS, "api_key_env": "ANTHROPIC_API_KEY"}}}),
            "/config/models/coder/options/api_key_env",
        ),
        (
            json!({"coder": {"provider": "anthropic", "model": "m",
                "options": {"base_url": KEYLESS, "api_key_env": "OPENAI_API_KEY"}}}),
            "/config/models/coder/options/api_key_env",
        ),
        (
            json!({"coder": {"provider": "anthropic", "model": "m", "options": {"base_url": KEYLESS}}}),
            "/config/models/coder/options/base_url",
        ),
        (
            json!({"coder": {"provider": "anthropic", "model": "m", "options": {"api_key_env": "OPENAI_API_KEY"}}}),
            "/config/models/coder/options/api_key_env",
        ),
        (
            json!({"coder": {"provider": "openai", "model": "m",
                "options": {"base_url": upstream.url, "api_key_env": "OPENAI_API_KEY"}}}),
            "/config/models/coder/options/api_key_env",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let refused = process
            .request(
                &format!("x{index}"),
                "start",
                start(&format!("rx{index}"), json!({"models": models})),
            )
            .await;
        assert_eq!(refused["error"]["code"], "denied", "{models}: {refused}");
        assert_eq!(refused["error"]["data"]["path"], path, "{models}: {refused}");
        assert_eq!(
            refused["error"]["data"]["reason"], "key_env_not_allowed",
            "{models}: {refused}"
        );
    }
    // Nor copy a credential into a worker's environment.
    let mut copier = test_worker("tool_worker.py", &log);
    copier["env"]["K"] = json!({"from": "ANTHROPIC_API_KEY"});
    let refused = process
        .request(
            "h2w",
            "start",
            start(
                "rw",
                json!({"workers": {"tw": copier}, "tools": ["environment"], "policy": {"default": "allow"}}),
            ),
        )
        .await;
    assert_eq!(refused["error"]["code"], "denied", "{refused}");
    assert_eq!(refused["error"]["data"]["path"], "/config/workers/tw/env/K");
    assert_eq!(refused["error"]["data"]["reason"], "env_not_allowed");

    let mut worker = test_worker("tool_worker.py", &log);
    worker["env"]["COPIED"] = json!({"from": "PATH"});

    let config = json!({
        "models": {"coder": {"provider": "anthropic", "model": "claude-test",
            "options": {"base_url": upstream.url, "api_key_env": "ANTHROPIC_API_KEY", "max_retries": 0}}},
        "workers": {"tw": worker},
        "tools": ["environment", "parent_environment"],
        "policy": {"default": "allow"},
    });
    process.request("h3", "start", start("r1", config)).await;
    let model = json!({"type": "model", "name": "coder", "args": {"messages": [{"role": "user", "content": "Hello"}], "max_tokens": 16}});
    // The endpoint refuses the key and repeats it; then it answers with a text that repeats it.
    let decide = process.decide_of("r1").await;
    process.decide(&decide, model.clone()).await;
    let decide = process.decide_of("r1").await;
    assert!(decide["event"].get("error").is_some(), "{decide}");
    process.decide(&decide, model).await;
    let decide = process.decide_of("r1").await;
    assert!(decide["event"].get("value").is_some(), "{decide}");
    // The worker's environment: the baseline and its env, none of the planted variables.
    process
        .decide(
            &decide,
            json!({"type": "tool", "name": "environment", "args": {}}),
        )
        .await;
    let decide = process.decide_of("r1").await;
    let seen = decide["event"]["value"].as_object().unwrap().clone();
    process
        .decide(
            &decide,
            json!({"type": "tool", "name": "parent_environment", "args": {}}),
        )
        .await;
    let decide = process.decide_of("r1").await;
    // Nor read it from the runtime's /proc entry, although the worker runs as the runtime's
    // user with the runtime's capabilities: the runtime is not dumpable. The worker's parent is
    // the runtime's launcher, started with the worker's environment and nothing else.
    let parent = decide["event"]["value"].clone();
    #[cfg(target_os = "linux")]
    {
        assert_eq!(parent["launcher"], true, "{parent}");
        assert_eq!(
            parent["runtime"]["readable"], false,
            "a worker read the runtime's environment: {parent}"
        );
        let launcher: BTreeSet<&str> = parent["names"]
            .as_array()
            .unwrap()
            .iter()
            .map(|name| name.as_str().unwrap())
            .collect();
        let own: BTreeSet<&str> = seen.keys().map(String::as_str).collect();
        // (Python may add LC_CTYPE to its own.)
        assert!(
            launcher.is_subset(&own),
            "the launcher has the worker's environment: {parent}"
        );
    }
    for name in ["ANTHROPIC_API_KEY", "OPENAI_API_KEY"] {
        for names in [&parent["names"], &parent["runtime"]["names"]] {
            assert!(
                !names
                    .as_array()
                    .is_some_and(|names| names.contains(&json!(name))),
                "{parent}"
            );
        }
    }
    let names: BTreeSet<&str> = seen.keys().map(String::as_str).collect();
    let allowed: BTreeSet<&str> = [
        "PATH",
        "HOME",
        "LANG",
        "LC_ALL",
        "TZ",
        "TMPDIR",
        "WORKER_LOG",
        "COPIED",
        "LC_CTYPE",
        // macOS sets it in every process.
        "__CF_USER_TEXT_ENCODING",
    ]
    .into_iter()
    .chain(WINDOWS_BASELINE.iter().copied())
    .collect();
    assert!(names.is_subset(&allowed), "{names:?}");
    process
        .decide(&decide, json!({"type": "finish", "output": "done"}))
        .await;
    let result = process
        .request("h4", "result", json!({"run": "r1", "wait_ms": 10_000}))
        .await;
    assert_eq!(result["result"]["status"], "completed", "{result}");
    let events = process
        .request(
            "h5",
            "events",
            json!({"run": "r1", "after": 0, "limit": 1000}),
        )
        .await;
    let mut refs = BTreeSet::new();
    artifact_refs(&events["result"], &mut refs);
    artifact_refs(&result["result"], &mut refs);
    for (index, reference) in refs.iter().enumerate() {
        let reply = process
            .request(
                &format!("a{index}"),
                "artifact",
                json!({"run": "r1", "ref": reference, "limit": 1_048_576}),
            )
            .await;
        assert!(reply.get("result").is_some(), "{reply}");
    }
    let (code, _, stderr, raw) = process.finish().await;
    assert_eq!(code, 0);

    // The key really was in play: the endpoint received it.
    let requests = upstream.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2, "{requests:?}");
    for (headers, _) in &requests {
        assert!(headers
            .iter()
            .any(|(name, value)| name == "x-api-key" && value == ANTHROPIC_KEY));
    }
    // And it is nowhere else: not on standard output (messages, events, errors, artifacts),
    // not in the diagnostics, not in the store or the state directory, not in the worker.
    let output = raw.join("\n");
    let mut files = Vec::new();
    files_under(dir.path(), &mut files);
    for secret in SECRETS {
        assert!(!output.contains(secret), "{secret} on standard output");
        assert!(!stderr.contains(secret), "{secret} on standard error");
        assert!(
            !seen.values().any(|value| value.as_str() == Some(secret)),
            "{secret} in the worker's environment"
        );
        for file in &files {
            let bytes = std::fs::read(file).unwrap_or_default();
            assert!(
                !bytes
                    .windows(secret.len())
                    .any(|window| window == secret.as_bytes()),
                "{secret} in {}",
                file.display()
            );
        }
    }
    assert!(
        output.contains("[redacted]"),
        "the adapter redacted nothing"
    );
}
