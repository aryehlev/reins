//! The language servers of the settings (`lsp.servers`) in a runtime: their tools exist when one is
//! configured, they answer about the files of the run as they are, and no server outlives its
//! directory, its run or its runtime.
//!
//! The language server is this binary itself, playing the one of the tests of `reins-lsp`, so the
//! tests run everywhere, without a network and without anything installed.

#[path = "../../adapters/tools/tests/launcher/mod.rs"]
mod launcher;
#[path = "../../adapters/lsp/tests/server/mod.rs"]
mod server;
mod support;

use std::path::{Path, PathBuf};
use std::process::{ExitCode, Stdio};
use std::sync::Arc;
use std::time::Duration;

use reins_core::time::{ManualClock, SystemClock};
use reins_runtime::{serve, RuntimeOptions, Settings};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

use launcher::{block_on, launcher as this_binary, Test};
use server::{Behaviour, Kind, SERVER};
use support::{plain_tool, start_params, Host, WAIT};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    server::dispatch(&args);
    if let [WORKER, port] = args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        worker(port.parse().unwrap());
    }
    launcher::run(TESTS)
}

macro_rules! tests {
    ($($name:ident),* $(,)?) => {
        const TESTS: &[Test] = &[$(Test {
            name: stringify!($name),
            run: || block_on(async {
                let test = tokio::time::timeout(6 * WAIT, $name());
                test.await.expect("the test ends in time")
            }),
        }),*];
    };
}

tests![
    the_tools_are_there_when_a_server_is_configured,
    a_run_asks_and_patches_and_asks_again,
    the_server_of_a_users_directory_serves_the_next_run,
    a_workspace_is_discarded_while_a_server_runs_in_it,
    working_copies_are_kept_until_the_server_in_them_has_ended,
    a_stopped_runtime_leaves_no_server_behind,
    a_dropped_runtime_leaves_no_server_behind,
    a_killed_runtime_leaves_no_server_behind,
    the_log_says_why_a_server_ended,
    a_program_that_is_not_installed_fails_the_call,
    a_run_that_may_not_run_programs_may_not_ask,
    the_limits_of_commands_are_not_for_servers,
    a_variable_that_is_not_set_stops_the_runtime,
    // A run that is opened again.
    an_old_activation_leaves_the_server_of_the_new_one,
];

// ----------------------------------------------------------------------------------------
// The bench

/// The whole project: `cry` is declared in `a.go` and used in `b/b.go`.
const PROJECT: [(&str, &str); 3] = [
    ("go.mod", "module m\n"),
    ("a.go", "def cry\n"),
    ("b/b.go", "use cry\n"),
];

/// A project, a state directory, and where the servers connect to.
struct Bench {
    dir: TempDir,
    project: PathBuf,
    listener: TcpListener,
}

impl Bench {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        for (path, text) in PROJECT {
            let path = project.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        Self {
            project,
            listener: TcpListener::bind("127.0.0.1:0").await.unwrap(),
            dir,
        }
    }

    /// Settings with a server that plays gopls and does what `behaviour` says; `lsp` and `extra`
    /// are added to the group and to the settings.
    fn settings(&self, behaviour: Behaviour, lsp: Value, extra: Value) -> Value {
        let behaviour = Behaviour {
            kind: Kind::Gopls,
            port: self.listener.local_addr().unwrap().port(),
            ..behaviour
        };
        let behaviour = serde_json::to_string(&behaviour).unwrap();
        let command = json!([this_binary(), SERVER, behaviour]);
        let mut settings = json!({
            "state_dir": self.dir.path().join("state"),
            "lsp": {"servers": {"go": {"preset": "gopls", "command": command}}},
        });
        settings["lsp"]
            .as_object_mut()
            .unwrap()
            .extend(lsp.as_object().cloned().unwrap_or_default());
        settings
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().cloned().unwrap_or_default());
        settings
    }

    /// A runtime with a server that does everything right.
    async fn runtime(&self) -> Arc<Host> {
        runtime(self.settings(Behaviour::default(), json!({}), json!({}))).await
    }

    /// The next server, or child of one, that was started.
    async fn peer(&self) -> Peer {
        let accepted = tokio::time::timeout(WAIT, self.listener.accept());
        Peer::new(accepted.await.expect("a server is started").unwrap().0).await
    }

    /// No server was started that [`peer`](Self::peer) has not given: connections are accepted in
    /// their order, and the next one is the test's own.
    async fn no_other_server(&self) {
        let address = self.listener.local_addr().unwrap();
        let mut mark = TcpStream::connect(address).await.unwrap();
        mark.write_all(b"{\"event\": \"mark\"}\n").await.unwrap();
        assert_eq!(self.peer().await.first["event"], "mark");
    }

    fn workspace(&self, kind: &str) -> Value {
        let grants = ["fs.read", "fs.write", "exec"];
        json!({"kind": kind, "root": self.project, "grants": grants})
    }

    /// Start `run` in a workspace of `kind`; the test is its controller.
    async fn start(&self, host: &Arc<Host>, run: &str, kind: &str) -> Run {
        let params = start_params(run, json!({}), config(), Some(self.workspace(kind)));
        Run::start(host, run, params).await
    }
}

/// A runtime with these settings and the binary's launcher, and its host.
async fn runtime(settings: Value) -> Arc<Host> {
    let host = Host::with(options(settings));
    host.hello(json!({"controllers": [{"name": "driver"}]}))
        .await;
    host
}

fn options(settings: Value) -> RuntimeOptions {
    let settings = Settings::from_json(&settings.to_string()).expect("valid settings");
    RuntimeOptions::new(settings).with_worker_launcher(env!("CARGO_BIN_EXE_reins-runtime"))
}

fn config() -> Value {
    json!({
        "version": 1,
        "controller": {"kind": "host", "name": "driver"},
        "tools": [
            "code.references", "code.diagnostics", "workspace.apply_patch", "workspace.fork",
            "workspace.discard",
        ],
        "grants": ["fs.read", "fs.write", "exec"],
        "policy": {"default": "allow"},
    })
}

/// A server that runs, seen from the test: it holds a connection.
struct Peer {
    /// What it said first: what it is, and for a server where it runs.
    first: Value,
    lines: Lines<BufReader<OwnedReadHalf>>,
    orders: OwnedWriteHalf,
}

impl Peer {
    async fn new(stream: TcpStream) -> Self {
        let (reads, orders) = stream.into_split();
        let mut peer = Self {
            first: Value::Null,
            lines: BufReader::new(reads).lines(),
            orders,
        };
        peer.first = peer.line().await.expect("it says what it is");
        peer
    }

    /// The next thing it says; `None` when its process has ended.
    async fn line(&mut self) -> Option<Value> {
        let line = tokio::time::timeout(WAIT, self.lines.next_line());
        // The connection of a process that was killed may be reset.
        let line = line.await.expect("it says something or ends").ok()??;
        Some(serde_json::from_str(&line).unwrap())
    }

    /// Whether the process of a server runs: it answers, or its connection ends.
    async fn runs(&mut self) -> bool {
        let _ = self.orders.write_all(b"{\"do\": \"echo\"}\n").await;
        while let Some(line) = self.line().await {
            if line["do"] == "echo" {
                return true;
            }
        }
        false
    }

    async fn ends(&mut self) {
        while self.line().await.is_some() {}
    }

    fn directory(&self) -> &Path {
        Path::new(self.first["directory"].as_str().unwrap())
    }
}

/// A run whose controller is the test.
struct Run {
    host: Arc<Host>,
    name: String,
    /// The decide request that waits for the next action.
    decide: Value,
}

impl Run {
    async fn start(host: &Arc<Host>, name: &str, params: Value) -> Self {
        host.ok("start", params).await;
        let decide = host.next_request().await;
        assert_eq!(decide["run"], name, "{decide}");
        Self {
            host: host.clone(),
            name: name.to_owned(),
            decide,
        }
    }

    /// The event of a call of `tool` in the workspace `workspace`, the run's own when null.
    async fn call_in(&mut self, workspace: Value, tool: &str, args: Value) -> Value {
        let mut action = json!({"type": "tool", "name": tool, "args": args});
        if !workspace.is_null() {
            action["workspace"] = workspace;
        }
        self.host.decide(&self.decide, json!({}), action).await;
        self.decide = self.host.next_request().await;
        self.decide["event"].clone()
    }

    /// The value of a call that must succeed.
    async fn call(&mut self, tool: &str, args: Value) -> Value {
        let event = self.call_in(Value::Null, tool, args).await;
        assert!(event["error"].is_null(), "{tool}: {event}");
        event["value"].clone()
    }

    /// Where `cry` is, by the server: the answer must be complete.
    async fn cries(&mut self) -> Vec<String> {
        let answer = self.call("code.references", cry()).await;
        places(&answer)
    }

    async fn finish(self) {
        let done = json!({"type": "finish", "output": "done"});
        self.host.decide(&self.decide, json!({}), done).await;
        let result = self.host.settle(&self.name).await;
        assert_eq!(result["status"], "completed", "{result}");
    }
}

/// The arguments that ask for the uses of `cry`.
fn cry() -> Value {
    json!({"path": "a.go", "line": 1, "symbol": "cry"})
}

/// `path:line` of each location of a complete answer.
fn places(answer: &Value) -> Vec<String> {
    assert_eq!(answer["complete"], true, "{answer}");
    let place = |item: &Value| format!("{}:{}", item["path"].as_str().unwrap(), item["line"]);
    let locations = answer["locations"].as_array().unwrap();
    locations.iter().map(place).collect()
}

// ----------------------------------------------------------------------------------------
// The tools

async fn the_tools_are_there_when_a_server_is_configured() {
    let bench = Bench::new().await;
    let mut asks = config();
    asks["tools"] = json!(["code.symbols"]);
    let start = |run: &str| start_params(run, json!({}), asks.clone(), None);
    let serves = json!({
        "controllers": [{"name": "driver"}],
        "tools": [plain_tool("code.symbols", true)],
    });

    let without = Host::with(options(json!({})));
    without
        .hello(json!({"controllers": [{"name": "driver"}]}))
        .await;
    let error = without.err("start", start("r1")).await;
    assert_eq!(error["code"], "validation_failed", "{error}");
    assert_eq!(error["data"]["path"], "/config/tools/0", "{error}");
    let unknown = "unknown tool code.symbols; the tools of language servers need the setting \
                   lsp.servers, which is missing or empty";
    assert_eq!(error["data"]["reason"], unknown, "{error}");
    without.close().await;
    // The name is free for the host then.
    let without = Host::with(options(json!({})));
    without.hello(serves.clone()).await;
    without.ok("start", start("r1")).await;
    without.close().await;

    let settings = bench.settings(Behaviour::default(), json!({}), json!({}));
    let with = Host::with(options(settings.clone()));
    with.hello(json!({"controllers": [{"name": "driver"}]}))
        .await;
    with.ok("start", start("r1")).await;
    with.close().await;
    let with = Host::with(options(settings));
    with.hello(serves).await;
    let error = with.err("start", start("r1")).await;
    let twice = "the tool code.symbols is provided twice: by the host and the runtime";
    assert_eq!(error["data"]["reason"], twice, "{error}");
    with.close().await;
    // A server is started for a question, not for a run.
    bench.no_other_server().await;
}

async fn a_run_asks_and_patches_and_asks_again() {
    let bench = Bench::new().await;
    let host = bench.runtime().await;
    let mut run = bench.start(&host, "r1", "disposable").await;
    let first = run.call("code.references", cry()).await;
    assert_eq!(places(&first), ["a.go:1", "b/b.go:1"]);
    let mut peer = bench.peer().await;
    let problems = run.call("code.diagnostics", json!({})).await;
    assert_eq!(problems["diagnostics"], json!([]), "{problems}");

    let patch = "--- a/b/b.go\n+++ b/b/b.go\n@@ -1 +1,3 @@\n use cry\n+use lost\n+use cry\n";
    run.call("workspace.apply_patch", json!({ "patch": patch }))
        .await;
    let second = run.call("code.references", cry()).await;
    assert_eq!(places(&second), ["a.go:1", "b/b.go:1", "b/b.go:3"]);
    assert_ne!(first["revision"], second["revision"]);
    let problems = run.call("code.diagnostics", json!({})).await;
    let message = &problems["diagnostics"][0]["message"];
    assert_eq!(message, "lost is not declared", "{problems}");

    // The workspace is the run's own, so nobody else needs its server.
    assert!(peer.runs().await);
    run.finish().await;
    peer.ends().await;
    bench.no_other_server().await;
    host.close().await;
    host.assert_clean();
}

async fn the_server_of_a_users_directory_serves_the_next_run() {
    let bench = Bench::new().await;
    let host = bench.runtime().await;
    let mut run = bench.start(&host, "r1", "local").await;
    assert_eq!(run.cries().await, ["a.go:1", "b/b.go:1"]);
    let mut peer = bench.peer().await;
    run.finish().await;
    std::fs::write(bench.project.join("c.go"), "use cry\n").unwrap();
    let mut run = bench.start(&host, "r2", "local").await;
    assert_eq!(run.cries().await, ["a.go:1", "b/b.go:1", "c.go:1"]);
    bench.no_other_server().await;
    host.close().await;
    assert!(!peer.runs().await);
    host.assert_clean();
}

async fn a_workspace_is_discarded_while_a_server_runs_in_it() {
    let bench = Bench::new().await;
    let host = bench.runtime().await;
    let mut run = bench.start(&host, "r1", "disposable").await;
    run.cries().await;
    let mut own = bench.peer().await;
    let fork = run.call("workspace.fork", json!({})).await["workspace"].clone();
    let answer = run.call_in(fork.clone(), "code.references", cry()).await;
    assert_eq!(places(&answer["value"]), ["a.go:1", "b/b.go:1"]);
    let mut forked = bench.peer().await;
    assert!(forked.runs().await && forked.directory().exists());

    let discard = run
        .call_in(fork.clone(), "workspace.discard", json!({}))
        .await;
    assert_eq!(discard["value"]["discarded"], fork, "{discard}");
    // Without the guard around the workspaces it still runs here.
    assert!(!forked.runs().await);
    assert!(!forked.directory().exists());
    assert!(own.runs().await);
    run.finish().await;
    host.close().await;
    host.assert_clean();
}

/// The sweeper deletes the working copies of a run whose server takes its time to end.
async fn working_copies_are_kept_until_the_server_in_them_has_ended() {
    let bench = Bench::new().await;
    let stays = Behaviour {
        stays: true,
        ..Behaviour::default()
    };
    let retention = json!({"workspaces_after_ms": 1_000, "sweep_interval_ms": 1_000});
    let settings = bench.settings(
        stays,
        json!({"stop_ms": 1_000}),
        json!({"retention": retention}),
    );
    let clock = Arc::new(ManualClock::new(reins_core::time::Clock::now_ms(
        &SystemClock,
    )));
    let host = Host::with(options(settings).with_clock(clock.clone()));
    host.hello(json!({"controllers": [{"name": "driver"}]}))
        .await;
    let mut run = bench.start(&host, "r1", "disposable").await;
    run.cries().await;
    let mut peer = bench.peer().await;
    run.finish().await;
    clock.advance(5_000);
    let gone = async {
        while peer.directory().exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(WAIT, gone)
        .await
        .expect("the sweeper removes the copy");
    assert!(!peer.runs().await);
    host.close().await;
}

// ----------------------------------------------------------------------------------------
// The end of the runtime

/// A server that does not react to anything but signals, with a child.
fn stubborn() -> Behaviour {
    Behaviour {
        stays: true,
        child: true,
        ..Behaviour::default()
    }
}

/// The processes of a [`stubborn`] server.
async fn stubborn_peers(bench: &Bench) -> [Peer; 2] {
    [bench.peer().await, bench.peer().await]
}

async fn a_stopped_runtime_leaves_no_server_behind() {
    let bench = Bench::new().await;
    // It takes two of its times to end, which is longer than the workers and MCP servers get.
    let settings = bench.settings(
        stubborn(),
        json!({"stop_ms": 1_200}),
        json!({"workers": {"stop_ms": 1}, "mcp": {"stop_ms": 1}}),
    );
    let host = runtime(settings).await;
    let mut run = bench.start(&host, "r1", "local").await;
    run.cries().await;
    let mut peers = stubborn_peers(&bench).await;
    host.close().await;
    // The runtime has waited for it.
    assert!(!peers[0].runs().await);
    for peer in &mut peers {
        peer.ends().await;
    }
    host.assert_clean();
}

async fn a_dropped_runtime_leaves_no_server_behind() {
    let bench = Bench::new().await;
    let host = bench.runtime().await;
    let mut run = bench.start(&host, "r1", "local").await;
    run.cries().await;
    let mut peer = bench.peer().await;
    host.abandon().await;
    peer.ends().await;
}

/// The runtime is a process of its own here. Its launcher ends the server, or on Windows the job of
/// the two: the server does not care that its input ends.
async fn a_killed_runtime_leaves_no_server_behind() {
    let bench = Bench::new().await;
    let settings = bench.settings(stubborn(), json!({}), json!({}));
    let mut asked = Asked::new(&bench, &settings).await;
    assert_eq!(places(&asked.event["value"]), ["a.go:1", "b/b.go:1"]);
    let mut peers = stubborn_peers(&bench).await;
    asked.runtime.kill().await.unwrap();
    for peer in &mut peers {
        peer.ends().await;
    }
}

/// What the standard error of a server says goes line by line where the runtime's own lines go.
async fn the_log_says_why_a_server_ended() {
    let bench = Bench::new().await;
    let exits = Behaviour {
        exits_in: vec!["textDocument/references".to_owned()],
        floods: 1,
        ..Behaviour::default()
    };
    let settings = bench.settings(exits, json!({}), json!({"log": true}));
    let asked = Asked::new(&bench, &settings).await;
    assert_eq!(
        asked.event["error"]["message"],
        "go exited; use workspace.search instead"
    );
    drop(asked.input);
    let output = tokio::time::timeout(WAIT, asked.runtime.wait_with_output()).await;
    let log = String::from_utf8(output.unwrap().unwrap().stderr).unwrap();
    let lines: Vec<&str> = log
        .lines()
        .filter_map(|line| line.strip_prefix("reins-runtime: [language servers] "))
        .collect();
    assert!(lines[0].starts_with("go exited"), "{log}");
    assert!(
        lines.last().unwrap().ends_with("a secret of the project"),
        "{log}"
    );
    assert!(
        log.lines().all(|line| line.starts_with("reins-runtime: ")),
        "{log}"
    );
}

/// The binary in a process of its own, after one question of one run.
struct Asked {
    runtime: Child,
    input: ChildStdin,
    /// Open as long as the runtime runs, which stops when nobody reads it.
    _output: Lines<BufReader<ChildStdout>>,
    /// The event with the answer.
    event: Value,
}

impl Asked {
    async fn new(bench: &Bench, settings: &Value) -> Self {
        let file = bench.dir.path().join("settings.json");
        std::fs::write(&file, settings.to_string()).unwrap();
        let mut runtime = Command::new(env!("CARGO_BIN_EXE_reins-runtime"))
            .arg("--settings")
            .arg(&file)
            // One that is killed leaves the temporary directories of its servers.
            .envs(["TMPDIR", "TEMP", "TMP"].map(|name| (name, bench.dir.path())))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut input = runtime.stdin.take().unwrap();
        let mut output = BufReader::new(runtime.stdout.take().unwrap()).lines();

        let hello = json!({
            "protocol": {"min": 1, "max": 1},
            "host": {"name": "test-host", "version": "0.0.1"},
            "capabilities": ["tool", "finish"],
            "provides": {"controllers": [{"name": "driver"}]},
        });
        let start = start_params("r1", json!({}), config(), Some(bench.workspace("local")));
        let mut next = json!([
            {"v": 1, "id": "a", "op": "hello", "params": hello},
            {"v": 1, "id": "b", "op": "start", "params": start},
        ]);
        let action = json!({"type": "tool", "name": "code.references", "args": cry()});
        loop {
            for message in next.as_array().unwrap() {
                let line = format!("{message}\n");
                input.write_all(line.as_bytes()).await.unwrap();
            }
            next = json!([]);
            let line = tokio::time::timeout(WAIT, output.next_line()).await;
            let line = line.expect("the runtime answers").unwrap().unwrap();
            let message: Value = serde_json::from_str(&line).unwrap();
            assert!(message["error"].is_null(), "{message}");
            if message["op"] == "decide" {
                if message["event"]["type"] == "tool" {
                    return Self {
                        runtime,
                        input,
                        _output: output,
                        event: message["event"].clone(),
                    };
                }
                next = json!([{"v": 1, "id": message["id"], "state": {}, "action": action}]);
            }
        }
    }
}

// ----------------------------------------------------------------------------------------
// Settings and permissions

async fn a_program_that_is_not_installed_fails_the_call() {
    let bench = Bench::new().await;
    let missing = json!({"preset": "gopls", "command": ["no-such-language-server"]});
    let host = runtime(json!({"lsp": {"servers": {"go": missing}}})).await;
    let mut run = bench.start(&host, "r1", "local").await;
    let event = run.call_in(Value::Null, "code.references", cry()).await;
    let error = &event["error"];
    assert_eq!(error["code"], "tool_failed", "{event}");
    assert_eq!(
        error["message"],
        "no-such-language-server is not installed; use workspace.search instead"
    );
    run.finish().await;
    host.close().await;
    host.assert_clean();
}

/// A server runs programs of the project, such as build scripts.
async fn a_run_that_may_not_run_programs_may_not_ask() {
    let bench = Bench::new().await;
    let host = bench.runtime().await;
    let mut config = config();
    config["grants"] = json!(["fs.read"]);
    let params = start_params("r1", json!({}), config, Some(bench.workspace("local")));
    let mut run = Run::start(&host, "r1", params).await;
    let event = run.call_in(Value::Null, "code.references", cry()).await;
    let error = &event["error"];
    assert_eq!(error["code"], "denied", "{event}");
    assert_eq!(error["data"]["source"], "grants", "{event}");
    assert_eq!(error["data"]["effects"], json!(["exec"]), "{event}");
    run.finish().await;
    host.close().await;
    bench.no_other_server().await;
    host.assert_clean();
}

/// With so little address space no program starts. Only Linux can limit it.
async fn the_limits_of_commands_are_not_for_servers() {
    let bench = Bench::new().await;
    let mut extra = json!({});
    if cfg!(target_os = "linux") {
        extra = json!({
            "tools": {"limits": {"memory_mb": 16}}, "workers": {"limits": {"memory_mb": 16}},
        });
    }
    let host = runtime(bench.settings(Behaviour::default(), json!({}), extra)).await;
    let mut run = bench.start(&host, "r1", "local").await;
    assert_eq!(run.cries().await, ["a.go:1", "b/b.go:1"]);
    run.finish().await;
    host.close().await;
}

async fn a_variable_that_is_not_set_stops_the_runtime() {
    let bench = Bench::new().await;
    let mut settings = bench.settings(Behaviour::default(), json!({}), json!({}));
    settings["lsp"]["servers"]["go"]["env"] = json!({"GOPATH": {"from": "REINS_TEST_UNSET"}});
    let served = serve(tokio::io::empty(), tokio::io::sink(), options(settings)).await;
    let error = served.unwrap_err().to_string();
    let start = "lsp.servers.go.env.GOPATH: the variable REINS_TEST_UNSET";
    assert!(error.starts_with(start), "{error}");
}

// ----------------------------------------------------------------------------------------
// A run that is opened again

/// The first argument that makes this binary play a worker; the port of the test follows.
const WORKER: &str = "--test-worker";

/// A worker without tools that stays when its input ends, until the test lets it go.
fn worker(port: u16) -> ! {
    use std::io::{BufRead, Read, Write};
    let mut test = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    writeln!(test, "{}", json!({"event": "worker"})).unwrap();
    for line in std::io::stdin().lock().lines() {
        let message: Value = serde_json::from_str(&line.unwrap()).unwrap();
        if message["op"] == "hello" {
            let result = json!({
                "protocol": 1,
                "worker": {"name": "test-worker", "version": "0.0.1"},
                "capabilities": [],
                "provides": {},
            });
            println!("{}", json!({"v": 1, "id": message["id"], "result": result}));
        }
    }
    let _ = test.read(&mut [0]);
    std::process::exit(0)
}

/// The worker of a start that failed is still ending when the same run is started again. What is
/// left of the first must not take the server of the second.
async fn an_old_activation_leaves_the_server_of_the_new_one() {
    let bench = Bench::new().await;
    let patient = json!({"workers": {"stop_ms": 60_000}});
    let host = runtime(bench.settings(Behaviour::default(), json!({}), patient)).await;
    let mut config = config();
    let port = bench.listener.local_addr().unwrap().port().to_string();
    config["workers"] = json!({"slow": {"command": [this_binary(), WORKER, port]}});
    let mut workspace = bench.workspace("disposable");
    let good = start_params("r1", json!({}), config.clone(), Some(workspace.clone()));
    workspace["root"] = json!(bench.dir.path().join("missing"));
    let bad = start_params("r1", json!({}), config, Some(workspace));

    let error = host.err("start", bad).await;
    assert_eq!(error["code"], "validation_failed", "{error}");
    let mut old = bench.peer().await;
    let mut run = Run::start(&host, "r1", good).await;
    let mut new = bench.peer().await;
    assert_eq!([&old.first["event"], &new.first["event"]], ["worker"; 2]);
    assert_eq!(run.cries().await, ["a.go:1", "b/b.go:1"]);
    let mut server = bench.peer().await;

    old.orders.write_all(b"\n").await.unwrap();
    old.ends().await;
    // Nothing says that the runtime is done with the first activation.
    for _ in 0..50 {
        assert!(server.runs().await, "the server was stopped");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(run.cries().await, ["a.go:1", "b/b.go:1"]);
    bench.no_other_server().await;

    // The last one takes it along.
    run.finish().await;
    new.orders.write_all(b"\n").await.unwrap();
    server.ends().await;
    host.close().await;
    host.assert_clean();
}
