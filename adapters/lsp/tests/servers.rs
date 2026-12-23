//! The tools with a language server for a toy language (`server`), which is this binary itself:
//! so the tests run everywhere without a network and without anything installed. What the real
//! servers do is played by the fixture and compared with them in `tests/real.rs`.
//!
//! A test waits for what the server says it received, never for a time. A limit is short only
//! where the limit is what is tested.

mod launcher;
mod server;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reins_core::call::{CancelToken, ProgressSink};
use reins_core::controller::{DecideCall, Decision, FnController};
use reins_core::engine::Engine;
use reins_core::store::MemoryStore;
use reins_core::tool::ToolCall;
use reins_core::workspace::{OpenWorkspace, Workspace, WorkspaceProvider};
use reins_lsp::{LanguageServers, Options};
use reins_protocol::common::{EffectClass, RunStatus, WorkspaceKind};
use reins_protocol::controller::ControllerEvent;
use reins_protocol::host::{StartParams, Task};
use reins_protocol::ident::{RunId, WorkspaceId};
use reins_protocol::{CompiledSchema, ErrorObject};
use reins_tools::{DirWorkspaces, ExecConfig, Executor};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::OwnedWriteHalf;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use launcher::{block_on, launcher as this_binary, Test};
use server::{Behaviour, Kind, SERVER};

/// How long something may take before a test gives up on it.
const PATIENCE: Duration = Duration::from_secs(60);

fn main() -> ExitCode {
    reins_tools::launch::dispatch();
    let args: Vec<String> = std::env::args().skip(1).collect();
    server::dispatch(&args);
    launcher::run(TESTS)
}

macro_rules! tests {
    ($($name:ident),* $(,)?) => {
        const TESTS: &[Test] = &[$(Test {
            name: stringify!($name),
            run: || block_on(async {
                let test = tokio::time::timeout(2 * PATIENCE, $name());
                test.await.expect("the test ends in time")
            }),
        }),*];
    };
}

tests![
    a_place_is_a_file_a_line_and_a_column,
    what_a_server_cannot_be_asked_is_refused,
    symbols_are_an_outline_or_found_by_name,
    an_answer_is_complete_after_the_server_has_read_the_project,
    a_start_outlives_the_call_that_needed_it,
    every_server_knows_every_change,
    a_change_that_was_undone_while_the_server_started_is_told,
    a_call_dropped_while_the_server_is_told_leaves_nothing_half_told,
    many_calls_share_one_server,
    an_answer_is_about_one_revision,
    the_documents_that_stay_open_are_limited,
    many_changes_start_the_server_again,
    projects_that_come_or_go_start_the_server_again,
    code_outside_of_what_the_server_reads_is_said,
    code_that_is_not_built_is_said,
    a_list_that_may_be_cut_is_not_complete,
    a_server_that_exits_is_started_again,
    a_server_that_keeps_ending_is_left_alone,
    a_server_that_breaks_the_protocol_is_stopped,
    a_server_that_does_not_answer_is_not_waited_for,
    content_modified_is_asked_again,
    a_server_may_ask_its_client,
    standard_error_is_for_the_log,
    problems_are_the_errors_and_warnings_of_now,
    problems_are_pushed_by_a_server_that_cannot_be_asked,
    cargo_checks_once_for_every_state,
    a_check_ends_when_the_files_change,
    a_server_has_its_directories_and_its_variables,
    a_stop_ends_everything_a_server_started,
    a_stop_ends_the_calls_that_run,
    servers_end_before_their_directory_is_removed,
    the_oldest_idle_server_makes_room,
    an_idle_server_is_stopped,
    an_agent_sees_what_its_patch_changed,
];

// ----------------------------------------------------------------------------------------
// The bench

/// A server that runs, seen from the test.
struct Peer {
    events: watch::Receiver<Vec<Value>>,
    /// Whether the process has ended.
    ended: watch::Receiver<bool>,
    orders: tokio::sync::Mutex<OwnedWriteHalf>,
    echoes: AtomicUsize,
}

impl Peer {
    async fn new(stream: TcpStream) -> Self {
        let (reads, writes) = stream.into_split();
        let (events, seen) = watch::channel(Vec::new());
        let (end, ended) = watch::channel(false);
        tokio::spawn(async move {
            let mut lines = BufReader::new(reads).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let event: Value = serde_json::from_str(&line).unwrap();
                events.send_modify(|events| events.push(event));
            }
            end.send_replace(true);
        });
        let peer = Self {
            events: seen,
            ended,
            orders: writes.into(),
            echoes: AtomicUsize::new(0),
        };
        peer.until(|events| !events.is_empty()).await;
        peer
    }

    async fn until(&self, what: impl Fn(&[Value]) -> bool) {
        let mut events = self.events.clone();
        let reached = events.wait_for(|events| what(events));
        let reached = tokio::time::timeout(PATIENCE, reached).await;
        let reached = reached.is_ok_and(|reached| reached.is_ok());
        assert!(reached, "the server received only {:#?}", self.seen());
    }

    /// Wait until it has received `count` messages with `method`.
    async fn received(&self, method: &str, count: usize) {
        self.until(|events| self::received(events, method).len() >= count)
            .await;
    }

    async fn happened(&self, event: &str) {
        self.until(|events| events.iter().any(|happened| happened["event"] == event))
            .await;
    }

    /// What it has done until now: what it wrote may still be on its way to the test.
    async fn all(&self) -> Vec<Value> {
        if !*self.ended.borrow() {
            let count = self.echoes.fetch_add(1, Ordering::Relaxed);
            let echo = json!({"do": "echo", "count": count});
            self.write(&echo).await;
            let mut events = self.events.clone();
            let mut ended = self.ended.clone();
            tokio::select! {
                _ = events.wait_for(|events| events.contains(&echo)) => {}
                _ = ended.wait_for(|ended| *ended) => {}
            }
        }
        self.events.borrow().clone()
    }

    /// The parameters of the messages with `method` it has received.
    async fn params(&self, method: &str) -> Vec<Value> {
        received(&self.all().await, method)
    }

    /// The methods it has received.
    async fn methods(&self) -> Vec<String> {
        self.all().await;
        self.seen()
    }

    fn seen(&self) -> Vec<String> {
        let events = self.events.borrow();
        let methods = events
            .iter()
            .filter_map(|event| event["message"]["method"].as_str());
        methods.map(str::to_owned).collect()
    }

    async fn order(&self, what: &str) {
        self.write(&json!({"do": what})).await;
    }

    async fn write(&self, order: &Value) {
        let line = format!("{order}\n");
        let mut orders = self.orders.lock().await;
        // It may have ended.
        let _ = orders.write_all(line.as_bytes()).await;
    }

    async fn end(&self) {
        let mut ended = self.ended.clone();
        let end = tokio::time::timeout(PATIENCE, ended.wait_for(|ended| *ended));
        end.await.expect("the process ends").unwrap();
    }
}

fn received(events: &[Value], method: &str) -> Vec<Value> {
    let messages = events.iter().map(|event| &event["message"]);
    let messages = messages.filter(|message| message["method"] == method);
    messages.map(|message| message["params"].clone()).collect()
}

/// A workspace and the servers for it.
struct Bench {
    /// The directory of a [`WorkspaceKind::Local`] workspace is the test's own.
    root: PathBuf,
    workspace: Arc<dyn Workspace>,
    provider: Arc<DirWorkspaces>,
    servers: Arc<LanguageServers>,
    peers: watch::Receiver<Vec<Arc<Peer>>>,
    port: u16,
    /// How many [marks](Self::starts) were accepted.
    marked: watch::Receiver<usize>,
    log: Arc<Mutex<Vec<String>>>,
    /// The extension of the files of the toy language.
    extension: &'static str,
    _dir: TempDir,
}

const GRANTS: [EffectClass; 3] = [EffectClass::FsRead, EffectClass::FsWrite, EffectClass::Exec];

impl Bench {
    /// A server that plays `behaviour` for the files `files`, with the options `options`.
    async fn new(behaviour: Behaviour, options: Value, files: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("work space");
        for (path, text) in files {
            write_old(&root.join(path), text);
        }
        let provider = Arc::new(DirWorkspaces::new(dir.path().join("state")).unwrap());
        let spec = DirWorkspaces::spec(WorkspaceKind::Local, &root, GRANTS.into());
        let workspace = open(&provider, "run_1", spec).await;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (sender, peers) = watch::channel(Vec::new());
        let (marks, marked) = watch::channel(0);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let peer = Arc::new(Peer::new(stream).await);
                if peer.events.borrow()[0]["event"] == "mark" {
                    marks.send_modify(|marks| *marks += 1);
                } else {
                    sender.send_modify(|peers| peers.push(peer));
                }
            }
        });

        let (preset, extension) = match behaviour.kind {
            Kind::Plain => (None, "toy"),
            Kind::RustAnalyzer => (Some("rust-analyzer"), "rs"),
            Kind::Gopls => (Some("gopls"), "go"),
            Kind::Pyright => (Some("pyright"), "py"),
            Kind::TypeScript => (Some("typescript-language-server"), "ts"),
        };
        let behaviour = Behaviour { port, ..behaviour };
        let behaviour = serde_json::to_string(&behaviour).unwrap();
        let program = this_binary();
        let mut config = json!({
            "command": [program.to_str().unwrap(), SERVER, behaviour],
            "settings": {"toy": {"words": 3}},
        });
        match preset {
            Some(preset) => config["preset"] = preset.into(),
            None => config["files"] = json!({"toy": "toy"}),
        }
        let mut all = json!({"servers": {"toy": config}});
        for (name, value) in options.as_object().unwrap() {
            all[name] = value.clone();
        }
        let options: Options = serde_json::from_value(all).unwrap();
        let config = ExecConfig {
            launcher: Some(program),
            ..ExecConfig::default()
        };
        let executor = Arc::new(Executor::with_config(config).unwrap());
        let log = Arc::new(Mutex::new(Vec::new()));
        let lines = log.clone();
        let servers = LanguageServers::with_log(options, executor, move |line| {
            lines.lock().unwrap().push(line.to_owned());
        });
        Self {
            root,
            workspace,
            provider,
            servers: servers.unwrap(),
            peers,
            port,
            marked,
            log,
            extension,
            _dir: dir,
        }
    }

    /// A server of `kind` that does everything right.
    async fn of(kind: Kind, files: &[(&str, &str)]) -> Self {
        let behaviour = Behaviour {
            kind,
            ..Behaviour::default()
        };
        Self::new(behaviour, json!({}), files).await
    }

    fn write(&self, path: &str, text: &str) {
        write(&self.root.join(path), text);
    }

    fn remove(&self, path: &str) {
        std::fs::remove_file(self.root.join(path)).unwrap();
    }

    /// The server that was started as number `number`, from 0.
    async fn peer(&self, number: usize) -> Arc<Peer> {
        let mut peers = self.peers.clone();
        let started = tokio::time::timeout(PATIENCE, peers.wait_for(|peers| peers.len() > number));
        let peers = started.await.expect("a server is started").unwrap();
        peers[number].clone()
    }

    /// How many servers were started. Connections are accepted in their order, so a server that
    /// was started before this is counted.
    async fn starts(&self) -> usize {
        let mut marked = self.marked.clone();
        let before = *marked.borrow();
        let mut mark = TcpStream::connect(("127.0.0.1", self.port)).await.unwrap();
        mark.write_all(b"{\"event\": \"mark\"}\n").await.unwrap();
        marked.wait_for(|marks| *marks > before).await.unwrap();
        self.peers.borrow().len()
    }

    /// Ask in a task of its own.
    fn asking(&self, tool: &str, args: Value) -> JoinHandle<Result<Value, ErrorObject>> {
        let ask = ask(
            &self.servers,
            &self.workspace,
            tool,
            args,
            CancelToken::new(),
        );
        tokio::spawn(ask)
    }

    async fn ask(&self, tool: &str, args: Value) -> Result<Value, ErrorObject> {
        self.asking(tool, args).await.unwrap()
    }

    /// The list of an answer that is complete and about the files as they are.
    async fn all(&self, tool: &str, args: Value) -> Vec<Value> {
        let answer = self.ask(tool, args).await.unwrap();
        assert_eq!(answer["complete"], true, "{answer:#}");
        let revision = self.workspace.revision().await.unwrap();
        assert_eq!(answer["revision"], revision.as_str());
        items(&answer)
    }

    /// The mentions of `word`, by its declaration in `path`, line 1.
    async fn uses(&self, path: &str, word: &str) -> Vec<String> {
        let args = json!({"path": path, "line": 1, "symbol": word});
        places(&self.all("references", args).await)
    }

    /// The mentions of `word` in the files on disk.
    fn truth(&self, word: &str) -> Vec<String> {
        let mut found = Vec::new();
        let mut dirs = vec![self.root.clone()];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path.extension().is_some_and(|name| name == self.extension) {
                    let text = std::fs::read_to_string(&path).unwrap();
                    let path = path.strip_prefix(&self.root).unwrap();
                    let path = path.to_str().unwrap().replace('\\', "/");
                    for (number, line) in text.lines().enumerate() {
                        if line.split(' ').any(|here| here == word) {
                            found.push(format!("{path}:{}", number + 1));
                        }
                    }
                }
            }
        }
        found.sort();
        found
    }
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// Write a file that is older than the test: a server that loads is not told of it again.
fn write_old(path: &Path, text: &str) {
    write(path, text);
    let file = std::fs::File::options().write(true).open(path);
    let hour = std::time::SystemTime::now() - Duration::from_secs(3_600);
    file.unwrap().set_modified(hour).unwrap();
}

async fn open(
    provider: &DirWorkspaces,
    run: &str,
    spec: reins_protocol::common::WorkspaceSpec,
) -> Arc<dyn Workspace> {
    let (run, id) = (RunId::new(run).unwrap(), WorkspaceId::new("ws_1").unwrap());
    let opened = provider.open(OpenWorkspace::new(run, id, spec)).await;
    opened.unwrap()
}

fn ask(
    servers: &Arc<LanguageServers>,
    workspace: &Arc<dyn Workspace>,
    tool: &str,
    args: Value,
    cancel: CancelToken,
) -> impl std::future::Future<Output = Result<Value, ErrorObject>> + Send + 'static {
    ask_within(60_000, servers, workspace, tool, args, cancel)
}

/// Ask `code.<tool>` with a deadline; an answer is checked against the schema of the tool.
fn ask_within(
    deadline_ms: u64,
    servers: &Arc<LanguageServers>,
    workspace: &Arc<dyn Workspace>,
    tool: &str,
    args: Value,
    cancel: CancelToken,
) -> impl std::future::Future<Output = Result<Value, ErrorObject>> + Send + 'static {
    let mut tools = servers.tools().into_iter();
    let tool = tools.find(|here| here.spec().name.as_str() == format!("code.{tool}"));
    let tool = tool.unwrap();
    let mut call = ToolCall::for_test(tool.spec().name, serde_json::from_value(args).unwrap());
    call.workspace = Some(workspace.clone());
    call.deadline_ms = deadline_ms;
    async move {
        let answer = tool.invoke(call, ProgressSink::discard(), cancel).await?;
        let schema = serde_json::to_value(tool.spec().output_schema.unwrap()).unwrap();
        let schema = CompiledSchema::compile(&schema).unwrap();
        assert!(schema.validate(&answer.value).is_ok(), "{:#}", answer.value);
        Ok(answer.value)
    }
}

/// The list of an answer.
fn items(answer: &Value) -> Vec<Value> {
    let lists = ["locations", "symbols", "diagnostics"].map(|name| answer[name].as_array());
    let list = lists.into_iter().flatten().next();
    list.unwrap_or_else(|| panic!("no list in {answer}"))
        .clone()
}

/// `path:line` of each item.
fn places(items: &[Value]) -> Vec<String> {
    let place = |item: &Value| format!("{}:{}", item["path"].as_str().unwrap(), item["line"]);
    items.iter().map(place).collect()
}

/// The note of an answer that is not complete.
fn note(answer: &Value) -> &str {
    assert_eq!(answer["complete"], false, "{answer:#}");
    answer["note"].as_str().unwrap()
}

fn reason(error: &ErrorObject) -> &str {
    error.data_member("reason").unwrap().as_str().unwrap()
}

/// A project of each kind with the name `cry`, which `a` declares and `b` uses.
fn project(kind: Kind) -> Vec<(&'static str, &'static str)> {
    match kind {
        Kind::Plain => vec![("a.toy", "def cry\n"), ("b.toy", "use cry\n")],
        Kind::RustAnalyzer => vec![
            ("Cargo.toml", "[workspace]\n"),
            ("a/Cargo.toml", ""),
            ("a/src/lib.rs", "def cry\nmod b;\n"),
            ("a/src/b.rs", "use cry\n"),
        ],
        Kind::Gopls => vec![
            ("go.mod", "module m\n"),
            ("a.go", "def cry\n"),
            ("b/b.go", "use cry\n"),
        ],
        Kind::Pyright => vec![("a.py", "def cry\n"), ("b/b.py", "use cry\n")],
        Kind::TypeScript => vec![
            ("tsconfig.json", "{}"),
            ("a.ts", "def cry\n"),
            ("b/tsconfig.json", "{}"),
            ("b/b.ts", "use cry\n"),
        ],
    }
}

/// The file of [`project`] that declares `cry`.
fn declaring(kind: Kind) -> &'static str {
    let project = project(kind);
    let file = project
        .into_iter()
        .find(|(_, text)| text.starts_with("def"));
    file.unwrap().0
}

const KINDS: [Kind; 5] = [
    Kind::Plain,
    Kind::RustAnalyzer,
    Kind::Gopls,
    Kind::Pyright,
    Kind::TypeScript,
];
/// Those of the presets: their answers can be complete.
const PRESETS: [Kind; 4] = [
    Kind::RustAnalyzer,
    Kind::Gopls,
    Kind::Pyright,
    Kind::TypeScript,
];

// ----------------------------------------------------------------------------------------
// What the tools answer

async fn a_place_is_a_file_a_line_and_a_column() {
    let files = [
        ("go.mod", ""),
        ("a.go", "def cry\n"),
        ("in dir/b-é.go", "\t// é😀 use cry std\r\n"),
    ];
    for utf8 in [false, true] {
        let behaviour = Behaviour {
            kind: Kind::Gopls,
            utf8,
            ..Behaviour::default()
        };
        let bench = Bench::new(behaviour, json!({}), &files).await;
        let at = |symbol: &str| json!({"path": "in dir/b-é.go", "line": 1, "symbol": symbol});
        let declared = json!({"path": "a.go", "line": 1, "column": 5, "text": "def cry"});
        let found = bench.all("definition", at("cry")).await;
        assert_eq!(found, std::slice::from_ref(&declared));
        let used = json!({
            "path": "in dir/b-é.go", "line": 1, "column": 12, "text": "// é😀 use cry std",
        });
        let found = bench.all("references", at("cry")).await;
        assert_eq!(found, [declared, used], "utf8: {utf8}");
        let outside = bench.all("definition", at("std")).await;
        assert_eq!(outside[0]["line"], 5);
        let path = outside[0]["external"].as_str().unwrap();
        assert!(path.ends_with("outside/std.toy"), "{path}");
        assert_eq!(outside[0].as_object().unwrap().len(), 2);
    }
}

async fn what_a_server_cannot_be_asked_is_refused() {
    let large = "x".repeat((2 << 20) + 1);
    let mut files = project(Kind::Gopls);
    files.extend([
        (".gitignore", "out/\n"),
        ("out/o.go", "x"),
        ("large.go", &large),
    ]);
    files.push(("c.rb", "x"));
    let bench = Bench::of(Kind::Gopls, &files).await;
    std::fs::write(bench.root.join("latin.go"), b"\xe9 x\n").unwrap();
    let refused = [
        (
            json!({"path": "a.go", "line": 1, "symbol": "sigh"}),
            "validation_failed",
            "def cry",
        ),
        (
            json!({"path": "a.go", "line": 9, "symbol": "cry"}),
            "validation_failed",
            "1 lines",
        ),
        (
            json!({"path": "a.go", "line": 0, "symbol": "cry"}),
            "validation_failed",
            "line",
        ),
        (
            json!({"path": "no.go", "line": 1, "symbol": "x"}),
            "not_found",
            "no.go",
        ),
        (
            json!({"path": "../a.go", "line": 1, "symbol": "x"}),
            "validation_failed",
            "..",
        ),
        (
            json!({"path": "out/o.go", "line": 1, "symbol": "x"}),
            "validation_failed",
            "ignored",
        ),
        (
            json!({"path": "c.rb", "line": 1, "symbol": "x"}),
            "validation_failed",
            "toy (.go)",
        ),
    ];
    for (args, code, part) in refused {
        let error = bench.ask("references", args.clone()).await.unwrap_err();
        assert_eq!(error.code.as_str(), code, "{args}: {error:?}");
        assert!(error.message.contains(part), "{args}: {error:?}");
    }
    let both = json!({"path": "a.go", "query": "cry"});
    let error = bench.ask("symbols", both).await.unwrap_err();
    assert_eq!(error.code.as_str(), "validation_failed");
    for path in ["large.go", "latin.go"] {
        let args = json!({"path": path, "line": 1, "symbol": "x"});
        let answer = bench.ask("references", args).await.unwrap();
        assert!(note(&answer).contains("workspace.search"), "{answer}");
        assert!(items(&answer).is_empty());
    }

    // Nothing for any server to do.
    let bench = Bench::of(Kind::Gopls, &[("c.rb", "x")]).await;
    let answer = bench.ask("diagnostics", json!({})).await.unwrap();
    assert!(note(&answer).contains("toy (.go)"));
    assert_eq!(bench.starts().await, 0);

    // A program that is not installed.
    let options =
        json!({"servers": {"none": {"command": ["no-such-server"], "files": {"rb": "ruby"}}}});
    let executor = Arc::new(Executor::new());
    let servers = LanguageServers::new(serde_json::from_value(options).unwrap(), executor);
    let args = json!({"path": "c.rb", "line": 1, "symbol": "x"});
    let answer = ask(
        &servers.unwrap(),
        &bench.workspace,
        "definition",
        args,
        CancelToken::new(),
    );
    let error = answer.await.unwrap_err();
    assert_eq!(
        error.message,
        "no-such-server is not installed; use workspace.search instead"
    );
}

async fn symbols_are_an_outline_or_found_by_name() {
    let mut files = project(Kind::Gopls);
    files.push((
        "c.go",
        "def outer\n  def inner\ndef Crying\ndef crying\ndef scrying\ndef cow\n",
    ));
    let bench = Bench::of(Kind::Gopls, &files).await;
    let outline = bench.all("symbols", json!({"path": "c.go"})).await;
    let inner = json!({
        "name": "inner", "kind": "function", "container": "outer",
        "path": "c.go", "line": 2, "end_line": 2,
    });
    assert_eq!(outline[1], inner);
    assert_eq!(outline.len(), 6);

    let names = |found: Vec<Value>| -> Vec<String> {
        let names = found
            .iter()
            .map(|symbol| symbol["name"].as_str().unwrap().to_owned());
        names.collect()
    };
    let found = bench.all("symbols", json!({"query": "crying"})).await;
    assert_eq!(names(found), ["crying", "Crying", "scrying"]);
    let args = json!({"query": "m.cry", "limit": 2});
    let answer = bench.ask("symbols", args).await.unwrap();
    assert_eq!(names(items(&answer)), ["cry", "Crying"]);
    assert_eq!(answer["more"], true);
}

// ----------------------------------------------------------------------------------------
// When a server can be asked

async fn an_answer_is_complete_after_the_server_has_read_the_project() {
    let mut cases: Vec<(Kind, &str)> = PRESETS.map(|kind| (kind, "")).into();
    cases.extend([(Kind::Plain, "status"), (Kind::Plain, "progress")]);
    for (kind, ready) in cases {
        let behaviour = Behaviour {
            kind,
            ready: ready.to_owned(),
            hold: true,
            ..Behaviour::default()
        };
        let bench = Bench::new(behaviour, json!({}), &project(kind)).await;
        let args = json!({"path": declaring(kind), "line": 1, "symbol": "cry"});
        let asking = bench.asking("references", args);
        let peer = bench.peer(0).await;
        peer.received("initialized", 1).await;
        // One that lets questions wait may get them at any time.
        if !matches!(kind, Kind::Gopls | Kind::TypeScript) {
            // Longer than a server without a preset must be silent.
            let pause = if ready == "progress" { 700 } else { 200 };
            tokio::time::sleep(Duration::from_millis(pause)).await;
            let asked = peer.params("textDocument/references").await;
            assert!(asked.is_empty(), "{kind:?} {ready}");
        }
        peer.order("index").await;
        let answer = asking.await.unwrap().unwrap();
        assert_eq!(
            places(&items(&answer)),
            bench.truth("cry"),
            "{kind:?} {ready}"
        );
        assert_eq!(answer["complete"], kind != Kind::Plain, "{answer}");
    }

    // One that says nothing about itself, or that it is not well.
    let bench = Bench::of(Kind::Plain, &project(Kind::Plain)).await;
    let args = json!({"path": "a.toy", "line": 1, "symbol": "cry"});
    let answer = bench.ask("references", args).await.unwrap();
    assert_eq!(places(&items(&answer)), ["a.toy:1", "b.toy:1"]);
    assert!(note(&answer).contains("no sign that it has read"));
}

async fn a_start_outlives_the_call_that_needed_it() {
    let args = || json!({"path": "a/src/lib.rs", "line": 1, "symbol": "cry"});
    let behaviour = || Behaviour {
        kind: Kind::RustAnalyzer,
        hold: true,
        ..Behaviour::default()
    };
    let files = project(Kind::RustAnalyzer);
    let bench = Bench::new(behaviour(), json!({}), &files).await;
    let given_up = bench.asking("references", args());
    let peer = bench.peer(0).await;
    given_up.abort();
    assert!(given_up.await.is_err_and(|error| error.is_cancelled()));
    peer.received("initialized", 1).await;
    peer.order("index").await;
    assert_eq!(bench.uses("a/src/lib.rs", "cry").await, bench.truth("cry"));
    assert_eq!(bench.starts().await, 1);

    let bench = Bench::new(behaviour(), json!({"wait_ms": 300}), &files).await;
    let answer = bench.ask("references", args()).await.unwrap();
    assert!(
        note(&answer).contains("still loading the project"),
        "{answer}"
    );
    assert!(items(&answer).is_empty());
    let peer = bench.peer(0).await;
    assert!(peer.params("textDocument/references").await.is_empty());
    peer.received("initialized", 1).await;
    peer.order("index").await;
    let mut answer = answer;
    while answer["complete"] == false {
        answer = bench.ask("references", args()).await.unwrap();
    }
    assert_eq!(places(&items(&answer)), bench.truth("cry"));
    assert_eq!(bench.starts().await, 1);
}

// ----------------------------------------------------------------------------------------
// What a server is told

/// The answers of the server for `word` are those of the files on disk.
async fn agree(bench: &Bench, kind: Kind, path: &str, word: &str, step: &str) {
    let args = json!({"path": path, "line": 1, "symbol": word, "limit": 1000});
    let answer = bench.ask("references", args.clone()).await.unwrap();
    let what = format!("{kind:?}, {step}: {answer:#}");
    assert_eq!(places(&items(&answer)), bench.truth(word), "{what}");
    assert_eq!(answer["complete"], kind != Kind::Plain, "{what}");
    let revision = bench.workspace.revision().await.unwrap();
    assert_eq!(answer["revision"], revision.as_str(), "{what}");
    let answer = bench.ask("definition", args).await.unwrap();
    assert_eq!(places(&items(&answer)), [format!("{path}:1")], "{what}");
}

async fn every_server_knows_every_change() {
    for kind in KINDS {
        let bench = Bench::of(kind, &project(kind)).await;
        let extension = bench.extension;
        let a = declaring(kind);
        let dir = if kind == Kind::RustAnalyzer {
            "a/src/"
        } else {
            ""
        };
        let path = |name: &str| format!("{dir}{name}.{extension}");
        let using = project(kind).last().unwrap().0;
        agree(&bench, kind, a, "cry", "at the start").await;

        bench.write(using, "use cry\nuse cry\n");
        agree(&bench, kind, a, "cry", "a change").await;
        bench.write(using, "use cry\nuse sob\n");
        agree(&bench, kind, a, "cry", "a change of the same length").await;

        bench.write(&path("new"), "nothing\nuse cry\n");
        // In Rust nothing is part of a crate before a module declares it.
        bench.write(&path("list"), "mod new;\nmod moved;\nmod list;\n");
        agree(&bench, kind, a, "cry", "a new file").await;
        bench.write(&path("new"), "use cry\n");
        agree(&bench, kind, a, "cry", "a change of the new file").await;
        let (from, to) = (bench.root.join(path("new")), bench.root.join(path("moved")));
        std::fs::rename(from, to).unwrap();
        agree(&bench, kind, a, "cry", "a new name").await;
        bench.remove(&path("moved"));
        agree(&bench, kind, a, "cry", "a removal").await;
        bench.write(&path("moved"), "use cry\nuse cry\n");
        agree(&bench, kind, a, "cry", "the file is back").await;

        let text = std::fs::read_to_string(bench.root.join(a)).unwrap();
        bench.write(a, &text.replace("cry", "wail"));
        bench.write(using, "use wail\n");
        agree(&bench, kind, a, "wail", "two files at once").await;
        // Nothing is left of what was before.
        bench.write(using, "def cry\n");
        agree(&bench, kind, using, "cry", "another place").await;
        assert_eq!(bench.starts().await, 1, "{kind:?} was told of all of it");
    }
}

async fn a_change_that_was_undone_while_the_server_started_is_told() {
    for kind in PRESETS {
        let behaviour = Behaviour {
            kind,
            hold: true,
            ..Behaviour::default()
        };
        let bench = Bench::new(behaviour, json!({}), &project(kind)).await;
        let args = json!({"path": declaring(kind), "line": 1, "symbol": "cry"});
        let given_up = bench.asking("references", args);
        let peer = bench.peer(0).await;
        peer.received("initialized", 1).await;
        given_up.abort();
        let _ = given_up.await;
        let using = project(kind).last().unwrap().0;
        bench.write(using, "nothing\n");
        peer.order("index").await;
        peer.happened("read").await;
        // Again as it was when the server was started.
        bench.write(using, "use cry\n");
        agree(&bench, kind, declaring(kind), "cry", "undone").await;
        assert_eq!(bench.starts().await, 1);
    }
}

async fn a_call_dropped_while_the_server_is_told_leaves_nothing_half_told() {
    let bench = Bench::of(Kind::Plain, &project(Kind::Plain)).await;
    let long = format!("{}\nuse cry\n", "x".repeat(100_000));
    let path = |number: usize| format!("long/{number}.toy");
    for number in 0..90 {
        write_old(&bench.root.join(path(number)), "nothing\n");
    }
    agree(&bench, Kind::Plain, "a.toy", "cry", "at the start").await;
    let peer = bench.peer(0).await;
    peer.order("pause").await;
    peer.happened("paused").await;
    for number in 0..90 {
        bench.write(&path(number), &long);
    }
    let args = json!({"path": "a.toy", "line": 1, "symbol": "cry"});
    let mut given_up = bench.asking("references", args);
    // The first message has arrived. All of them are more than the server's input and the queue
    // hold, so the client comes to the middle and stays there.
    peer.happened("taken").await;
    let ended = tokio::time::timeout(Duration::from_millis(500), &mut given_up).await;
    assert!(ended.is_err(), "the server takes nothing");
    given_up.abort();
    assert!(given_up.await.is_err_and(|error| error.is_cancelled()));
    peer.order("go").await;
    agree(&bench, Kind::Plain, "a.toy", "cry", "after a dropped call").await;
    let opened = peer.params("textDocument/didOpen").await;
    let uris = opened
        .iter()
        .map(|params| params["textDocument"]["uri"].as_str().unwrap());
    let long = uris.filter(|uri| uri.contains("/long/"));
    assert_eq!(long.count(), 90, "each is opened once");
    assert_eq!(bench.starts().await, 1);
}

async fn many_calls_share_one_server() {
    let bench = Bench::of(Kind::TypeScript, &project(Kind::TypeScript)).await;
    let mut asking = Vec::new();
    for number in 0..40 {
        if number == 20 {
            bench.peer(0).await;
            bench.write("b/b.ts", "use cry\nuse cry\n");
        }
        asking.push(bench.asking(
            "references",
            json!({"path": "a.ts", "line": 1, "symbol": "cry"}),
        ));
        asking.push(bench.asking("symbols", json!({"query": "cry"})));
        asking.push(bench.asking("diagnostics", json!({})));
    }
    for (number, asking) in asking.into_iter().enumerate() {
        let answer = asking.await.unwrap().unwrap();
        assert_eq!(answer["complete"], true, "{answer}");
        let count = items(&answer).len();
        match number % 3 {
            0 if number < 60 => assert!(count == 2 || count == 3, "{answer}"),
            0 => assert_eq!(count, 3, "{answer}"),
            1 => assert_eq!(count, 1, "{answer}"),
            _ => assert_eq!(count, 0, "{answer}"),
        }
    }
    assert_eq!(bench.starts().await, 1);
}

async fn an_answer_is_about_one_revision() {
    let behaviour = Behaviour {
        kind: Kind::Gopls,
        holds: vec!["textDocument/references".to_owned()],
        ..Behaviour::default()
    };
    let bench = Bench::new(behaviour, json!({}), &project(Kind::Gopls)).await;
    let args = json!({"path": "a.go", "line": 1, "symbol": "cry"});
    let first = bench.asking("references", args.clone());
    let peer = bench.peer(0).await;
    peer.received("textDocument/references", 1).await;
    let before = bench.workspace.revision().await.unwrap();
    let changes = "workspace/didChangeWatchedFiles";
    let told = peer.params(changes).await.len();
    bench.write("b/b.go", "nothing\n");
    let mut second = bench.asking("references", args);
    // The server is told of the change when the question about the last state is answered.
    let early = tokio::time::timeout(Duration::from_millis(300), &mut second).await;
    assert!(early.is_err());
    assert_eq!(peer.params(changes).await.len(), told);
    peer.order("answer").await;
    let first = first.await.unwrap().unwrap();
    assert_eq!(places(&items(&first)), ["a.go:1", "b/b.go:1"]);
    assert_eq!(first["revision"], before.as_str());
    let second = second.await.unwrap().unwrap();
    assert_eq!(places(&items(&second)), ["a.go:1"]);
    let after = bench.workspace.revision().await.unwrap();
    assert_eq!(second["revision"], after.as_str());
}

async fn the_documents_that_stay_open_are_limited() {
    let bench = Bench::of(Kind::Pyright, &project(Kind::Pyright)).await;
    let path = |number: usize| format!("many/{number:03}.py");
    for number in 0..130 {
        write_old(&bench.root.join(path(number)), "nothing\n");
    }
    assert!(bench.all("diagnostics", json!({})).await.is_empty());
    let peer = bench.peer(0).await;
    let events = peer.all().await;
    let uris = |method: &str| -> Vec<String> {
        let params = received(&events, method);
        let uris = params
            .iter()
            .map(|params| params["textDocument"]["uri"].to_string());
        uris.collect()
    };
    let (opened, closed) = (uris("textDocument/didOpen"), uris("textDocument/didClose"));
    assert_eq!(opened.len(), 132);
    assert_eq!(opened.len() - closed.len(), 100);
    assert_eq!(closed, opened[..closed.len()], "the oldest are closed");
    // One that was closed and one that is open are told alike.
    for number in [0, 129] {
        bench.write(&path(number), "warn\n");
        let found = bench
            .all("diagnostics", json!({"path": path(number)}))
            .await;
        assert_eq!(places(&found), [format!("{}:1", path(number))]);
    }
    assert_eq!(bench.starts().await, 1);
}

async fn many_changes_start_the_server_again() {
    let bench = Bench::of(Kind::Gopls, &project(Kind::Gopls)).await;
    agree(&bench, Kind::Gopls, "a.go", "cry", "at the start").await;
    let first = bench.peer(0).await;
    let changes = "workspace/didChangeWatchedFiles";
    let told = first.params(changes).await.len();
    for number in 0..500 {
        bench.write(&format!("many/{number}.go"), "use cry\n");
    }
    agree(&bench, Kind::Gopls, "a.go", "cry", "500 changes").await;
    assert_eq!(bench.starts().await, 1);
    for number in 0..501 {
        bench.write(&format!("many/{number}.go"), "nothing\n");
    }
    agree(&bench, Kind::Gopls, "a.go", "cry", "501 changes").await;
    assert_eq!(bench.starts().await, 2);
    first.end().await;
    // The last changes were not told: it was asked to end.
    assert_eq!(first.params(changes).await.len(), told + 1);
    let methods = first.methods().await;
    assert_eq!(methods[methods.len() - 2..], ["shutdown", "exit"]);
}

async fn projects_that_come_or_go_start_the_server_again() {
    for (kind, manifest) in [
        (Kind::RustAnalyzer, "x/Cargo.toml"),
        (Kind::Gopls, "x/go.mod"),
        (Kind::TypeScript, "x/tsconfig.json"),
        (Kind::Pyright, "pyproject.toml"),
    ] {
        let bench = Bench::of(kind, &project(kind)).await;
        agree(&bench, kind, declaring(kind), "cry", "at the start").await;
        let code = format!("x/lib.{}", bench.extension);
        write_old(&bench.root.join(manifest), "[workspace]\n");
        bench.write(&code, "use cry\n");
        agree(&bench, kind, declaring(kind), "cry", "a project").await;
        assert_eq!(bench.starts().await, 2, "{kind:?}");
        bench.remove(manifest);
        bench.remove(&code);
        agree(&bench, kind, declaring(kind), "cry", "it is gone").await;
        assert_eq!(bench.starts().await, 3, "{kind:?}");
    }
}

// ----------------------------------------------------------------------------------------
// What is left out is said

async fn code_outside_of_what_the_server_reads_is_said() {
    // What is added to a project, what is asked, and what the note says; without a note the use
    // in the added file is found.
    let loose: Vec<(String, &str)> = (0..21)
        .map(|n| (format!("{n}/l.ts"), "use cry\n"))
        .collect();
    let loose: Vec<(&str, &str)> = loose
        .iter()
        .map(|(path, text)| (&path[..], *text))
        .collect();
    let mut other = vec![("tsconfig.json", "{}")];
    other.extend(&loose);
    type Case<'a> = (Kind, Vec<(&'a str, &'a str)>, Option<&'a str>);
    let cases: Vec<Case> = vec![
        (
            Kind::RustAnalyzer,
            vec![("x/x.rs", "use cry\n")],
            Some("no project it has loaded, such as x/x.rs"),
        ),
        (
            Kind::RustAnalyzer,
            vec![(
                "x/Cargo.toml",
                "[workspace]\n[dependencies]\na = { path = \"../a\" }\n",
            )],
            Some("more than one uses the code in a;"),
        ),
        (
            Kind::Gopls,
            vec![("x/go.mod", "replace m => ../\n"), ("x/x.go", "use cry\n")],
            Some("more than one uses the code in .;"),
        ),
        (
            Kind::Pyright,
            vec![("pyproject.toml", "only b"), ("c.py", "use cry\n")],
            Some("reads 1 of 3 files"),
        ),
        (Kind::TypeScript, loose[..20].to_vec(), None),
        (Kind::TypeScript, other, None),
        (
            Kind::TypeScript,
            loose.clone(),
            Some("left out 21 of its files"),
        ),
    ];
    for (kind, added, part) in cases {
        let mut files = project(kind);
        // Only what is added has no project.
        files.retain(|(path, _)| {
            *path != "tsconfig.json" && !(kind == Kind::RustAnalyzer && *path == "Cargo.toml")
        });
        if kind == Kind::TypeScript {
            files = vec![("a/tsconfig.json", "{}"), ("a/a.ts", "def cry\n")];
        }
        let declaring = files
            .iter()
            .find(|(_, text)| text.starts_with("def"))
            .unwrap()
            .0;
        files.extend(added);
        let bench = Bench::of(kind, &files).await;
        for (tool, args) in [
            (
                "references",
                json!({"path": declaring, "line": 1, "symbol": "cry"}),
            ),
            ("symbols", json!({"query": "cry"})),
            ("diagnostics", json!({})),
        ] {
            let answer = bench.ask(tool, args).await.unwrap();
            match part {
                None => {
                    assert_eq!(answer["complete"], true, "{kind:?} {tool}: {answer:#}");
                    if tool == "references" {
                        assert_eq!(places(&items(&answer)), bench.truth("cry"));
                    }
                }
                // Two projects with the same code are a matter of its uses only.
                Some(part) if part.contains("more than one") && tool != "references" => {
                    assert_eq!(answer["complete"], true, "{kind:?} {tool}: {answer:#}");
                }
                Some(part) => assert!(note(&answer).contains(part), "{kind:?} {tool}: {answer:#}"),
            }
        }
    }
}

async fn code_that_is_not_built_is_said() {
    // Files that use the name and are not built, the first note, and one that is built after all.
    let rust = vec![("a/src/win.rs", "use cry\n")];
    let go = vec![
        ("b/b_win.go", "//go:build other\nuse cry\n"),
        ("c/gen.go", "//go:build other\nuse cry\n"),
        ("b/testdata/x.go", "use cry\n"),
    ];
    for (kind, added, left_out, build) in [
        (
            Kind::RustAnalyzer,
            rust,
            "toy left out a/src/win.rs: nothing",
            vec![("a/src/lib.rs", "def cry\nmod b;\nmod win;\n")],
        ),
        (
            Kind::Gopls,
            go,
            "toy left out 2 files, such as b/b_win.go: nothing",
            vec![("b/b_win.go", "use cry\n"), ("c/gen.go", "use cry\n")],
        ),
    ] {
        let (cry, path) = (declaring(kind), added[0].0);
        let mut files = project(kind);
        let other = if kind == Kind::Gopls {
            "b/b.go"
        } else {
            "a/src/b.rs"
        };
        files.retain(|(path, _)| *path != other);
        files.push((other, "def also\nuse cry\n"));
        files.extend(&added);
        let bench = Bench::of(kind, &files).await;
        let about = |path: &str, line: usize, symbol: &str| json!({"path": path, "line": line, "symbol": symbol});

        // What is found is listed, and it is said that it is not all.
        let uses = bench.ask("references", about(cry, 1, "cry")).await;
        let uses = uses.unwrap();
        assert!(note(&uses).contains(left_out), "{uses:#}");
        let mut built = bench.truth("cry");
        built.retain(|place| !place.contains("win") && !place.contains("gen"));
        assert_eq!(places(&items(&uses)), built);
        for (tool, args) in [
            ("symbols", json!({"query": "CR"})),
            ("diagnostics", json!({})),
        ] {
            let answer = bench.ask(tool, args).await.unwrap();
            assert!(note(&answer).contains(left_out), "{tool}: {answer:#}");
        }
        // Neither a name that is not in those files nor another file loses anything.
        bench.all("diagnostics", json!({"path": cry})).await;
        assert_eq!(bench.uses(other, "also").await, [format!("{other}:1")]);
        bench.all("symbols", json!({"query": "also"})).await;

        // Nor does such a file look like one without errors, or a name in it like one of nothing.
        let line = 1 + usize::from(kind == Kind::Gopls);
        for (tool, args) in [
            ("definition", about(path, line, "cry")),
            ("references", about(path, line, "cry")),
            ("diagnostics", json!({"path": path})),
        ] {
            let answer = bench.ask(tool, args).await.unwrap();
            let left_out = format!("toy left out {path}: nothing");
            assert!(note(&answer).contains(&left_out), "{tool}: {answer:#}");
            assert_eq!(items(&answer), Vec::<Value>::new());
        }

        for (path, text) in build {
            bench.write(path, text);
        }
        assert_eq!(bench.uses(cry, "cry").await, bench.truth("cry"));
        bench.all("symbols", json!({"query": "cry"})).await;
        bench.all("diagnostics", json!({})).await;
        bench.all("diagnostics", json!({"path": path})).await;
        if kind == Kind::Gopls {
            // An open file for another system is one it looks at apart from the others.
            let opened = bench.peer(0).await.params("textDocument/didOpen").await;
            assert_eq!(opened.len(), 0);
        }
    }
}

async fn a_list_that_may_be_cut_is_not_complete() {
    let mut files = project(Kind::Gopls);
    let names: String = (0..99).map(|number| format!("def c{number}\n")).collect();
    files.push(("c.go", &names));
    let bench = Bench::of(Kind::Gopls, &files).await;
    let answer = bench.ask("symbols", json!({"query": "cry"})).await.unwrap();
    assert!(note(&answer).contains("at most 100 symbols"), "{answer}");
    bench.write("c.go", "def c1\n");
    let found = bench.all("symbols", json!({"query": "cry"})).await;
    assert_eq!(places(&found), ["a.go:1"]);
}

// ----------------------------------------------------------------------------------------
// Servers that fail

async fn a_server_that_exits_is_started_again() {
    let behaviour = Behaviour {
        kind: Kind::Gopls,
        exits_in: vec!["textDocument/references".to_owned()],
        ..Behaviour::default()
    };
    let bench = Bench::new(behaviour, json!({}), &project(Kind::Gopls)).await;
    let args = json!({"path": "b/b.go", "line": 1, "symbol": "cry"});
    let error = bench.ask("references", args.clone()).await.unwrap_err();
    assert_eq!(
        (error.message.as_str(), reason(&error)),
        ("toy exited", "server_exited")
    );
    assert_eq!(error.retryable, Some(true));
    let found = bench.all("definition", args.clone()).await;
    assert_eq!(places(&found), ["a.go:1"]);
    // Or while nobody asks.
    let peer = bench.peer(1).await;
    peer.order("exit").await;
    peer.end().await;
    let mut answer = bench.ask("definition", args.clone()).await;
    if answer.is_err() {
        // It was asked before its end was seen.
        answer = bench.ask("definition", args).await;
    }
    assert_eq!(places(&items(&answer.unwrap())), ["a.go:1"]);
    assert_eq!(bench.starts().await, 3);
}

async fn a_server_that_keeps_ending_is_left_alone() {
    let behaviour = Behaviour {
        kind: Kind::Gopls,
        exits: true,
        ..Behaviour::default()
    };
    let bench = Bench::new(behaviour, json!({}), &project(Kind::Gopls)).await;
    let args = json!({"path": "b/b.go", "line": 1, "symbol": "cry"});
    for number in 0..3 {
        let error = bench.ask("definition", args.clone()).await.unwrap_err();
        assert_eq!(reason(&error), "server_unavailable", "{error:?}");
        assert!(
            error.message.contains("before it answered initialize"),
            "{error:?}"
        );
        bench.peer(number).await;
    }
    let error = bench.ask("definition", args).await.unwrap_err();
    assert_eq!(reason(&error), "server_keeps_ending");
    assert_eq!(bench.starts().await, 3);
}

async fn a_server_that_breaks_the_protocol_is_stopped() {
    for (writes, part) in [
        ("header", "without a valid Content-Length"),
        ("length", "sent a message of"),
        ("deep", "nested too deeply"),
    ] {
        let behaviour = Behaviour {
            kind: Kind::Gopls,
            writes: writes.to_owned(),
            ..Behaviour::default()
        };
        let bench = Bench::new(behaviour, json!({}), &project(Kind::Gopls)).await;
        let error = bench
            .ask("symbols", json!({"query": "cry"}))
            .await
            .unwrap_err();
        assert_eq!(reason(&error), "server_exited");
        assert!(error.message.contains(part), "{writes}: {error:?}");
        bench.peer(0).await.end().await;
        let args = json!({"path": "b/b.go", "line": 1, "symbol": "cry"});
        assert_eq!(places(&bench.all("definition", args).await), ["a.go:1"]);
        assert_eq!(bench.starts().await, 2);
    }
}

async fn a_server_that_does_not_answer_is_not_waited_for() {
    let behaviour = Behaviour {
        kind: Kind::Gopls,
        holds: vec!["textDocument/references".to_owned()],
        ..Behaviour::default()
    };
    let bench = Bench::new(behaviour, json!({}), &project(Kind::Gopls)).await;
    let args = json!({"path": "a.go", "line": 1, "symbol": "cry"});
    assert_eq!(bench.all("definition", args.clone()).await.len(), 1);
    let peer = bench.peer(0).await;
    let (servers, workspace) = (&bench.servers, &bench.workspace);
    let cancel = CancelToken::new();
    let answer = ask_within(
        4_000,
        servers,
        workspace,
        "references",
        args.clone(),
        cancel,
    );
    let answer = tokio::time::timeout(Duration::from_millis(4_000), answer).await;
    let answer = answer.expect("it is answered before the deadline").unwrap();
    assert!(note(&answer).contains("did not answer in time"), "{answer}");
    peer.received("$/cancelRequest", 1).await;

    let cancel = CancelToken::new();
    let asking = tokio::spawn(ask(servers, workspace, "references", args, cancel.clone()));
    peer.received("textDocument/references", 2).await;
    cancel.cancel();
    let error = asking.await.unwrap().unwrap_err();
    assert_eq!(error.code.as_str(), "cancelled");
    peer.received("$/cancelRequest", 2).await;
    // What it answers late is nobody's answer.
    peer.order("answer").await;
    assert_eq!(bench.uses("a.go", "cry").await, bench.truth("cry"));
    assert_eq!(bench.starts().await, 1);
}

async fn content_modified_is_asked_again() {
    let behaviour = Behaviour {
        kind: Kind::RustAnalyzer,
        modified: 2,
        ..Behaviour::default()
    };
    let bench = Bench::new(behaviour, json!({}), &project(Kind::RustAnalyzer)).await;
    assert_eq!(bench.uses("a/src/lib.rs", "cry").await, bench.truth("cry"));
    let asked = bench.peer(0).await.params("textDocument/references").await;
    assert_eq!(asked.len(), 3);
}

async fn a_server_may_ask_its_client() {
    let behaviour = Behaviour {
        kind: Kind::Gopls,
        asks: true,
        ..Behaviour::default()
    };
    let bench = Bench::new(behaviour, json!({}), &project(Kind::Gopls)).await;
    assert_eq!(bench.uses("a.go", "cry").await, bench.truth("cry"));
    assert_eq!(bench.all("symbols", json!({"query": "cry"})).await.len(), 1);
    let answers = |events: &[Value]| -> Vec<Value> {
        let messages = events.iter().map(|event| event["message"].clone());
        messages
            .filter(|message| message.is_object() && message["method"].is_null())
            .collect()
    };
    let peer = bench.peer(0).await;
    peer.until(|events| answers(events).len() == 7).await;
    let answers = answers(&peer.events.borrow());
    let folders = &peer.params("initialize").await[0]["workspaceFolders"];
    let results = [
        json!({"applied": false, "failureReason": "this client does not change files"}),
        json!([3, null]),
        folders.clone(),
        Value::Null,
        json!({"success": false}),
        Value::Null,
    ];
    for (number, result) in results.iter().enumerate() {
        let answer = &answers[number];
        assert_eq!(answer["id"], number + 1);
        assert_eq!(answer.get("result"), Some(result), "{answer}");
    }
    assert_eq!(answers[6]["error"]["code"], -32601);
}

async fn standard_error_is_for_the_log() {
    let behaviour = Behaviour {
        kind: Kind::Gopls,
        floods: 1 << 20,
        exits_in: vec!["textDocument/references".to_owned()],
        ..Behaviour::default()
    };
    let bench = Bench::new(behaviour, json!({}), &project(Kind::Gopls)).await;
    let args = json!({"path": "a.go", "line": 1, "symbol": "cry"});
    assert_eq!(bench.all("definition", args.clone()).await.len(), 1);
    assert!(bench.log.lock().unwrap().is_empty());
    let error = bench.ask("references", args.clone()).await.unwrap_err();
    assert_eq!(error.message, "toy exited");
    // The next server is started when the last one is gone, and then the log knows.
    assert_eq!(bench.all("definition", args).await.len(), 1);
    let log = bench.log.lock().unwrap();
    assert_eq!(log.len(), 1);
    assert!(log[0].starts_with("toy exited"), "{}", log[0]);
    assert!(log[0].ends_with("a secret of the project\n"), "{}", log[0]);
    assert!(log[0].len() < 8 * 1024 + 100, "{}", log[0].len());
}

// ----------------------------------------------------------------------------------------
// Diagnostics

async fn problems_are_the_errors_and_warnings_of_now() {
    let mut cases: Vec<(Kind, &str)> = PRESETS.map(|kind| (kind, "")).into();
    cases.extend([(Kind::Plain, "offer"), (Kind::Plain, "register")]);
    for (kind, diagnostics) in cases {
        let behaviour = Behaviour {
            kind,
            diagnostics: diagnostics.to_owned(),
            ..Behaviour::default()
        };
        let bench = Bench::new(behaviour, json!({}), &project(kind)).await;
        let (a, b) = (declaring(kind), project(kind).last().unwrap().0);
        let problems = |path: Option<&str>| {
            let args = path.map_or(json!({}), |path| json!({"path": path}));
            let asking = bench.asking("diagnostics", args);
            async move {
                let answer = asking.await.unwrap().unwrap();
                let shown = |item: &Value| {
                    let (path, line) = (item["path"].as_str().unwrap(), &item["line"]);
                    format!("{path}:{line} {}", item["severity"].as_str().unwrap())
                };
                let shown: Vec<String> = items(&answer).iter().map(shown).collect();
                (shown, answer["complete"].as_bool().unwrap())
            }
        };
        let whole = kind != Kind::Plain;
        // Cargo leaves out what depends on code with errors.
        let broken = whole && kind != Kind::RustAnalyzer;
        assert_eq!(problems(None).await, (vec![], whole), "{kind:?}");

        bench.write(b, "warn hint\nuse gone\n");
        let warned = [format!("{b}:2 error"), format!("{b}:1 warning")].to_vec();
        assert_eq!(problems(None).await, (warned.clone(), broken), "{kind:?}");
        assert_eq!(problems(Some(b)).await, (warned, broken), "{kind:?}");
        assert_eq!(problems(Some(a)).await, (vec![], broken), "{kind:?}");

        // A change in one file breaks another one.
        bench.write(b, "use cry\n");
        assert_eq!(problems(None).await, (vec![], whole), "{kind:?}");
        let text = std::fs::read_to_string(bench.root.join(a)).unwrap();
        bench.write(a, &text.replace("cry", "wail"));
        let missing = vec![format!("{b}:1 error")];
        assert_eq!(
            problems(Some(b)).await,
            (missing.clone(), broken),
            "{kind:?}"
        );
        assert_eq!(problems(None).await, (missing, broken), "{kind:?}");
        bench.write(a, &text);
        assert_eq!(problems(Some(b)).await, (vec![], whole), "{kind:?}");
        assert_eq!(bench.starts().await, 1);
    }
}

async fn problems_are_pushed_by_a_server_that_cannot_be_asked() {
    for diagnostics in ["push", "late"] {
        let behaviour = Behaviour {
            diagnostics: diagnostics.to_owned(),
            ..Behaviour::default()
        };
        let bench = Bench::new(behaviour, json!({}), &project(Kind::Plain)).await;
        for (text, count) in [
            ("use gone\n", 1),
            ("use gone\nuse gone\n", 2),
            ("use cry\n", 0),
        ] {
            bench.write("b.toy", text);
            let args = json!({"path": "b.toy"});
            let answer = bench.ask("diagnostics", args).await.unwrap();
            assert_eq!(
                items(&answer).len(),
                count,
                "{diagnostics}, {text}: {answer}"
            );
            note(&answer);
        }
    }
}

const FLYCHECK: &str = "rust-analyzer/runFlycheck";

fn checking() -> Behaviour {
    Behaviour {
        kind: Kind::RustAnalyzer,
        holds: vec![FLYCHECK.to_owned()],
        ..Behaviour::default()
    }
}

async fn cargo_checks_once_for_every_state() {
    let bench = Bench::new(checking(), json!({}), &project(Kind::RustAnalyzer)).await;
    bench.write("a/src/b.rs", "warn\n");
    let whole = bench.asking("diagnostics", json!({}));
    let one = bench.asking("diagnostics", json!({"path": "a/src/b.rs"}));
    let peer = bench.peer(0).await;
    peer.received(FLYCHECK, 1).await;
    // Both have asked the server what it knows by itself, or wait for the check.
    peer.received("textDocument/diagnostic", 1).await;
    peer.order("check").await;
    for asking in [whole, one] {
        let answer = asking.await.unwrap().unwrap();
        assert_eq!(places(&items(&answer)), ["a/src/b.rs:1"]);
    }
    assert_eq!(bench.all("diagnostics", json!({})).await.len(), 1);
    assert_eq!(peer.params(FLYCHECK).await.len(), 1, "nothing has changed");
    bench.write("a/src/b.rs", "warn\nwarn\n");
    let again = bench.asking("diagnostics", json!({}));
    peer.received(FLYCHECK, 2).await;
    peer.order("check").await;
    assert_eq!(items(&again.await.unwrap().unwrap()).len(), 2);

    // A check goes on after the calls that wait for it.
    let options = json!({"wait_ms": 1_000});
    let bench = Bench::new(checking(), options, &project(Kind::RustAnalyzer)).await;
    bench.write("a/src/b.rs", "warn\n");
    let answer = bench.ask("diagnostics", json!({})).await.unwrap();
    assert!(note(&answer).contains("still checking"), "{answer}");
    let peer = bench.peer(0).await;
    peer.received(FLYCHECK, 1).await;
    peer.order("check").await;
    let mut answer = answer;
    while answer["complete"] == false {
        answer = bench.ask("diagnostics", json!({})).await.unwrap();
    }
    assert_eq!(places(&items(&answer)), ["a/src/b.rs:1"]);
    assert_eq!(peer.params(FLYCHECK).await.len(), 1);
}

async fn a_check_ends_when_the_files_change() {
    let bench = Bench::new(checking(), json!({}), &project(Kind::RustAnalyzer)).await;
    bench.write("a/src/b.rs", "warn\n");
    let asking = bench.asking("diagnostics", json!({}));
    let peer = bench.peer(0).await;
    peer.received(FLYCHECK, 1).await;
    bench.write("a/src/b.rs", "nothing\nwarn\n");
    // Another question notices the change. The check of the last state is given up, and the call
    // that waits for it gets the one of the new state.
    assert_eq!(bench.uses("a/src/lib.rs", "cry").await, bench.truth("cry"));
    peer.received("rust-analyzer/cancelFlycheck", 1).await;
    peer.received(FLYCHECK, 2).await;
    peer.order("check").await;
    let answer = asking.await.unwrap().unwrap();
    assert_eq!(places(&items(&answer)), ["a/src/b.rs:2"]);
    let revision = bench.workspace.revision().await.unwrap();
    assert_eq!(answer["revision"], revision.as_str());
}

// ----------------------------------------------------------------------------------------
// Processes

async fn a_server_has_its_directories_and_its_variables() {
    let bench = Bench::of(Kind::RustAnalyzer, &project(Kind::RustAnalyzer)).await;
    agree(
        &bench,
        Kind::RustAnalyzer,
        "a/src/lib.rs",
        "cry",
        "at the start",
    )
    .await;
    let peer = bench.peer(0).await;
    let start = peer.events.borrow()[0].clone();
    assert_eq!(start["directory"], bench.workspace.root().unwrap());
    assert_eq!(start["variables"]["CARGO_NET_OFFLINE"], "true");
    let temporary = PathBuf::from(start["temporary"].as_str().unwrap());
    assert!(temporary.is_dir());
    assert_ne!(temporary, std::env::temp_dir());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = temporary.metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }
    write(&temporary.join("in/left"), "x");
    bench.servers.stop().await;
    assert!(!temporary.exists());
    // Asked nicely.
    let methods = peer.methods().await;
    assert_eq!(methods[methods.len() - 2..], ["shutdown", "exit"]);
}

async fn a_stop_ends_everything_a_server_started() {
    let behaviour = Behaviour {
        kind: Kind::Gopls,
        child: true,
        stays: true,
        ..Behaviour::default()
    };
    let options = json!({"stop_ms": 300});
    let bench = Bench::new(behaviour, options, &project(Kind::Gopls)).await;
    assert_eq!(bench.uses("a.go", "cry").await, bench.truth("cry"));
    let (one, other) = (bench.peer(0).await, bench.peer(1).await);
    let started = std::time::Instant::now();
    bench.servers.stop().await;
    assert!(started.elapsed() < bench.servers.stop_limit() + Duration::from_secs(5));
    one.end().await;
    other.end().await;
    let args = json!({"path": "a.go", "line": 1, "symbol": "cry"});
    let error = bench.ask("definition", args).await.unwrap_err();
    assert_eq!(error.message, "the language servers were stopped");
}

async fn a_stop_ends_the_calls_that_run() {
    // One that has asked, one whose server is loading, and one whose server is starting.
    let holds = vec!["textDocument/references".to_owned()];
    let cases = [
        (Kind::Gopls, false, holds, "textDocument/references"),
        (Kind::RustAnalyzer, true, Vec::new(), "initialized"),
        (Kind::RustAnalyzer, true, vec!["initialize".to_owned()], ""),
    ];
    for (kind, hold, holds, until) in cases {
        let behaviour = Behaviour {
            kind,
            hold,
            holds,
            ..Behaviour::default()
        };
        let bench = Bench::new(behaviour, json!({}), &project(kind)).await;
        let args = json!({"path": declaring(kind), "line": 1, "symbol": "cry"});
        let asking = bench.asking("references", args);
        let peer = bench.peer(0).await;
        if !until.is_empty() {
            peer.received(until, 1).await;
        }
        bench.servers.stop().await;
        let error = asking.await.unwrap().unwrap_err();
        assert!(error.message.contains("stopped"), "{error:?}");
        peer.end().await;
        assert_eq!(bench.starts().await, 1);
    }
}

/// Removes a directory only when the server in it has ended.
struct Careful {
    inner: Arc<DirWorkspaces>,
    peers: watch::Receiver<Vec<Arc<Peer>>>,
}

impl Careful {
    async fn ended(&self, number: usize) {
        let peer = self.peers.borrow()[number].clone();
        peer.end().await;
    }
}

#[async_trait::async_trait]
impl WorkspaceProvider for Careful {
    async fn open(&self, request: OpenWorkspace) -> Result<Arc<dyn Workspace>, ErrorObject> {
        self.inner.open(request).await
    }

    async fn discard(&self, run: &RunId, id: &WorkspaceId) -> Result<(), ErrorObject> {
        self.ended(2).await;
        self.inner.discard(run, id).await
    }

    async fn release_run(&self, run: &RunId) -> Result<bool, ErrorObject> {
        self.ended(1).await;
        self.inner.release_run(run).await
    }
}

async fn servers_end_before_their_directory_is_removed() {
    let bench = Bench::of(Kind::Gopls, &project(Kind::Gopls)).await;
    let guard = bench.servers.guard(Arc::new(Careful {
        inner: bench.provider.clone(),
        peers: bench.peers.clone(),
    }));
    let spec = DirWorkspaces::spec(WorkspaceKind::Disposable, &bench.root, GRANTS.into());
    let run = RunId::new("run_2").unwrap();
    let id = WorkspaceId::new("ws_1").unwrap();
    let request = OpenWorkspace::new(run.clone(), id, spec);
    let first = guard.open(request).await.unwrap();
    let fork = WorkspaceId::new("ws_2").unwrap();
    let second = first.fork(fork.clone()).await.unwrap();

    // The workspace of the user keeps its server.
    assert_eq!(bench.uses("a.go", "cry").await, bench.truth("cry"));
    let ask = |workspace: &Arc<dyn Workspace>| {
        let at = json!({"path": "b/b.go", "line": 1, "symbol": "cry"});
        let cancel = CancelToken::new();
        ask(&bench.servers, workspace, "definition", at, cancel)
    };
    ask(&first).await.unwrap();
    bench.peer(1).await;
    ask(&second).await.unwrap();
    bench.peer(2).await;
    guard.discard(&run, &fork).await.unwrap();
    assert!(!Path::new(&second.root().unwrap()).exists());
    assert!(ask(&second).await.is_err());
    ask(&first).await.unwrap();
    guard.release_run(&run).await.unwrap();
    assert_eq!(bench.starts().await, 3);
    let methods = bench.peer(0).await.methods().await;
    assert!(!methods.contains(&"shutdown".to_owned()));
}

async fn the_oldest_idle_server_makes_room() {
    let behaviour = Behaviour {
        kind: Kind::Gopls,
        holds: vec!["textDocument/references".to_owned()],
        ..Behaviour::default()
    };
    let options = json!({"max_running": 2});
    let bench = Bench::new(behaviour, options, &project(Kind::Gopls)).await;
    let mut workspaces = vec![bench.workspace.clone()];
    for run in ["run_2", "run_3"] {
        let spec = DirWorkspaces::spec(WorkspaceKind::Disposable, &bench.root, GRANTS.into());
        workspaces.push(open(&bench.provider, run, spec).await);
    }
    let asking = |number: usize, tool: &str| {
        let at = json!({"path": "b/b.go", "line": 1, "symbol": "cry"});
        let cancel = CancelToken::new();
        tokio::spawn(ask(&bench.servers, &workspaces[number], tool, at, cancel))
    };
    for number in [0, 1, 0] {
        asking(number, "definition").await.unwrap().unwrap();
    }
    assert_eq!(bench.starts().await, 2);
    asking(2, "definition").await.unwrap().unwrap();
    bench.peer(1).await.end().await;
    assert_eq!(bench.starts().await, 3);

    // Both that run have a question: the third waits until one is free.
    let busy = [asking(0, "references"), asking(2, "references")];
    for number in [0, 2] {
        bench
            .peer(number)
            .await
            .received("textDocument/references", 1)
            .await;
    }
    let mut waits = asking(1, "definition");
    let early = tokio::time::timeout(Duration::from_millis(300), &mut waits).await;
    assert!(early.is_err());
    assert_eq!(bench.starts().await, 3);
    bench.peer(2).await.order("answer").await;
    waits.await.unwrap().unwrap();
    bench.peer(2).await.end().await;
    bench.peer(0).await.order("answer").await;
    for busy in busy {
        assert_eq!(busy.await.unwrap().unwrap()["complete"], true);
    }
    assert_eq!(bench.starts().await, 4);
}

async fn an_idle_server_is_stopped() {
    let behaviour = Behaviour {
        kind: Kind::Gopls,
        holds: vec!["textDocument/references".to_owned()],
        ..Behaviour::default()
    };
    let options = json!({"idle_ms": 200});
    let bench = Bench::new(behaviour, options, &project(Kind::Gopls)).await;
    let args = json!({"path": "a.go", "line": 1, "symbol": "cry"});
    let asking = bench.asking("references", args);
    let peer = bench.peer(0).await;
    peer.received("textDocument/references", 1).await;
    // It is not idle while somebody waits for it.
    let end = tokio::time::timeout(Duration::from_millis(600), peer.end());
    assert!(end.await.is_err());
    peer.order("answer").await;
    asking.await.unwrap().unwrap();
    peer.end().await;
    let args = json!({"path": "b/b.go", "line": 1, "symbol": "cry"});
    assert_eq!(bench.all("definition", args).await.len(), 1);
    assert_eq!(bench.starts().await, 2);
}

// ----------------------------------------------------------------------------------------
// In an engine

async fn an_agent_sees_what_its_patch_changed() {
    let bench = Bench::of(Kind::Gopls, &project(Kind::Gopls)).await;
    let patch = "--- a/b/b.go\n+++ b/b/b.go\n@@ -1 +1,2 @@\n use cry\n+use gone\n";
    let uses = json!({"path": "a.go", "line": 1, "symbol": "cry"});
    let actions = [
        ("code.references", uses.clone()),
        ("code.diagnostics", json!({})),
        ("workspace.apply_patch", json!({ "patch": patch })),
        ("code.diagnostics", json!({"path": "b/b.go"})),
        ("code.references", uses),
    ];
    let names: BTreeSet<&str> = actions.iter().map(|(name, _)| *name).collect();
    let config = json!({
        "version": 1,
        "controller": {"kind": "builtin", "name": "steps"},
        "tools": names,
        "grants": ["fs.read", "fs.write", "exec"],
        "policy": {"default": "allow"},
        "budget": {"max_steps": 20},
    });
    let steps = FnController::new(move |call: DecideCall| -> Result<Decision, ErrorObject> {
        let mut state = call.state.clone();
        let mut results = state.get("results").cloned().unwrap_or_else(|| json!([]));
        if let ControllerEvent::Tool { result, .. } = &call.event {
            let result = result.as_ref().map(|output| output.value.clone());
            let result = result.unwrap_or_else(|error| json!({ "error": error }));
            results.as_array_mut().unwrap().push(result);
        }
        let done = results.as_array().unwrap().len();
        state.insert("results".to_owned(), results.clone());
        let action = match actions.get(done) {
            Some((name, args)) => json!({"type": "tool", "name": name, "args": args}),
            None => json!({"type": "finish", "output": {"results": results}}),
        };
        let action = serde_json::from_value(action).unwrap();
        Ok(Decision::new(state, action))
    });
    let provider = bench.servers.guard(bench.provider.clone());
    let mut builder = Engine::builder()
        .store(Arc::new(MemoryStore::new()))
        .workspaces(provider)
        .isolation(&Executor::new().available().await)
        .tool(Arc::new(reins_tools::tools::ApplyPatch::new(None)))
        .controller("steps", Arc::new(steps));
    for tool in bench.servers.tools() {
        builder = builder.tool(tool);
    }
    let engine = builder.build().unwrap();
    let mut task = Task::new(json!({}));
    task.workspace = Some(DirWorkspaces::spec(
        WorkspaceKind::Disposable,
        &bench.root,
        GRANTS.into(),
    ));
    let run = RunId::new("run_2").unwrap();
    let start = StartParams {
        task,
        config: serde_json::from_value(config).unwrap(),
        run: Some(run.clone()),
    };
    engine.start(start).await.unwrap();
    let result = loop {
        let result = engine.result(&run, Some(1_000)).await.unwrap();
        if result.status.is_final() {
            break result;
        }
    };
    assert_eq!(result.status, RunStatus::Completed, "{result:#?}");
    let output = result.output.unwrap();
    let value = |number: usize| &output["results"][number];
    assert_eq!(
        places(&items(value(0))),
        ["a.go:1", "b/b.go:1"],
        "{output:#}"
    );
    assert_eq!(value(1)["diagnostics"], json!([]));
    let found = &value(3)["diagnostics"][0];
    assert_eq!(
        (&found["line"], &found["message"]),
        (&json!(2), &json!("gone is not declared"))
    );
    for number in [0, 1, 3, 4] {
        assert_eq!(value(number)["complete"], true, "{output:#}");
    }
    assert_eq!(value(0)["revision"], value(1)["revision"]);
    assert_ne!(value(1)["revision"], value(3)["revision"]);
    assert_eq!(value(3)["revision"], value(4)["revision"]);
    assert_eq!(bench.starts().await, 1);
    bench.servers.stop().await;
    bench.peer(0).await.end().await;
}
