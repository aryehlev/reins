//! Several processes on one SQLite file.
//!
//! The tests start copies of their own test binary (`std::env::current_exe()`) running only the
//! test `child` (`child --exact`), with the environment variable `REINS_SQLITE_TEST_ROLE` telling
//! it what to do. Without that variable `child` does nothing, so it passes in a normal test run.
//! A child talks to its parent over its standard input and output: commands and replies are JSON
//! lines, and the child's replies start with a marker so that the test harness's own output on
//! the same stream is ignored. The parent drives the order of operations, so every test is
//! deterministic even though the processes are real.
//!
//! What they prove:
//!
//! * the ownership lease, the compare-and-swap on the version, a forced commit and the event log
//!   are shared by processes exactly as by two handles in one process;
//! * processes that open a new file at the same moment agree on its schema, and writers in four
//!   processes that retry on conflicts build one contiguous log with every entry exactly once;
//! * the exit test of weeks 4–5: a run that waits for an approval in one process (which then
//!   exits cleanly, or is killed) is resolved by a host in another process, and the approved
//!   effect happens exactly once, with the same result either way;
//! * a parent run killed with its process while it waits to join its children (revision 1.4) is
//!   completed by another process: each child is created once, started once and joined once;
//! * two processes that cancel such a parent at the same moment, and recover what they can, cascade
//!   the end to the children together: each child ends once, cancelled for its parent, and
//!   nothing stays leased.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

use reins_core::call::{CancelToken, ProgressSink};
use reins_core::controller::{DecideCall, Decision, FnController};
use reins_core::engine::Engine;
use reins_core::store::{Commit, LeaseChange, Store, StoreError};
use reins_core::tool::{Reconciliation, Tool, ToolCall, ToolOutput};
use reins_core::wire::SchemaCheck;
use reins_protocol::common::{RunStatus, ToolSpec};
use reins_protocol::controller::{Action, ControllerEvent};
use reins_protocol::host::{ApprovalResponse, ResolveResponse, ResultResult, StartParams, Task};
use reins_protocol::ident::{RequestId, RunId};
use reins_protocol::ErrorObject;
use reins_sqlite::{SqliteOptions, SqliteStore};
use serde_json::{json, Map, Value};
use tempfile::TempDir;

const ROLE: &str = "REINS_SQLITE_TEST_ROLE";
const FILE: &str = "REINS_SQLITE_TEST_FILE";
const WRITER: &str = "REINS_SQLITE_TEST_WRITER";
const MARKER_FILE: &str = "REINS_SQLITE_TEST_MARKER";
const MARKER: &str = "@reins-test ";
/// How long the parent waits for a line from a child before it gives up.
const PATIENCE: Duration = Duration::from_secs(120);

fn run_id(text: &str) -> RunId {
    RunId::new(text).unwrap()
}

fn event(run: &RunId, seq: u64, author: &str) -> Value {
    json!({"type": "custom", "run": run.as_str(), "seq": seq, "name": "test.append", "data": {"author": author}})
}

fn error_json(error: &StoreError) -> Value {
    match error {
        StoreError::RunExists(_) => json!({"error": "run_exists"}),
        StoreError::NotFound(_) => json!({"error": "not_found"}),
        StoreError::VersionMismatch { expected, actual } => {
            json!({"error": "version_mismatch", "expected": expected, "actual": actual})
        }
        StoreError::Owned => json!({"error": "owned"}),
        StoreError::Rejected(message) => json!({"error": "rejected", "message": message}),
        StoreError::Unavailable(message) => json!({"error": "unavailable", "message": message}),
    }
}

fn reply<T: Into<Value>>(result: Result<T, StoreError>) -> Value {
    match result {
        Ok(value) => json!({"ok": value.into()}),
        Err(error) => error_json(&error),
    }
}

/// A commit described by a command or a test: owner, base version, time, force, the lease change
/// and the events to append.
fn commit_from(command: &Value) -> Commit {
    let run = run_id(command["run"].as_str().unwrap());
    let author = command["owner"].as_str().unwrap().to_owned();
    let from = command["seq"].as_u64().unwrap_or(0);
    let count = command["count"].as_u64().unwrap_or(0);
    Commit {
        events: (from..from + count)
            .map(|seq| event(&run, seq, &author))
            .collect(),
        record: json!({"status": "running", "by": author}),
        owner: author,
        run,
        expected_version: command["expected"].as_u64().unwrap(),
        now_ms: command["now"].as_u64().unwrap_or(0),
        effects: Vec::new(),
        artifacts: Vec::new(),
        lease: match &command["lease"] {
            Value::Null => LeaseChange::Keep,
            Value::String(text) if text == "release" => LeaseChange::Release,
            other => LeaseChange::Hold {
                until_ms: other["hold"].as_u64().unwrap(),
            },
        },
        force: command["force"].as_bool().unwrap_or(false),
    }
}

/// Read one line of the standard input without blocking an async thread.
async fn read_line() -> Option<String> {
    tokio::task::spawn_blocking(|| {
        let mut line = String::new();
        match std::io::stdin().lock().read_line(&mut line) {
            Ok(0) | Err(_) => None,
            Ok(_) => Some(line.trim_end().to_owned()),
        }
    })
    .await
    .unwrap()
}

fn say(value: &Value) {
    println!("{MARKER}{value}");
}

/// The child side of every test. Does nothing unless a test below started this process.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child() {
    let Ok(role) = std::env::var(ROLE) else {
        return;
    };
    let path = PathBuf::from(std::env::var(FILE).unwrap());
    match role.as_str() {
        "server" => serve(&path).await,
        "appender" => append(&path).await,
        "requester" => request_approval(&path).await,
        "joiner" => join_then_wait(&path).await,
        "cascader" => cascade_on_go(&path).await,
        other => panic!("unknown role {other}"),
    }
}

/// Execute store commands from the standard input on this process's own handle.
async fn serve(path: &Path) {
    let store = SqliteStore::open(path).await.unwrap();
    say(&json!({"ready": std::process::id()}));
    while let Some(line) = read_line().await {
        let command: Value = serde_json::from_str(&line).unwrap();
        let run = command["run"].as_str().map(run_id);
        let answer = match command["op"].as_str().unwrap() {
            "acquire" => reply(
                store
                    .acquire(
                        run.as_ref().unwrap(),
                        command["owner"].as_str().unwrap(),
                        command["now"].as_u64().unwrap(),
                        command["until"].as_u64().unwrap(),
                    )
                    .await,
            ),
            "release" => reply(
                store
                    .release(run.as_ref().unwrap(), command["owner"].as_str().unwrap())
                    .await
                    .map(|()| Value::Null),
            ),
            "commit" => reply(store.commit(commit_from(&command)).await),
            "load" => reply(store.load(run.as_ref().unwrap()).await.map(|stored| {
                stored.map_or(Value::Null, |stored| {
                    json!({
                        "version": stored.version,
                        "seq": stored.seq,
                        "record": stored.record,
                        "lease": stored.lease.map(|lease| json!([lease.owner, lease.expires_at_ms])),
                    })
                })
            })),
            "events" => reply(
                store
                    .events(run.as_ref().unwrap(), 0, usize::MAX)
                    .await
                    .map(Value::from),
            ),
            "exit" => break,
            other => panic!("unknown command {other}"),
        };
        say(&answer);
    }
}

/// The options of the processes that race to write: SQLite does not queue them, so on a slow disk one
/// can lose for longer than the default busy timeout.
fn patient() -> SqliteOptions {
    SqliteOptions::default().with_busy_timeout(Duration::from_secs(60))
}

/// Open the (possibly new) file, create a run of its own, then on `go` append to the shared run,
/// retrying on conflicts.
async fn append(path: &Path) {
    let writer = std::env::var(WRITER).unwrap();
    let store = SqliteStore::open_with(path, patient()).await.unwrap();
    let own = run_id(&format!("own_{writer}"));
    store
        .create(commit_from(
            &json!({"run": own.as_str(), "owner": writer, "expected": 0, "seq": 1, "count": 1}),
        ))
        .await
        .unwrap();
    say(&json!({"ready": writer}));
    assert_eq!(read_line().await.as_deref(), Some("go"));
    let conflicts = append_all(&store, &run_id("shared"), &writer).await;
    say(&json!({"done": writer, "conflicts": conflicts}));
}

const APPENDS: u64 = 40;

/// Append [`APPENDS`] events as `writer`, each in its own commit, retrying on conflicts.
/// Returns the number of conflicts.
async fn append_all(store: &SqliteStore, run: &RunId, writer: &str) -> u64 {
    let mut conflicts = 0;
    for _ in 0..APPENDS {
        loop {
            let head = store.head(run).await.unwrap().unwrap();
            let commit = commit_from(&json!({
                "run": run.as_str(), "owner": writer, "expected": head.version,
                "seq": head.seq + 1, "count": 1
            }));
            match store.commit(commit).await {
                Ok(_) => break,
                Err(StoreError::VersionMismatch { .. }) => conflicts += 1,
                Err(other) => panic!("{writer}: {other:?}"),
            }
        }
    }
    conflicts
}

/// A child process of a test.
struct Process {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: mpsc::Receiver<String>,
}

impl Process {
    fn spawn(role: &str, file: &Path, env: &[(&str, &str)]) -> Self {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["child", "--exact", "--nocapture", "--test-threads=1", "-q"])
            .env(ROLE, role)
            .env(FILE, file)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        for (name, value) in env {
            command.env(name, value);
        }
        let mut child = command.spawn().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (sender, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if let Some(message) = line.strip_prefix(MARKER) {
                    if sender.send(message.to_owned()).is_err() {
                        break;
                    }
                }
            }
        });
        Self {
            stdin: child.stdin.take(),
            child,
            lines,
        }
    }

    fn send(&mut self, line: &str) {
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{line}").unwrap();
        stdin.flush().unwrap();
    }

    fn receive(&self) -> Value {
        let line = self
            .lines
            .recv_timeout(PATIENCE)
            .expect("the child process answers");
        serde_json::from_str(&line).unwrap()
    }

    /// Send a command and return the reply.
    fn ask(&mut self, command: Value) -> Value {
        self.send(&command.to_string());
        self.receive()
    }

    /// Close the child's input and wait for it to exit successfully.
    fn finish(mut self) {
        drop(self.stdin.take());
        let status = self.child.wait().unwrap();
        assert!(status.success(), "the child process failed: {status}");
    }

    /// Kill the child (SIGKILL on Unix) and reap it.
    fn kill(mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// A commit of the parent, described like a command to a child.
async fn parent_commit(store: &SqliteStore, command: Value) -> Value {
    reply(store.commit(commit_from(&command)).await)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_processes_share_the_lease_the_version_and_the_log() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("shared.db");
    let run = run_id("shared");
    let parent = SqliteStore::open(&path).await.unwrap();
    parent
        .create(commit_from(&json!({
            "run": "shared", "owner": "parent", "expected": 0, "seq": 1, "count": 1,
            "lease": {"hold": 1000}
        })))
        .await
        .unwrap();

    let mut child = Process::spawn("server", &path, &[]);
    assert!(child.receive()["ready"].as_u64().is_some());

    // The parent's lease keeps the child out, of the lease and of commits.
    assert_eq!(
        child.ask(
            json!({"op": "acquire", "run": "shared", "owner": "child", "now": 10, "until": 2000})
        ),
        json!({"error": "owned"})
    );
    assert_eq!(
        child.ask(json!({"op": "commit", "run": "shared", "owner": "child", "expected": 1, "now": 10, "seq": 2, "count": 1})),
        json!({"error": "owned"})
    );
    // A forced commit (what `cancel` does) gets through, under the version check.
    assert_eq!(
        child.ask(json!({"op": "commit", "run": "shared", "owner": "child", "expected": 0, "now": 10, "force": true, "seq": 2, "count": 1})),
        json!({"error": "version_mismatch", "expected": 0, "actual": 1})
    );
    assert_eq!(
        child.ask(json!({"op": "commit", "run": "shared", "owner": "child", "expected": 1, "now": 10, "force": true, "seq": 2, "count": 1})),
        json!({"ok": 2})
    );
    // The parent read version 1 before: its commit is refused.
    assert_eq!(
        parent_commit(
            &parent,
            json!({"run": "shared", "owner": "parent", "expected": 1, "now": 20, "seq": 2, "count": 1})
        )
        .await,
        json!({"error": "version_mismatch", "expected": 1, "actual": 2})
    );
    let stored = parent.load(&run).await.unwrap().unwrap();
    assert_eq!((stored.version, stored.seq), (2, 2));
    assert_eq!(stored.record["by"], "child");
    assert_eq!(
        stored.lease.unwrap().owner,
        "parent",
        "a forced commit keeps the lease"
    );

    // The parent gives the lease up; the child takes it and keeps the parent out.
    parent.release(&run, "parent").await.unwrap();
    assert_eq!(
        child.ask(
            json!({"op": "acquire", "run": "shared", "owner": "child", "now": 20, "until": 2000})
        ),
        json!({"ok": 2})
    );
    assert_eq!(
        parent.acquire(&run, "parent", 30, 3000).await,
        Err(StoreError::Owned)
    );
    assert_eq!(
        child.ask(json!({"op": "commit", "run": "shared", "owner": "child", "expected": 2, "now": 40, "seq": 3, "count": 2})),
        json!({"ok": 3})
    );
    assert_eq!(
        parent_commit(
            &parent,
            json!({"run": "shared", "owner": "parent", "expected": 3, "now": 1999, "seq": 5, "count": 1})
        )
        .await,
        json!({"error": "owned"})
    );
    // At 2000 the child's lease has expired: the parent commits and holds the lease.
    assert_eq!(
        parent_commit(
            &parent,
            json!({"run": "shared", "owner": "parent", "expected": 3, "now": 2000, "seq": 5, "count": 1, "lease": {"hold": 5000}})
        )
        .await,
        json!({"ok": 4})
    );
    assert_eq!(
        child.ask(json!({"op": "commit", "run": "shared", "owner": "child", "expected": 4, "now": 4999, "seq": 6, "count": 1})),
        json!({"error": "owned"})
    );
    // Both processes read the same log, in the order the commits happened.
    let expected: Vec<Value> = [
        (1, "parent"),
        (2, "child"),
        (3, "child"),
        (4, "child"),
        (5, "parent"),
    ]
    .iter()
    .map(|(seq, author)| event(&run, *seq, author))
    .collect();
    assert_eq!(
        child.ask(json!({"op": "events", "run": "shared"})),
        json!({"ok": expected})
    );
    assert_eq!(parent.events(&run, 0, usize::MAX).await.unwrap(), expected);
    assert_eq!(
        child.ask(json!({"op": "load", "run": "shared"}))["ok"]["lease"],
        json!(["parent", 5000])
    );
    // At 5000 the parent's lease has expired in the child's eyes as well.
    assert_eq!(
        child.ask(
            json!({"op": "acquire", "run": "shared", "owner": "child", "now": 5000, "until": 6000})
        ),
        json!({"ok": 4})
    );
    child.send(&json!({"op": "exit"}).to_string());
    child.finish();
    assert_eq!(
        parent
            .load(&run)
            .await
            .unwrap()
            .unwrap()
            .lease
            .unwrap()
            .owner,
        "child"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writers_in_four_processes_build_one_contiguous_log() {
    let directory = TempDir::new().unwrap();
    // The file does not exist yet: the children and the parent create its schema concurrently.
    let path = directory.path().join("raced.db");
    let writers = ["w1", "w2", "w3"];
    let mut children: Vec<Process> = writers
        .iter()
        .map(|writer| Process::spawn("appender", &path, &[(WRITER, writer)]))
        .collect();
    let parent = SqliteStore::open_with(&path, patient()).await.unwrap();
    for child in &children {
        assert!(child.receive()["ready"].is_string());
    }
    let run = run_id("shared");
    parent
        .create(commit_from(
            &json!({"run": "shared", "owner": "parent", "expected": 0, "seq": 1, "count": 1}),
        ))
        .await
        .unwrap();
    for child in &mut children {
        child.send("go");
    }
    let mine = append_all(&parent, &run, "parent").await;
    let mut conflicts = mine;
    for child in &children {
        let done = child.receive();
        assert!(done["done"].is_string());
        conflicts += done["conflicts"].as_u64().unwrap();
    }
    for child in children {
        child.finish();
    }
    let log = parent.events(&run, 0, usize::MAX).await.unwrap();
    let total = 1 + 4 * APPENDS;
    assert_eq!(log.len() as u64, total);
    for (index, event) in log.iter().enumerate() {
        assert_eq!(event["seq"], json!(index as u64 + 1));
    }
    for author in ["parent", "w1", "w2", "w3"] {
        let count = log
            .iter()
            .filter(|event| event["data"]["author"] == author)
            .count() as u64;
        let expected = if author == "parent" {
            APPENDS + 1
        } else {
            APPENDS
        };
        assert_eq!(count, expected, "{author}");
    }
    let stored = parent.load(&run).await.unwrap().unwrap();
    assert_eq!((stored.version, stored.seq), (total, total));
    let mut runs: Vec<String> = parent
        .runs()
        .await
        .unwrap()
        .into_iter()
        .map(|run| run.as_str().to_owned())
        .collect();
    runs.sort();
    assert_eq!(runs, ["own_w1", "own_w2", "own_w3", "shared"]);
    println!(
        "{} appends by 4 processes, {conflicts} conflicts retried",
        4 * APPENDS
    );
}

// The exit test of weeks 4–5: stop while waiting for authorization, resume in another process,
// apply the approved change once.

const VERSION: &str = "1.2.3";

/// Deploys a version by appending a line to a file. Not idempotent: twice means two lines.
/// Reconciles by looking for its line.
struct Deploy {
    marker: PathBuf,
}

impl Deploy {
    fn line(args: &Map<String, Value>) -> String {
        format!(
            "deployed {}\n",
            args["version"].as_str().unwrap_or_default()
        )
    }

    fn lines(&self) -> String {
        std::fs::read_to_string(&self.marker).unwrap_or_default()
    }
}

#[async_trait::async_trait]
impl Tool for Deploy {
    fn spec(&self) -> ToolSpec {
        serde_json::from_value(json!({
            "name": "deploy",
            "description": "Deploy a version.",
            "input_schema": {"type": "object", "properties": {"version": {"type": "string"}}, "required": ["version"], "additionalProperties": false},
            "output_schema": {"type": "object", "properties": {"deployed": {"type": "string"}}, "required": ["deployed"], "additionalProperties": false},
            "effects": ["net"],
            "idempotent": false
        }))
        .unwrap()
    }

    async fn invoke(
        &self,
        call: ToolCall,
        _progress: ProgressSink,
        _cancel: CancelToken,
    ) -> Result<ToolOutput, ErrorObject> {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.marker)
            .map_err(|error| {
                ErrorObject::new(reins_protocol::ErrorCode::ToolFailed, error.to_string())
            })?;
        file.write_all(Self::line(&call.args).as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(|error| {
                ErrorObject::new(reins_protocol::ErrorCode::ToolFailed, error.to_string())
            })?;
        Ok(ToolOutput::new(json!({"deployed": call.args["version"]})))
    }

    async fn reconcile(&self, call: ToolCall) -> Reconciliation {
        if self.lines().contains(&Self::line(&call.args)) {
            Reconciliation::Applied(ToolOutput::new(json!({"deployed": call.args["version"]})))
        } else {
            Reconciliation::NotApplied
        }
    }
}

fn deploy_decide(call: DecideCall) -> Result<Decision, ErrorObject> {
    let next = match &call.event {
        ControllerEvent::Start => {
            json!({"type": "tool", "name": "deploy", "args": {"version": call.input["version"]}})
        }
        ControllerEvent::Tool {
            result: Ok(value), ..
        } => json!({"type": "finish", "output": {"deployed": value.value["deployed"]}}),
        ControllerEvent::Tool {
            result: Err(error), ..
        } => {
            json!({"type": "fail", "error": {"code": "blocked", "message": "the deploy failed", "data": {"cause": error.to_value()}}})
        }
        other => {
            json!({"type": "fail", "error": {"code": "internal", "message": format!("unexpected {}", other.event_type())}})
        }
    };
    let action: Action = serde_json::from_value(next).unwrap();
    Ok(Decision::new(call.state.clone(), action))
}

/// The same code in every process: an engine on the file with the deploy controller and tool.
async fn deploy_engine(path: &Path, marker: &Path, check: Arc<SchemaCheck>) -> Engine {
    let store = SqliteStore::open(path).await.unwrap();
    Engine::builder()
        .store(Arc::new(store))
        .tap(check)
        .controller("deployer", Arc::new(FnController::new(deploy_decide)))
        .tool(Arc::new(Deploy {
            marker: marker.to_path_buf(),
        }))
        .build()
        .unwrap()
}

fn deploy_params() -> StartParams {
    StartParams {
        task: Task::new(json!({"version": VERSION})),
        config: serde_json::from_value(json!({
            "version": 1,
            "controller": {"kind": "builtin", "name": "deployer"},
            "tools": ["deploy"],
            "policy": {"default": "allow", "rules": [{"tool": "deploy", "decision": "defer"}]},
            "grants": ["net"]
        }))
        .unwrap(),
        run: Some(run_id("deploy")),
    }
}

/// Process A: start the run, wait until it asks for approval, report, then exit as told.
async fn request_approval(path: &Path) {
    let marker = PathBuf::from(std::env::var(MARKER_FILE).unwrap());
    let check = Arc::new(SchemaCheck::new());
    let engine = deploy_engine(path, &marker, check.clone()).await;
    let run = run_id("deploy");
    engine.start(deploy_params()).await.unwrap();
    let waiting = engine.result(&run, Some(60_000)).await.unwrap();
    assert_eq!(waiting.status, RunStatus::AwaitingApproval, "{waiting:?}");
    assert_eq!(waiting.pending.len(), 1);
    check.assert_clean();
    say(&json!({
        "status": waiting.status,
        "request": waiting.pending[0].id().as_str(),
        "pid": std::process::id(),
    }));
    // `close`: shut the engine down and exit. Anything else (`hold`): wait to be killed.
    match read_line().await.as_deref() {
        Some("close") => engine.shutdown().await,
        _ => {
            read_line().await;
        }
    }
}

fn essence(result: &ResultResult) -> Value {
    json!({
        "status": result.status,
        "output": result.output,
        "error": result.error,
        "steps": result.usage.steps,
        "pending": result.pending.len(),
        "evidence": result.evidence.len(),
    })
}

/// Process A asks for approval and stops (cleanly or killed); process B (this one) resolves and
/// finishes the run. Returns B's result and the durable events.
async fn stop_then_resume_elsewhere(kill: bool) -> (ResultResult, Vec<Value>) {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("runs.db");
    let marker = directory.path().join("deployed.txt");
    let marker_text = marker.display().to_string();

    let mut first = Process::spawn("requester", &path, &[(MARKER_FILE, marker_text.as_str())]);
    let report = first.receive();
    assert_eq!(report["status"], "awaiting_approval");
    assert_ne!(report["pid"], json!(std::process::id()));
    if kill {
        first.send("hold");
        first.kill();
    } else {
        first.send("close");
        first.finish();
    }
    assert!(!marker.exists(), "nothing was deployed without an approval");

    // Process B: a new engine on the same file, as a new host would start it.
    let check = Arc::new(SchemaCheck::new());
    let engine = deploy_engine(&path, &marker, check.clone()).await;
    let run = run_id("deploy");
    let pending = engine.pending(&run).await.unwrap();
    assert_eq!(pending.len(), 1);
    let request: &RequestId = pending[0].id();
    assert_eq!(request.as_str(), report["request"].as_str().unwrap());
    let mut allow = ApprovalResponse::allow();
    allow.identity = Some("release-manager".into());
    engine
        .resolve(&run, request, ResolveResponse::Approval(allow.clone()))
        .await
        .unwrap();
    let result = engine.result(&run, Some(60_000)).await.unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(result.output, Some(json!({"deployed": VERSION})));
    // The approved change happened once.
    assert_eq!(
        std::fs::read_to_string(&marker).unwrap(),
        format!("deployed {VERSION}\n")
    );
    // A second answer to the same request is a duplicate.
    let again = engine
        .resolve(&run, request, ResolveResponse::Approval(allow))
        .await
        .unwrap_err();
    assert_eq!(again.code().as_str(), "already_resolved");
    let page = engine.events(&run, 0, Some(1000), None).await.unwrap();
    let events: Vec<Value> = page
        .events
        .iter()
        .map(|event| serde_json::to_value(event).unwrap())
        .collect();
    check.assert_clean();
    engine.shutdown().await;

    // A third process reads what happened from the file alone.
    let store = SqliteStore::open(&path).await.unwrap();
    let effects = store.effects(&run).await.unwrap();
    let deploys: Vec<_> = effects
        .iter()
        .filter(|effect| effect.name.as_deref() == Some("deploy"))
        .collect();
    assert_eq!(deploys.len(), 1, "{effects:#?}");
    assert_eq!(
        deploys[0].result,
        Some(json!({"value": {"deployed": VERSION}}))
    );
    assert_eq!(store.head(&run).await.unwrap().unwrap().lease, None);
    (result, events)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_waiting_for_approval_is_finished_by_another_process_once() {
    let (closed, closed_events) = stop_then_resume_elsewhere(false).await;
    let (killed, killed_events) = stop_then_resume_elsewhere(true).await;
    assert_eq!(essence(&closed), essence(&killed));
    for events in [&closed_events, &killed_events] {
        for (index, event) in events.iter().enumerate() {
            assert_eq!(event["seq"], json!(index as u64 + 1));
        }
        let count = |kind: &str| events.iter().filter(|event| event["type"] == kind).count();
        assert_eq!(count("approval.requested"), 1);
        assert_eq!(count("approval.resolved"), 1);
        assert_eq!(count("tool.completed"), 1);
        assert_eq!(count("run.completed"), 1);
        assert_eq!(count("tool.failed") + count("run.failed"), 0);
    }
    let types = |events: &[Value]| -> Vec<String> {
        events
            .iter()
            .map(|event| event["type"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(types(&closed_events), types(&killed_events));
}

// ------------------------------------------------------------------------------------------------
// A process killed while its parent run waits to join its children (revision 1.4, sections 10.8
// and 10.11).

const FAMILY: [&str; 3] = ["a", "b", "c"];

/// spawn a, b, c (two slots) → join → finish with what was joined.
fn family_decide(call: DecideCall) -> Result<Decision, ErrorObject> {
    let mut state = call.state.clone();
    let step = state.get("step").and_then(Value::as_u64).unwrap_or(0);
    state.insert("step".into(), json!(step + 1));
    let event = serde_json::to_value(&call.event).unwrap();
    let next = match (step, event.get("error")) {
        (0, _) => {
            let children: Vec<Value> = FAMILY
                .iter()
                .map(|key| json!({"key": key, "controller": "asker", "input": key}))
                .collect();
            json!({"type": "spawn", "children": children})
        }
        (1, None) => json!({"type": "join"}),
        (2, None) => {
            let joined: Vec<Value> = event["value"]["children"]
                .as_array()
                .unwrap()
                .iter()
                .map(|child| json!({"key": child["key"], "status": child["status"], "output": child["output"]}))
                .collect();
            json!({"type": "finish", "output": joined})
        }
        _ => {
            json!({"type": "fail", "error": {"code": "internal", "message": format!("unexpected at step {step}: {event}")}})
        }
    };
    let action: Action = serde_json::from_value(next).unwrap();
    Ok(Decision::new(state, action))
}

/// Asks its host for an answer, then finishes with it.
fn asker_decide(call: DecideCall) -> Result<Decision, ErrorObject> {
    let next = match &call.event {
        ControllerEvent::Start => json!({"type": "input", "prompt": "an answer, please"}),
        ControllerEvent::Input { result: Ok(value) } => json!({"type": "finish", "output": value}),
        other => {
            json!({"type": "fail", "error": {"code": "internal", "message": format!("unexpected {}", other.event_type())}})
        }
    };
    let action: Action = serde_json::from_value(next).unwrap();
    Ok(Decision::new(Map::new(), action))
}

/// The same code in every process: an engine on the file with the family's controllers. Short
/// leases and a quick watch keep the test fast.
async fn family_engine(path: &Path, check: Arc<SchemaCheck>) -> Engine {
    let store = SqliteStore::open(path).await.unwrap();
    let all = reins_protocol::capability::CapabilitySet::all();
    Engine::builder()
        .store(Arc::new(store))
        .tap(check)
        .lease_ms(300)
        .watch_ms(10)
        .controller(
            "family",
            Arc::new(FnController::new(family_decide).with_capabilities(all)),
        )
        .controller(
            "asker",
            Arc::new(FnController::new(asker_decide).with_capabilities(all)),
        )
        .build()
        .unwrap()
}

fn family_params() -> StartParams {
    StartParams {
        task: Task::new(json!({})),
        config: serde_json::from_value(json!({
            "version": 1,
            "controller": {"kind": "builtin", "name": "family"},
            "policy": {"default": "allow"},
            "budget": {"max_steps": 30, "max_concurrency": 2}
        }))
        .unwrap(),
        run: Some(run_id("family")),
    }
}

fn family_child(key: &str) -> RunId {
    run_id(&format!("family/0/{key}"))
}

/// The types of a run's durable events.
async fn family_log(engine: &Engine, run: &RunId) -> Vec<String> {
    match engine.events(run, 0, Some(1000), None).await {
        Ok(page) => page
            .events
            .iter()
            .map(|event| event.event_type().to_owned())
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// Process A: start the parent, wait until it joins while `a` and `b` wait for their answers and
/// `c` for a slot, report, then wait to be killed.
async fn join_then_wait(path: &Path) {
    let check = Arc::new(SchemaCheck::new());
    let engine = family_engine(path, check.clone()).await;
    let parent = run_id("family");
    engine.start(family_params()).await.unwrap();
    let deadline = std::time::Instant::now() + PATIENCE;
    loop {
        assert!(
            std::time::Instant::now() < deadline,
            "the family never settled"
        );
        let joining = family_log(&engine, &parent)
            .await
            .iter()
            .filter(|kind| kind.as_str() == "step.decided")
            .count()
            == 2;
        let mut asking = 0;
        for key in ["a", "b"] {
            if let Ok(result) = engine.result(&family_child(key), None).await {
                asking += usize::from(result.status == RunStatus::AwaitingInput);
            }
        }
        let waiting = family_log(&engine, &family_child("c")).await == ["run.started"];
        if joining && asking == 2 && waiting {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    check.assert_clean();
    say(&json!({"joining": true, "pid": std::process::id()}));
    // Wait to be killed.
    read_line().await;
    read_line().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_killed_process_during_a_join_is_completed_by_another() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("runs.db");
    let mut first = Process::spawn("joiner", &path, &[]);
    let report = first.receive();
    assert_eq!(report["joining"], true);
    assert_ne!(report["pid"], json!(std::process::id()));
    first.send("hold");
    first.kill();

    // Process B: a new engine on the same file resumes the parent at once (the dead process's
    // owner lock is free) and answers each child as it asks.
    let check = Arc::new(SchemaCheck::new());
    let engine = family_engine(&path, check.clone()).await;
    let parent = run_id("family");
    let resumed = engine.resume(&parent).await.unwrap();
    assert_eq!(resumed.status, RunStatus::Running);
    let deadline = std::time::Instant::now() + PATIENCE;
    let mut answered = Vec::new();
    loop {
        assert!(
            std::time::Instant::now() < deadline,
            "the family never finished"
        );
        if engine
            .result(&parent, None)
            .await
            .unwrap()
            .status
            .is_final()
        {
            break;
        }
        for key in FAMILY {
            let run = family_child(key);
            let Ok(pending) = engine.pending(&run).await else {
                continue;
            };
            for request in pending {
                let answer = ResolveResponse::Input(reins_protocol::host::InputResponse::new(
                    json!({"answer": key}),
                ));
                match engine.resolve(&run, request.id(), answer).await {
                    Ok(_) => answered.push(key),
                    Err(error) => assert_eq!(error.code().as_str(), "already_resolved"),
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    answered.sort_unstable();
    assert_eq!(answered, FAMILY, "each child asked once");

    let result = engine.result(&parent, None).await.unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    let joined: Vec<Value> = FAMILY
        .iter()
        .map(|key| json!({"key": key, "status": "completed", "output": {"answer": key}}))
        .collect();
    assert_eq!(result.output, Some(Value::Array(joined)));
    let log = family_log(&engine, &parent).await;
    let count = |log: &[String], kind: &str| log.iter().filter(|found| *found == kind).count();
    assert_eq!(count(&log, "run.resumed"), 1);
    assert_eq!(count(&log, "child.started"), FAMILY.len(), "{log:?}");
    assert_eq!(count(&log, "child.finished"), FAMILY.len(), "{log:?}");
    assert_eq!(log.last().map(String::as_str), Some("run.completed"));
    for key in FAMILY {
        let log = family_log(&engine, &family_child(key)).await;
        assert_eq!(count(&log, "run.started"), 1, "{key}: {log:?}");
        assert_eq!(count(&log, "input.requested"), 1, "{key}: {log:?}");
        assert_eq!(
            log.last().map(String::as_str),
            Some("run.completed"),
            "{key}"
        );
        assert_eq!(count(&log, "run.failed"), 0, "{key}");
    }
    check.assert_clean();
    engine.shutdown().await;

    // A third process reads the tree from the file alone: each child once, nothing leased.
    let store = SqliteStore::open(&path).await.unwrap();
    let mut runs: Vec<String> = store
        .runs()
        .await
        .unwrap()
        .iter()
        .map(|run| run.as_str().to_owned())
        .collect();
    runs.sort();
    assert_eq!(runs, ["family", "family/0/a", "family/0/b", "family/0/c"]);
    for run in &runs {
        let head = store.head(&run_id(run)).await.unwrap().unwrap();
        assert_eq!(head.status, Some(RunStatus::Completed), "{run}");
        assert_eq!(head.lease, None, "{run}");
    }
    assert!(store.active_runs().await.unwrap().is_empty());
}

// ------------------------------------------------------------------------------------------------
// Two processes cascade one tree at once (revision 1.4, section 10.11)

/// Process B or C: on `go`, cancel the parent, resume it (which cascades its end when it is
/// final) and recover what can be recovered until every run of the tree has ended, as two
/// runtimes on one file do; then report and wait for `exit`.
async fn cascade_on_go(path: &Path) {
    let check = Arc::new(SchemaCheck::new());
    let engine = family_engine(path, check.clone()).await;
    let parent = run_id("family");
    say(&json!({"ready": std::process::id()}));
    assert_eq!(read_line().await.as_deref(), Some("go"));
    let outcome = |result: reins_core::Result<reins_protocol::host::RunSnapshot>| match result {
        Ok(snapshot) => json!(snapshot.status.as_str()),
        Err(error) => json!(error.code().as_str()),
    };
    let cancelled = outcome(
        engine
            .cancel(&parent, Some("the family is not needed".into()))
            .await,
    );
    let resumed = outcome(engine.resume(&parent).await);
    let deadline = std::time::Instant::now() + PATIENCE;
    loop {
        assert!(std::time::Instant::now() < deadline, "the tree never ended");
        let mut ended = true;
        for run in std::iter::once(parent.clone()).chain(FAMILY.iter().map(|key| family_child(key)))
        {
            let status = engine.result(&run, None).await.map(|result| result.status);
            ended &= status.is_ok_and(RunStatus::is_final);
        }
        if ended {
            break;
        }
        // Runs leased by the other process are refused; that is the point.
        let _ = engine.recover_all().await;
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    check.assert_clean();
    say(&json!({"cancel": cancelled, "resume": resumed, "pid": std::process::id()}));
    read_line().await;
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_processes_cascade_one_tree_at_once() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("runs.db");
    // Process A builds the tree to its join (`a` and `b` wait for answers, `c` for a slot) and is
    // killed there.
    let mut first = Process::spawn("joiner", &path, &[]);
    assert_eq!(first.receive()["joining"], true);
    first.send("hold");
    first.kill();

    // B and C cancel the parent at the same moment and cascade.
    let mut cascaders: Vec<Process> = (0..2)
        .map(|_| Process::spawn("cascader", &path, &[]))
        .collect();
    for process in &cascaders {
        assert!(process.receive()["ready"].is_u64());
    }
    for process in &mut cascaders {
        process.send("go");
    }
    let reports: Vec<Value> = cascaders.iter().map(Process::receive).collect();
    for process in &mut cascaders {
        process.send("exit");
    }
    for process in cascaders {
        process.finish();
    }
    assert_ne!(reports[0]["pid"], reports[1]["pid"]);

    // The file alone tells the rest.
    let store = SqliteStore::open(&path).await.unwrap();
    let mut runs: Vec<String> = store
        .runs()
        .await
        .unwrap()
        .iter()
        .map(|run| run.as_str().to_owned())
        .collect();
    runs.sort();
    assert_eq!(
        runs,
        ["family", "family/0/a", "family/0/b", "family/0/c"],
        "{reports:?}"
    );
    let parent = run_id("family");
    let log = |events: &[Value]| -> Vec<String> {
        events
            .iter()
            .map(|event| event["type"].as_str().unwrap().to_owned())
            .collect()
    };
    let ends = ["run.completed", "run.failed", "run.cancelled"];
    for run in &runs {
        let id = run_id(run);
        let events = store.events(&id, 0, usize::MAX).await.unwrap();
        for (index, event) in events.iter().enumerate() {
            assert_eq!(
                event["seq"],
                json!(index as u64 + 1),
                "{run}: a contiguous log"
            );
        }
        let types = log(&events);
        let ended: Vec<&String> = types
            .iter()
            .filter(|kind| ends.contains(&kind.as_str()))
            .collect();
        assert_eq!(
            ended,
            ["run.cancelled"],
            "{run}: one end, a cancel: {types:?}"
        );
        assert_eq!(
            types.last().map(String::as_str),
            Some("run.cancelled"),
            "{run}"
        );
        assert_eq!(
            types.iter().filter(|kind| *kind == "run.started").count(),
            1,
            "{run}: {types:?}"
        );
        let head = store.head(&id).await.unwrap().unwrap();
        assert_eq!(head.status, Some(RunStatus::Cancelled), "{run}");
        assert_eq!(head.lease, None, "{run}: nothing stays leased");
        if id != parent {
            let cancelled = events.last().unwrap();
            let reason = serde_json::to_string(cancelled).unwrap();
            assert!(
                reason.contains("the parent run family ended"),
                "{run}: cancelled for its parent: {cancelled}"
            );
        }
    }
    assert!(store.active_runs().await.unwrap().is_empty());
    // The parent's end was committed once (its log above), and each process saw it cancelled
    // after its own cancel and its resume, which cascaded it.
    for report in &reports {
        assert_eq!(report["cancel"], "cancelled", "{reports:?}");
        assert_eq!(report["resume"], "cancelled", "{reports:?}");
    }
}
