//! The tools with a language server for a toy language (`server`), which is this binary itself:
//! so the tests run everywhere without a network and without anything installed. What the real
//! servers do is played by the fixture and compared with them in `tests/real.rs`.
//!
//! A test waits for what the server says it received, never for a time. A limit is short only
//! where the limit is what is tested.

#[path = "../../tools/tests/launcher/mod.rs"]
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
    typescript_comes_from_beside_the_server_and_not_from_the_workspace,
    a_stop_ends_everything_a_server_started,
    a_stop_ends_the_calls_that_run,
    servers_end_before_their_directory_is_removed,
    the_oldest_idle_server_makes_room,
    an_idle_server_is_stopped,
    an_agent_sees_what_its_patch_changed,
    // How the state of a server follows the workspace.
    a_check_of_a_state_that_is_over_is_not_waited_for,
    every_question_during_changes_is_answered,
    a_check_with_fewer_runs_than_projects_ends,
    a_server_that_reads_a_change_late_is_waited_for,
    a_released_run_gets_no_other_server,
    packages_that_come_start_the_server_again,
    a_project_with_something_missing_is_loaded_again,
    vendored_code_is_not_the_projects,
    what_a_link_leads_to_may_have_changed,
    a_document_that_cannot_be_sent_starts_the_server_again,
    a_file_that_is_ignored_is_not_deleted,
    a_module_that_is_not_in_the_go_work_is_alone,
    a_check_that_failed_for_one_project_is_not_complete,
    a_check_that_was_not_finished_is_started_again,
    // What an answer says beside its list
    files_with_the_name_and_no_use_of_it_are_named,
    the_files_with_the_name_are_counted_when_they_are_many,
    python_files_that_the_configuration_leaves_out_are_told_one_by_one,
    a_change_in_every_project_is_in_the_next_answer,
    a_project_is_loaded_by_a_file_of_its_own,
    only_projects_that_a_server_is_told_of_are_counted,
    a_search_finds_what_only_an_outline_has,
    sources_that_no_server_reads_are_named_with_the_problems,
    a_file_that_cannot_be_opened_could_not_be_checked,
    a_dollar_is_part_of_a_name_in_javascript,
    a_policy_with_paths_does_not_open_answers_about_other_files,
    what_a_server_says_is_wrong_with_it_is_passed_on,
    a_project_that_is_too_large_is_named,
    an_error_that_two_sources_find_is_listed_once,
    servers_that_were_asked_about_different_files_are_noticed,
    // Servers without a preset.
    an_edit_is_sent_as_the_server_takes_it,
    a_server_catches_up_before_it_is_asked,
    a_save_is_told_to_a_server_that_wants_to_know,
    a_server_that_reads_nothing_before_a_file_is_open_gets_one,
    settings_are_sent_and_not_only_answered,
    files_a_server_is_silent_about_are_waited_for_together,
    what_a_server_cannot_do_is_said,
    what_is_no_longer_there_is_not_listed,
    a_note_ends_with_what_helps,
    // What a server is told, and which files count.
    a_file_that_is_asked_about_stays_open,
    a_directory_named_vendor_may_be_the_projects,
    what_no_go_build_takes_is_not_checked_with_the_rest,
    a_file_that_changed_while_it_was_read_is_told_again,
    many_files_without_a_project_are_left_out_at_once,
    a_file_that_was_closed_is_not_forgotten,
    // What a server is asked once more.
    what_comes_is_in_the_next_answer,
    a_finished_check_is_handed_out_while_something_is_missing,
    what_a_go_server_cannot_import_is_said_with_the_uses,
    a_server_that_loads_slowly_is_seldom_made_to,
    a_note_that_ended_a_check_is_not_kept,
    // What is waited for, and what the check with cargo decides.
    a_server_that_takes_long_to_end_is_not_called_busy,
    a_server_that_closes_its_input_is_started_again,
    a_file_a_server_is_silent_about_is_waited_for_as_long_as_others,
    what_only_seems_wrong_is_no_error_when_cargo_finds_none,
    the_first_error_of_cargo_is_named_wherever_it_is,
    a_check_is_ended_once_it_has_begun,
    changed_files_are_checked_first,
    // Arguments and what a note advises.
    a_line_may_be_a_whole_number_with_a_point,
    a_note_about_problems_advises_no_search,
    // Where the name is beside the places.
    lines_with_the_name_and_no_place_are_listed,
    a_name_that_was_given_later_is_looked_for_too,
    the_uses_under_every_name_are_listed,
    a_name_whose_other_uses_are_not_found_is_said,
    the_uses_of_something_else_are_not_added,
    an_import_of_something_else_is_no_use,
    the_uses_of_a_default_export_are_added,
    a_question_that_harms_the_server_when_it_is_cancelled_is_not,
    what_gives_a_name_away_is_read_from_the_text,
    what_is_found_in_time_is_an_answer,
    a_file_that_changes_before_it_is_read_is_said,
    a_line_end_that_only_the_server_knows_is_said,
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
        Self::with(behaviour, options, files, json!({})).await
    }

    /// [`new`](Self::new) with other members of the server's configuration. A `command` is what
    /// starts this binary.
    async fn with(
        behaviour: Behaviour,
        options: Value,
        files: &[(&str, &str)],
        members: Value,
    ) -> Self {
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
        let played = serde_json::to_string(&behaviour).unwrap();
        let program = this_binary();
        let mut config = json!({
            "command": [program.to_str().unwrap()],
            "settings": {"toy": {"words": 3}},
        });
        match preset {
            Some(preset) => config["preset"] = preset.into(),
            None => config["files"] = json!({"toy": "toy"}),
        }
        if behaviour.kind == Kind::TypeScript {
            config["initialization_options"] = json!({"tsserver": {"path": "some"}});
        }
        for (name, value) in members.as_object().unwrap() {
            config[name] = value.clone();
        }
        let command = config["command"].as_array_mut().unwrap();
        command.extend([SERVER.into(), played.into()]);
        let mut all = json!({"servers": {"toy": config.clone()}});
        for (name, value) in options.as_object().unwrap() {
            if name == "beside" {
                // A second server that does the same for these files.
                let mut config = config.clone();
                config.as_object_mut().unwrap().remove("preset");
                config["files"] = value.clone();
                all["servers"]["beside"] = config;
            } else if name == "missing" {
                // One that is not installed.
                all["servers"]["missing"] = json!({"command": ["no-such-server"], "files": value});
            } else {
                all[name] = value.clone();
            }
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

/// The files an answer names beside its list.
fn also_in(answer: &Value) -> Vec<&str> {
    let files = answer["also_in"].as_array().into_iter().flatten();
    files.map(|file| file["path"].as_str().unwrap()).collect()
}

/// The question about `cry` in line 1 of `path`.
fn cry(path: &str) -> Value {
    json!({"path": path, "line": 1, "symbol": "cry"})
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
    for number in 0..500 {
        bench.write(&format!("many/{number}.go"), "use cry\n");
    }
    agree(&bench, Kind::Gopls, "a.go", "cry", "500 changes").await;
    // A file with the text it had is told again, but is no change.
    for number in 0..500 {
        bench.write(&format!("many/{number}.go"), "use cry\n");
    }
    bench.write("b/b.go", "nothing\n");
    agree(&bench, Kind::Gopls, "a.go", "cry", "the same texts").await;
    let told = first.params(changes).await.len();
    assert_eq!(bench.starts().await, 1);
    for number in 0..501 {
        bench.write(&format!("many/{number}.go"), "nothing\n");
    }
    agree(&bench, Kind::Gopls, "a.go", "cry", "501 changes").await;
    assert_eq!(bench.starts().await, 2);
    first.end().await;
    // The last changes were not told: it was asked to end.
    assert_eq!(first.params(changes).await.len(), told);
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
    let loose: Vec<(String, &str)> = (0..70)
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
        (Kind::TypeScript, loose[..69].to_vec(), None),
        (Kind::TypeScript, other, None),
        (
            Kind::TypeScript,
            loose.clone(),
            Some("left out 9/l.ts: no project it has loaded"),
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
            assert!(!opened.is_empty());
            for params in opened {
                assert_eq!(params["textDocument"]["languageId"], "plaintext");
            }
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
        ("toy exited; use workspace.search instead", "server_exited")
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
        ("list", "not an object"),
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
    peer.until(|events| answers(events).len() == 8).await;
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
    assert_eq!(error.message, "toy exited; use workspace.search instead");
    // The next server is started when the last one is gone, and then the log knows.
    assert_eq!(bench.all("definition", args).await.len(), 1);
    let log = bench.log.lock().unwrap();
    assert_eq!(log.len(), 1);
    assert!(log[0].starts_with("toy exited. The end"), "{}", log[0]);
    assert!(log[0].ends_with("a secret of the project\n"), "{}", log[0]);
    assert!(log[0].len() < 8 * 1024 + 100, "{}", log[0].len());
}

// ----------------------------------------------------------------------------------------
// Diagnostics

async fn problems_are_the_errors_and_warnings_of_now() {
    let preset = |kind| Behaviour {
        kind,
        ..Behaviour::default()
    };
    let mut cases: Vec<Behaviour> = PRESETS.map(preset).into();
    cases.push(Behaviour {
        diagnostics: "offer".to_owned(),
        ..Behaviour::default()
    });
    cases.push(Behaviour {
        registers: vec!["textDocument/diagnostic".to_owned()],
        ..Behaviour::default()
    });
    for behaviour in cases {
        let kind = behaviour.kind;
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

        bench.write(b, "warn hint\nuse lost\n");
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
    // It may take longer than that to start.
    let cry = json!({"path": "a/src/lib.rs", "line": 1, "symbol": "cry"});
    while bench.ask("references", cry.clone()).await.unwrap()["complete"] == false {}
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

async fn typescript_comes_from_beside_the_server_and_not_from_the_workspace() {
    let programs = tempfile::tempdir().unwrap();
    let name = format!("typescript-server{}", std::env::consts::EXE_SUFFIX);
    let program = programs.path().join(&name);
    #[cfg(unix)]
    std::os::unix::fs::symlink(this_binary(), &program).unwrap();
    #[cfg(not(unix))]
    std::fs::copy(this_binary(), &program).unwrap();
    // Only the `PATH` of its own environment leads to it.
    let members = json!({
        "command": [name],
        "env": {"PATH": programs.path()},
        "initialization_options": {"hostInfo": "x"},
    });
    let mut files = project(Kind::TypeScript);
    files.push(("node_modules/typescript/lib/tsserver.js", "not this one"));
    let behaviour = || Behaviour {
        kind: Kind::TypeScript,
        ..Behaviour::default()
    };
    let args = json!({"path": "a.ts", "line": 1, "symbol": "cry"});

    let bench = Bench::with(behaviour(), json!({}), &files, members.clone()).await;
    let error = bench.ask("references", args.clone()).await.unwrap_err();
    let missing = "typescript (with lib/tsserver.js, beside typescript-language-server)";
    let expected = format!("{missing} is not installed; use workspace.search instead");
    assert!(!error.is_retryable());
    assert_eq!(error.message, expected);
    assert_eq!(bench.starts().await, 0);

    let library = programs.path().join("node_modules/typescript/lib");
    write(&library.join("tsserver.js"), "this one");
    let bench = Bench::with(behaviour(), json!({}), &files, members).await;
    bench.ask("references", args).await.unwrap();
    let told = bench.peer(0).await.params("initialize").await;
    let options = &told[0]["initializationOptions"];
    assert_eq!(options["tsserver"]["path"], library.to_str().unwrap());
    assert_eq!(options["tsserver"]["useSyntaxServer"], "never");
    assert_eq!(options["hostInfo"], "x");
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

/// What each of `actions` gives a run with the configuration `config`, one after the other.
async fn run(bench: &Bench, config: Value, actions: Vec<(&'static str, Value)>) -> Vec<Value> {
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
    result.output.unwrap()["results"]
        .as_array()
        .unwrap()
        .clone()
}

async fn an_agent_sees_what_its_patch_changed() {
    let bench = Bench::of(Kind::Gopls, &project(Kind::Gopls)).await;
    let patch = "--- a/b/b.go\n+++ b/b/b.go\n@@ -1 +1,2 @@\n use cry\n+use lost\n";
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
    let output = json!({"results": run(&bench, config, actions.into()).await});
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
        (&json!(2), &json!("lost is not declared"))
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

// ----------------------------------------------------------------------------------------
// How the state of a server follows the workspace

async fn a_check_of_a_state_that_is_over_is_not_waited_for() {
    let behaviour = Behaviour {
        kind: Kind::RustAnalyzer,
        holds: vec!["textDocument/diagnostic".to_owned()],
        ..Behaviour::default()
    };
    let files = project(Kind::RustAnalyzer);
    let bench = Bench::new(behaviour, json!({}), &files).await;
    let about = json!({"path": "a/src/b.rs"});
    let first = bench.asking("diagnostics", about);
    let peer = bench.peer(0).await;
    peer.received("textDocument/diagnostic", 1).await;
    bench.write("a/src/b.rs", "use cry\nwarn\n");
    let args = json!({"path": "a/src/lib.rs", "line": 1, "symbol": "cry"});
    let mut second = bench.asking("references", args);
    let early = tokio::time::timeout(Duration::from_millis(300), &mut second).await;
    assert!(early.is_err(), "the first question holds the last state");
    // It starts the check of the last state while the change waits to be told.
    peer.order("answer").await;
    let first = first.await.unwrap().unwrap();
    assert_eq!(places(&items(&first)), ["a/src/b.rs:2"]);
    assert_eq!(items(&second.await.unwrap().unwrap()).len(), 2);
    let asked = peer.params("textDocument/diagnostic").await;
    assert_eq!(asked.len(), 2, "once for each state");
}

async fn every_question_during_changes_is_answered() {
    for kind in [Kind::RustAnalyzer, Kind::Gopls] {
        let bench = Bench::of(kind, &project(kind)).await;
        let (a, b) = (declaring(kind), project(kind).last().unwrap().0);
        for round in 0..30 {
            let mut asking = Vec::new();
            for number in 0..6 {
                bench.write(b, &format!("use cry\n{}", "warn\n".repeat(round + number)));
                let about = json!({"path": a, "line": 1, "symbol": "cry"});
                asking.push(bench.asking("diagnostics", json!({})));
                asking.push(bench.asking("references", about));
                asking.push(bench.asking("diagnostics", json!({"path": b})));
                if number % 2 == 0 {
                    tokio::time::sleep(Duration::from_millis(number as u64)).await;
                }
            }
            for asking in asking {
                asking.await.unwrap().unwrap();
            }
            let found = bench.all("diagnostics", json!({})).await;
            assert_eq!(found.len(), round + 5, "{kind:?}, round {round}");
        }
        assert_eq!(bench.starts().await, 1);
    }
}

async fn a_check_with_fewer_runs_than_projects_ends() {
    let behaviour = Behaviour {
        one_check: true,
        ..checking()
    };
    let files = [
        ("a/Cargo.toml", "[workspace]\n"),
        ("a/lib.rs", "warn\n"),
        ("b/Cargo.toml", ""),
        ("b/lib.rs", "warn\n"),
    ];
    let bench = Bench::new(behaviour, json!({}), &files).await;
    let first = bench.asking("diagnostics", json!({}));
    let peer = bench.peer(0).await;
    peer.received(FLYCHECK, 1).await;
    peer.order("check").await;
    assert_eq!(items(&first.await.unwrap().unwrap()).len(), 2);

    // One that goes on is ended for a change all the same.
    bench.write("b/lib.rs", "warn\nwarn\n");
    let second = bench.asking("diagnostics", json!({}));
    peer.received(FLYCHECK, 2).await;
    bench.write("b/lib.rs", "nothing\n");
    let third = bench.asking("diagnostics", json!({}));
    peer.received(FLYCHECK, 3).await;
    assert_eq!(peer.params("rust-analyzer/cancelFlycheck").await.len(), 1);
    peer.order("check").await;
    for asking in [second, third] {
        assert_eq!(items(&asking.await.unwrap().unwrap()).len(), 1);
    }
}

async fn a_server_that_reads_a_change_late_is_waited_for() {
    let kind = Kind::RustAnalyzer;
    let bench = Bench::of(kind, &project(kind)).await;
    agree(&bench, kind, declaring(kind), "cry", "at the start").await;
    let peer = bench.peer(0).await;
    peer.order("pause").await;
    peer.happened("paused").await;
    bench.write("a/src/new.rs", "use cry\n");
    bench.write("a/src/lib.rs", "def cry\nmod b;\nmod new;\n");
    let args = json!({"path": "a/src/lib.rs", "line": 1, "symbol": "cry"});
    let asking = bench.asking("references", args);
    peer.happened("taken").await;
    // Longer than it has to say that it loads again.
    tokio::time::sleep(Duration::from_millis(600)).await;
    peer.order("go").await;
    let answer = asking.await.unwrap().unwrap();
    assert_eq!(answer["complete"], true, "{answer:#}");
    assert_eq!(places(&items(&answer)), bench.truth("cry"));
}

/// Asks about a workspace while the workspaces of its run are removed.
struct Curious {
    inner: Arc<DirWorkspaces>,
    servers: Arc<LanguageServers>,
    workspace: Mutex<Option<Arc<dyn Workspace>>>,
}

#[async_trait::async_trait]
impl WorkspaceProvider for Curious {
    async fn open(&self, request: OpenWorkspace) -> Result<Arc<dyn Workspace>, ErrorObject> {
        self.inner.open(request).await
    }

    async fn release_run(&self, run: &RunId) -> Result<bool, ErrorObject> {
        let workspace = self.workspace.lock().unwrap().take().unwrap();
        let (args, cancel) = (json!({"query": "cry"}), CancelToken::new());
        let answer = ask(&self.servers, &workspace, "symbols", args, cancel).await;
        assert_eq!(answer.unwrap_err().code.as_str(), "not_found");
        self.inner.release_run(run).await
    }
}

async fn a_released_run_gets_no_other_server() {
    let behaviour = Behaviour {
        kind: Kind::RustAnalyzer,
        hold: true,
        ..Behaviour::default()
    };
    let files = project(Kind::RustAnalyzer);
    let bench = Bench::new(behaviour, json!({"max_running": 1}), &files).await;
    let run = RunId::new("run_2").unwrap();
    let spec = || DirWorkspaces::spec(WorkspaceKind::Disposable, &bench.root, GRANTS.into());
    let copy = open(&bench.provider, "run_2", spec()).await;
    let asking = |copy: &Arc<dyn Workspace>| {
        let args = json!({"path": "a/src/lib.rs", "line": 1, "symbol": "cry"});
        let cancel = CancelToken::new();
        tokio::spawn(ask(&bench.servers, copy, "references", args, cancel))
    };
    let waits = asking(&copy);
    let peer = bench.peer(0).await;
    peer.received("initialized", 1).await;
    bench.servers.release(&run).await;
    assert_eq!(waits.await.unwrap().unwrap_err().code.as_str(), "not_found");
    peer.end().await;
    assert_eq!(bench.starts().await, 1);

    // A question that comes later is one of a run that goes on.
    let waits = asking(&copy);
    bench.peer(1).await.received("initialized", 1).await;
    let fork = WorkspaceId::new("ws_2").unwrap();
    let second = asking(&copy.fork(fork).await.unwrap());
    let guard = bench.servers.guard(Arc::new(Curious {
        inner: bench.provider.clone(),
        servers: bench.servers.clone(),
        workspace: Mutex::new(Some(copy)),
    }));
    guard.release_run(&run).await.unwrap();
    for asking in [waits, second] {
        assert_eq!(
            asking.await.unwrap().unwrap_err().code.as_str(),
            "not_found"
        );
    }
    assert_eq!(bench.starts().await, 2);
}

async fn packages_that_come_start_the_server_again() {
    let modules = "node_modules/.package-lock.json";
    let packages = "venv/lib/python3.12/site-packages";
    for (kind, ignored, there, come) in [
        (Kind::TypeScript, "node_modules", modules, modules),
        (
            Kind::TypeScript,
            "node_modules",
            "web/package.json",
            &format!("web/{modules}"),
        ),
        (
            Kind::TypeScript,
            "node_modules",
            modules,
            &format!("../{modules}"),
        ),
        // Below many others.
        (
            Kind::TypeScript,
            "node_modules",
            "z/package.json",
            &format!("z/{modules}"),
        ),
        (
            Kind::Pyright,
            "venv",
            "venv/pyvenv.cfg",
            &format!("{packages}/new/__init__.py"),
        ),
    ] {
        let mut files = project(kind);
        files.push((".gitignore", ignored));
        files.push((there, "{}"));
        let bench = Bench::of(kind, &files).await;
        if there == "z/package.json" {
            for number in 0..200 {
                bench.write(&format!("many/{number}/package.json"), "{}");
            }
        }
        write_old(&bench.root.join(packages).join("old.py"), "");
        let before = bench.workspace.revision().await.unwrap();
        for _ in 0..2 {
            bench.all("diagnostics", json!({})).await;
        }
        assert_eq!(bench.starts().await, 1, "{kind:?}");
        bench.write(come, "new");
        assert_eq!(bench.workspace.revision().await.unwrap(), before);
        for _ in 0..2 {
            bench.all("diagnostics", json!({})).await;
        }
        assert_eq!(bench.starts().await, 2, "{kind:?}");
    }
}

/// What is missing may come without a change in the workspace.
async fn a_project_with_something_missing_is_loaded_again() {
    for (kind, path, missing) in [
        (Kind::Gopls, "a.go", "def cry\nuse gone\n"),
        (Kind::RustAnalyzer, "a/Cargo.toml", "gone = \"1\"\n"),
    ] {
        let bench = Bench::of(kind, &project(kind)).await;
        let whole = json!({});
        bench.all("diagnostics", whole.clone()).await;
        bench.all("diagnostics", whole.clone()).await;
        let peer = bench.peer(0).await;
        let loaded = async || {
            let vendored = |params: &Value| {
                let changes = params["changes"].as_array().unwrap().iter();
                let mut changes = changes.map(|change| change["uri"].as_str().unwrap());
                changes.any(|uri| uri.ends_with("vendor/modules.txt"))
            };
            let changes = peer.params("workspace/didChangeWatchedFiles").await;
            changes.iter().filter(|params| vendored(params)).count()
                + peer.params("rust-analyzer/reloadWorkspace").await.len()
        };
        assert_eq!(loaded().await, 0, "{kind:?}");
        let old = std::fs::read_to_string(bench.root.join(path)).unwrap();
        bench.write(path, missing);
        let one = json!({"path": declaring(kind)});
        for (count, args) in (1..).zip([whole.clone(), one, whole.clone()]) {
            let answer = bench.ask("diagnostics", args).await.unwrap();
            let said = answer["complete"] == false || !items(&answer).is_empty();
            assert!(said, "{kind:?}: {answer:#}");
            assert_eq!(loaded().await, count, "{kind:?}");
        }
        bench.write(path, &old);
        for _ in 0..2 {
            bench.all("diagnostics", whole.clone()).await;
            assert_eq!(loaded().await, 3, "{kind:?}");
        }
        assert_eq!(bench.starts().await, 1, "{kind:?}");
    }
}

/// Errors of a dependency are not listed, and what nothing in the build uses of it is not said.
async fn vendored_code_is_not_the_projects() {
    let mut files = project(Kind::Gopls);
    files.push(("vendor/modules.txt", ""));
    files.push(("vendor/dep/dep.go", "use nothing\n"));
    files.push(("vendor/dep/testdata/x.go", "use cry\n"));
    let bench = Bench::of(Kind::Gopls, &files).await;
    for text in ["use nothing\n", "\nuse nothing\n"] {
        bench.write("vendor/dep/dep.go", text);
        assert!(bench.all("diagnostics", json!({})).await.is_empty());
    }
    assert_eq!(bench.uses("a.go", "cry").await.len(), 2);
    let vendored = bench.all("diagnostics", json!({"path": "vendor/dep/dep.go"}));
    assert_eq!(vendored.await.len(), 1);
}

/// The changes a server was told of, as `number path`.
async fn told(bench: &Bench, peer: &Peer) -> Vec<String> {
    // Not the whole path: a drive is `C%3A` in a URI.
    let root = PathBuf::from(bench.workspace.root().unwrap());
    let root = root.file_name().unwrap().to_str().unwrap();
    let root = format!("/{}/", root.replace(' ', "%20"));
    let told = peer.params("workspace/didChangeWatchedFiles").await;
    let changes = told
        .iter()
        .flat_map(|params| params["changes"].as_array().unwrap());
    let change = |change: &Value| {
        let uri = change["uri"].as_str().unwrap();
        let path = uri.split_once(&root).map_or(uri, |(_, path)| path);
        format!("{} {path}", change["type"])
    };
    changes.map(change).collect()
}

async fn what_a_link_leads_to_may_have_changed() {
    #[cfg(unix)]
    {
        let mut files = project(Kind::Gopls);
        files.extend([(".gitignore", "made\n"), ("made/x.txt", "use cry\n")]);
        let bench = Bench::of(Kind::Gopls, &files).await;
        std::os::unix::fs::symlink("made/x.txt", bench.root.join("x.go")).unwrap();
        // Up to the second question it is told of every file that was written.
        for _ in 0..2 {
            assert_eq!(bench.uses("a.go", "cry").await, bench.truth("cry"));
        }
        bench.write("made/x.txt", "\nuse cry\nuse cry\n");
        bench.write("b/b.go", "\nuse cry\n");
        assert_eq!(bench.uses("a.go", "cry").await, bench.truth("cry"));
        let peer = bench.peer(0).await;
        assert_eq!(told(&bench, &peer).await, ["2 b/b.go", "2 x.go"]);
    }
}

/// The server would go on with the last text of it that was sent.
async fn a_document_that_cannot_be_sent_starts_the_server_again() {
    let bench = Bench::of(Kind::TypeScript, &project(Kind::TypeScript)).await;
    assert_eq!(bench.uses("a.ts", "cry").await, bench.truth("cry"));
    let cry = json!({"path": "a.ts", "line": 1, "symbol": "cry"});
    let large = vec![b'x'; (2 << 20) + 1];
    // With another file of the project there is one that loads it, and the server reads the file.
    let with = [
        &["a.ts:1", "b/b.ts:1", "b/c.ts:1"][..],
        &["a.ts:1", "b/c.ts:1"],
    ];
    let texts = [&b"use cry \xff\n"[..], &large];
    for ((starts, bytes), with) in (2..).zip(texts).zip(with) {
        std::fs::write(bench.root.join("b/b.ts"), bytes).unwrap();
        let answer = bench.ask("references", cry.clone()).await.unwrap();
        assert_eq!(places(&items(&answer)), ["a.ts:1"]);
        assert!(note(&answer).contains("left out b/b.ts"), "{answer}");
        assert_eq!(bench.starts().await, starts);
        bench.write("b/c.ts", "use cry\n");
        assert_eq!(bench.uses("a.ts", "cry").await, with);
        std::fs::remove_file(bench.root.join("b/c.ts")).unwrap();
        bench.write("b/b.ts", "use cry\n");
        assert_eq!(bench.uses("a.ts", "cry").await, bench.truth("cry"));
    }
}

/// It is still a part of its project.
async fn a_file_that_is_ignored_is_not_deleted() {
    let bench = Bench::of(Kind::Gopls, &project(Kind::Gopls)).await;
    let cry = json!({"path": "a.go", "line": 1, "symbol": "cry"});
    bench.ask("references", cry.clone()).await.unwrap();
    bench.write(".gitignore", "b\n");
    let answer = bench.ask("references", cry).await.unwrap();
    assert_eq!(items(&answer).len(), 2, "{answer}");
    let peer = bench.peer(0).await;
    assert_eq!(told(&bench, &peer).await, ["1 .gitignore"]);
}

async fn a_module_that_is_not_in_the_go_work_is_alone() {
    let behaviour = Behaviour {
        kind: Kind::Gopls,
        asks: true,
        ..Behaviour::default()
    };
    let files = [
        ("go.work", "use ./a\n"),
        ("a/go.mod", "module a\n"),
        ("a/a.go", "def cry\n"),
        ("x/go.mod", "module x\n"),
    ];
    let bench = Bench::new(behaviour, json!({}), &files).await;
    let cry = json!({"path": "a/a.go", "line": 1, "symbol": "cry"});
    bench.ask("references", cry).await.unwrap();
    let peer = bench.peer(0).await;
    let answer = |events: &[Value]| {
        let mut messages = events.iter().map(|event| &event["message"]);
        let answer = messages.find(|message| message["id"] == 8 && message["method"].is_null());
        answer.map(|answer| answer["result"].clone())
    };
    peer.until(|events| answer(events).is_some()).await;
    let settings = answer(&peer.events.borrow());
    let folders = &peer.params("initialize").await[0]["workspaceFolders"];
    let names = folders
        .as_array()
        .unwrap()
        .iter()
        .map(|folder| folder["name"].as_str());
    let names: Vec<_> = names.map(Option::unwrap).collect();
    assert_eq!(names, [".", "x"]);
    let alone = json!({"words": 3, "env": {"GOWORK": "off"}});
    assert_eq!(settings, Some(json!([{"words": 3}, alone])));
}

/// The status of the server is about the last project only.
async fn a_check_that_failed_for_one_project_is_not_complete() {
    let mut files = project(Kind::RustAnalyzer);
    files.push(("x/Cargo.toml", "[workspace]\n"));
    files.push(("x/src/lib.rs", "warn\n"));
    let bench = Bench::new(checking(), json!({}), &files).await;
    let asking = bench.asking("diagnostics", json!({}));
    let peer = bench.peer(0).await;
    peer.received(FLYCHECK, 1).await;
    peer.order("fail").await;
    let answer = asking.await.unwrap().unwrap();
    assert_eq!(places(&items(&answer)), ["x/src/lib.rs:1"]);
    assert!(
        note(&answer).contains("could not run (no lock)"),
        "{answer}"
    );
    let asking = bench.asking("diagnostics", json!({}));
    peer.received(FLYCHECK, 2).await;
    peer.order("check").await;
    assert_eq!(asking.await.unwrap().unwrap()["complete"], true);
}

async fn a_check_that_was_not_finished_is_started_again() {
    let options = json!({"idle_ms": 2_000});
    let bench = Bench::new(checking(), options, &project(Kind::RustAnalyzer)).await;
    let error = bench.ask("diagnostics", json!({})).await.unwrap_err();
    assert!(
        error.message.contains("did not finish its check"),
        "{error:?}"
    );
    let asking = bench.asking("diagnostics", json!({}));
    let peer = bench.peer(0).await;
    peer.received(FLYCHECK, 2).await;
    peer.order("check").await;
    assert_eq!(asking.await.unwrap().unwrap()["complete"], true);
}

// ----------------------------------------------------------------------------------------
// What an answer says beside its list

async fn files_with_the_name_and_no_use_of_it_are_named() {
    let files = [
        ("tsconfig.json", "{}"),
        ("a.ts", "def cry\n"),
        ("b.ts", "use cry\nuse cry\n"),
        ("comment.ts", "# cry\n"),
        ("other.ts", "# cry_out $cry crying\n"),
        ("App.vue", "<script>use cry</script>\n"),
        ("a.html", "<script>use cry</script>\n"),
        ("notes.txt", "cry\n"),
    ];
    let bench = Bench::of(Kind::TypeScript, &files).await;
    std::fs::write(bench.root.join("latin.ts"), b"# caf\xe9 cry\n").unwrap();
    std::fs::write(bench.root.join("large.ts"), "#".repeat((2 << 20) + 1)).unwrap();
    let answer = bench.ask("references", cry("a.ts")).await.unwrap();
    // The server has read the project, so the list is all it can find.
    assert_eq!(answer["complete"], true, "{answer:#}");
    assert_eq!(places(&items(&answer)), ["a.ts:1", "b.ts:1", "b.ts:2"]);
    let named = ["comment.ts", "large.ts", "latin.ts", "App.vue", "a.html"];
    assert_eq!(also_in(&answer), named);
    assert!(answer.get("also_in_count").is_none());
    let answer = bench.ask("definition", cry("a.ts")).await.unwrap();
    assert!(answer.get("also_in").is_none());

    // Every kind of server says it, with the files of its own language.
    let more = [
        ("text.ipynb", "cry"),
        ("text.pyx", "cry"),
        ("text.vue", "cry"),
    ];
    for kind in KINDS {
        let mut files = project(kind);
        let comment = declaring(kind).replace("a.", "comment.");
        let comment = comment.replace("lib.", "b/comment.");
        files.push((&comment, "# cry\nmod comment;\n"));
        files.extend(more);
        let bench = Bench::of(kind, &files).await;
        let answer = bench.ask("references", cry(declaring(kind))).await.unwrap();
        let mut named = vec![&comment[..]];
        match kind {
            Kind::Pyright => named.extend(["text.ipynb", "text.pyx"]),
            Kind::TypeScript => named.push("text.vue"),
            _ => {}
        }
        assert_eq!(also_in(&answer), named, "{kind:?}: {answer:#}");
        assert_eq!(answer["complete"], kind != Kind::Plain, "{answer:#}");
    }
}

async fn the_files_with_the_name_are_counted_when_they_are_many() {
    let mut files = project(Kind::Gopls);
    let paths: Vec<String> = (0..21).map(|number| format!("c/{number:02}.go")).collect();
    files.extend(paths.iter().map(|path| (&path[..], "# cry\n")));
    let bench = Bench::of(Kind::Gopls, &files).await;
    let answer = bench.ask("references", cry("a.go")).await.unwrap();
    assert_eq!(also_in(&answer), paths[..20]);
    assert_eq!(answer["also_in_count"], 21);
    bench.remove("c/20.go");
    let answer = bench.ask("references", cry("a.go")).await.unwrap();
    assert_eq!(also_in(&answer), paths[..20]);
    assert!(answer.get("also_in_count").is_none());
}

async fn python_files_that_the_configuration_leaves_out_are_told_one_by_one() {
    let mut files = vec![
        ("pyproject.toml", "only src"),
        ("src/a.py", "def cry\ndef moan\n"),
        ("src/b.py", "use cry\n"),
        ("src/empty.py", ""),
        ("tests/t.py", "use cry\ndef weep\n"),
    ];
    let bench = Bench::of(Kind::Pyright, &files).await;
    let args = cry("src/a.py");
    let answer = bench.ask("references", args.clone()).await.unwrap();
    let left_out = "toy left out tests/t.py: its configuration does not include it";
    assert!(note(&answer).contains(left_out), "{answer:#}");
    assert_eq!(places(&items(&answer)), ["src/a.py:1", "src/b.py:1"]);
    assert_eq!(also_in(&answer), ["tests/t.py"]);
    let answer = bench.ask("symbols", json!({"query": "weep"})).await;
    assert!(note(&answer.unwrap()).contains(left_out));
    let answer = bench.ask("references", cry("tests/t.py")).await.unwrap();
    assert!(note(&answer).contains(left_out), "{answer:#}");
    // It says nothing about files that do not have the name.
    let moan = json!({"path": "src/a.py", "line": 2, "symbol": "moan"});
    assert_eq!(bench.all("references", moan).await.len(), 1);
    bench.all("symbols", json!({"query": "moan"})).await;

    // An open file is part of every answer, and a changed one is open.
    bench.write("tests/t.py", "def weep\nuse cry\n");
    assert_eq!(bench.uses("src/a.py", "cry").await, bench.truth("cry"));
    let found = bench.all("symbols", json!({"query": "weep"})).await;
    assert_eq!(places(&found), ["tests/t.py:1"]);

    // A file that is gone is none that is left out.
    bench.remove("tests/t.py");
    bench.remove("src/b.py");
    assert_eq!(bench.uses("src/a.py", "cry").await, ["src/a.py:1"]);

    // The problems of every file are asked for while it is open, also when it is closed later.
    let many: Vec<String> = (0..110).map(|number| format!("many/{number}.py")).collect();
    files.extend(many.iter().map(|path| (&path[..], "warn\n")));
    let bench = Bench::of(Kind::Pyright, &files).await;
    let args = json!({"limit": 1000});
    assert_eq!(bench.all("diagnostics", args).await.len(), 110);
}

async fn a_change_in_every_project_is_in_the_next_answer() {
    // Two projects, and a file that is in neither.
    let files = [
        ("a/tsconfig.json", "{}"),
        ("a/a.ts", "def cry\n"),
        ("b/tsconfig.json", "{}"),
        ("b/a.ts", "nothing\n"),
        ("b/b.ts", "nothing\n"),
        ("t/t.ts", "nothing\n"),
    ];
    let bench = Bench::of(Kind::TypeScript, &files).await;
    assert_eq!(bench.uses("a/a.ts", "cry").await, ["a/a.ts:1"]);
    for path in ["b/b.ts", "b/a.ts", "t/t.ts"] {
        bench.write(path, "use cry\n");
        assert_eq!(bench.uses("a/a.ts", "cry").await, bench.truth("cry"));
    }
    // Nothing is asked again when nothing has changed.
    let peer = bench.peer(0).await;
    let count = async || {
        let commands = peer.params("workspace/executeCommand").await;
        let about = |params: &&Value| params["arguments"][0] == "projectInfo";
        commands.iter().filter(about).count()
    };
    let before = count().await;
    assert!(before > 0);
    assert_eq!(bench.uses("a/a.ts", "cry").await, bench.truth("cry"));
    assert_eq!(count().await, before);
    assert_eq!(bench.starts().await, 1);
}

async fn a_project_is_loaded_by_a_file_of_its_own() {
    // Each project leaves out the file that looks like the one to open, and too many are missing
    // then to open them all. The files outside of every project are few.
    let mut files = vec![
        ("tsconfig.json", "only lib"),
        ("a.ts", "nothing\n"),
        ("lib/a.ts", "def cry\n"),
        ("x/tsconfig.json", "only deep/lib"),
        ("x/a.ts", "use cry\n"),
        ("scripts/a.ts", "use cry\n"),
    ];
    let own: Vec<String> = (0..10).map(|number| format!("lib/m{number}.ts")).collect();
    let other: Vec<String> = (0..80).map(|n| format!("x/deep/lib/{n}.ts")).collect();
    files.extend(
        own.iter()
            .chain(&other)
            .map(|path| (&path[..], "use cry\n")),
    );
    let bench = Bench::of(Kind::TypeScript, &files).await;
    for change in [None, Some("lib/m1.ts"), Some("scripts/a.ts")] {
        if let Some(path) = change {
            bench.write(path, "use cry\nuse cry\n");
        }
        assert_eq!(bench.uses("lib/a.ts", "cry").await, bench.truth("cry"));
        let found = bench.all("symbols", json!({"query": "cry"})).await;
        assert_eq!(places(&found), ["lib/a.ts:1"]);
        bench.all("diagnostics", json!({})).await;
    }
    // They stay open, but not the whole project.
    let peer = bench.peer(0).await;
    let opened = peer.params("textDocument/didOpen").await.len();
    assert!(opened < 10, "{opened}");
}

async fn only_projects_that_a_server_is_told_of_are_counted() {
    for (kind, manifest) in [
        (Kind::RustAnalyzer, "Cargo.toml"),
        (Kind::TypeScript, "tsconfig.json"),
    ] {
        let extension = if kind == Kind::TypeScript { "ts" } else { "rs" };
        let mut files = Vec::new();
        for number in 0..51 {
            let text = if number == 0 {
                "def cry\n"
            } else {
                "use cry\n"
            };
            files.push((format!("p{number:02}/{manifest}"), ""));
            files.push((format!("p{number:02}/lib.{extension}"), text));
        }
        let files: Vec<(&str, &str)> = files
            .iter()
            .map(|(path, text)| (&path[..], *text))
            .collect();
        let bench = Bench::of(kind, &files).await;
        let args = cry(files[1].0);
        let answer = bench.ask("references", args).await.unwrap();
        if kind == Kind::TypeScript {
            assert_eq!(answer["complete"], true, "{answer:#}");
            assert_eq!(items(&answer).len(), 51);
        } else {
            let told = "toy was told of 50 projects only, and there are 51;";
            assert!(note(&answer).contains(told), "{answer:#}");
            assert_eq!(items(&answer).len(), 50);
        }
    }
}

async fn a_search_finds_what_only_an_outline_has() {
    let files = [
        ("Cargo.toml", ""),
        (
            "src/lib.rs",
            "def config\n  def timeout\ndef timeouts\nmod b;\n",
        ),
        ("src/b.rs", "use timeout\n"),
        ("src/not_built.rs", "def outer\n  def interval\n"),
    ];
    let bench = Bench::of(Kind::RustAnalyzer, &files).await;
    let found = bench.all("symbols", json!({"query": "Timeout"})).await;
    let field = json!({
        "name": "timeout", "kind": "function", "container": "config",
        "path": "src/lib.rs", "line": 2, "end_line": 2,
    });
    // What both have is listed once.
    assert_eq!(found[0], field);
    assert_eq!(places(&found), ["src/lib.rs:2", "src/lib.rs:3"]);
    let answer = bench.ask("symbols", json!({"query": "interval"})).await;
    let answer = answer.unwrap();
    assert!(note(&answer).contains("left out src/not_built.rs"));
    assert!(items(&answer).is_empty(), "{answer:#}");
}

async fn sources_that_no_server_reads_are_named_with_the_problems() {
    let mut files = project(Kind::TypeScript);
    files.push(("page.html", "use gone"));
    let bench = Bench::of(Kind::TypeScript, &files).await;
    bench.all("diagnostics", json!({})).await;
    let sources = [("App.vue", "use gone"), ("b/x.svelte", "use gone")];
    files.extend(sources);
    let bench = Bench::of(Kind::TypeScript, &files).await;
    let answer = bench.ask("diagnostics", json!({})).await.unwrap();
    let unread = "toy does not read 2 sources with code in its language, such as App.vue;";
    assert!(note(&answer).contains(unread), "{answer:#}");
    bench.all("diagnostics", json!({"path": "a.ts"})).await;
    // One that another server handles is not passed over.
    let behaviour = Behaviour {
        kind: Kind::TypeScript,
        diagnostics: "offer".to_owned(),
        ..Behaviour::default()
    };
    let options = json!({"beside": {"vue": "vue", "svelte": "svelte"}});
    let bench = Bench::new(behaviour, options, &files).await;
    let answer = bench.ask("diagnostics", json!({})).await.unwrap();
    assert!(!note(&answer).contains("does not read"), "{answer:#}");
}

async fn a_file_that_cannot_be_opened_could_not_be_checked() {
    let bench = Bench::of(Kind::Pyright, &project(Kind::Pyright)).await;
    std::fs::write(bench.root.join("latin.py"), b"# \xe9 cry\nuse gone\n").unwrap();
    let answer = bench.ask("diagnostics", json!({})).await.unwrap();
    let failed = "1 files could not be checked, such as latin.py: it is larger than 2 MiB or not";
    assert!(note(&answer).contains(failed), "{answer:#}");

    // One outside of every project is in no answer of a server that only opens it.
    let mut files = project(Kind::TypeScript);
    files.retain(|(path, _)| *path != "tsconfig.json");
    files.push(("also.ts", "def moan\n"));
    let bench = Bench::of(Kind::TypeScript, &files).await;
    std::fs::write(bench.root.join("latin.ts"), b"// \xe9 cry\n").unwrap();
    let answer = bench.ask("references", cry("a.ts")).await.unwrap();
    let left_out = "toy left out latin.ts: no project it has loaded includes it;";
    assert!(note(&answer).contains(left_out), "{answer:#}");
    let answer = bench.ask("diagnostics", json!({})).await.unwrap();
    assert!(note(&answer).contains(left_out), "{answer:#}");
    // Where it does not have the name, nothing is missing.
    assert_eq!(bench.uses("also.ts", "moan").await, ["also.ts:1"]);
}

async fn a_dollar_is_part_of_a_name_in_javascript() {
    for (kind, column) in [(Kind::TypeScript, 9), (Kind::Pyright, 4)] {
        let mut files = project(kind);
        let path = if kind == Kind::Pyright {
            "x.py"
        } else {
            "x.ts"
        };
        files.push((path, "use cry$ cry\n"));
        let bench = Bench::of(kind, &files).await;
        // Where the name is asked about shows in what the server is asked.
        bench.all("definition", cry(path)).await;
        let asked = bench.peer(0).await.params("textDocument/definition").await;
        assert_eq!(asked[0]["position"]["character"], column + 1, "{kind:?}");
    }
}

async fn a_policy_with_paths_does_not_open_answers_about_other_files() {
    let bench = Bench::of(Kind::Gopls, &project(Kind::Gopls)).await;
    let config = json!({
        "version": 1,
        "controller": {"kind": "builtin", "name": "steps"},
        "tools": ["code.definition", "code.references", "code.symbols", "code.diagnostics"],
        "grants": ["fs.read", "fs.write", "exec"],
        "policy": {
            "default": "deny",
            "rules": [{"tool": "code.*", "paths": ["b/**"], "decision": "allow"}],
        },
        "budget": {"max_steps": 20},
    });
    let actions = vec![
        ("code.definition", cry("b/b.go")),
        ("code.references", cry("b/b.go")),
        ("code.symbols", json!({"query": "cry"})),
        ("code.diagnostics", json!({})),
        ("code.symbols", json!({"path": "b/b.go"})),
        ("code.diagnostics", json!({"path": "b/b.go"})),
        ("code.symbols", json!({"path": "a.go"})),
    ];
    let results = run(&bench, config, actions).await;
    let denied = |result: &Value| result["error"]["code"] == "denied";
    let denied: Vec<bool> = results.iter().map(denied).collect();
    assert_eq!(
        denied,
        [true, true, true, true, false, false, true],
        "{results:#?}"
    );
    assert_eq!(results[4]["symbols"], json!([]));
    assert_eq!(results[5]["diagnostics"], json!([]));
}

async fn what_a_server_says_is_wrong_with_it_is_passed_on() {
    let behaviour = Behaviour {
        kind: Kind::RustAnalyzer,
        trouble: "no such\ncrate".to_owned(),
        ..Behaviour::default()
    };
    let bench = Bench::new(behaviour, json!({}), &project(Kind::RustAnalyzer)).await;
    let answer = bench.ask("references", cry("a/src/lib.rs")).await.unwrap();
    let trouble = "toy reports a problem (no such crate); use workspace.search";
    assert!(note(&answer).contains(trouble), "{answer:#}");
    assert_eq!(items(&answer).len(), 2);
    // It has no answer for an operator.
    let args = json!({"path": "a/src/lib.rs", "line": 1, "symbol": " "});
    let error = bench.ask("references", args).await.unwrap_err();
    let refused = "toy answered: nothing there. It reports a problem (no such crate)";
    assert_eq!(error.message, refused);
}

async fn a_project_that_is_too_large_is_named() {
    let behaviour = Behaviour {
        kind: Kind::TypeScript,
        disabled: true,
        ..Behaviour::default()
    };
    let mut files = project(Kind::TypeScript);
    files.retain(|(path, _)| *path != "tsconfig.json");
    let bench = Bench::new(behaviour, json!({}), &files).await;
    let answer = bench.ask("references", cry("a.ts")).await.unwrap();
    let large = "the project b is too large for the server to analyse; use workspace.search";
    assert!(note(&answer).contains(large), "{answer:#}");
}

async fn an_error_that_two_sources_find_is_listed_once() {
    let behaviour = Behaviour {
        kind: Kind::RustAnalyzer,
        repeats: true,
        ..Behaviour::default()
    };
    let bench = Bench::new(behaviour, json!({}), &project(Kind::RustAnalyzer)).await;
    bench.write("a/src/b.rs", "use cry\nuse gone\nuse away\n");
    let args = json!({"path": "a/src/b.rs"});
    let answer = bench.ask("diagnostics", args).await.unwrap();
    let found = items(&answer);
    let messages: Vec<&str> = found
        .iter()
        .map(|item| item["message"].as_str().unwrap())
        .collect();
    // In the words of the compiler.
    assert_eq!(messages, ["gone is not declared", "away is not declared"]);
}

async fn servers_that_were_asked_about_different_files_are_noticed() {
    let behaviour = Behaviour {
        hold: true,
        ready: "status".to_owned(),
        ..Behaviour::default()
    };
    let mut files = project(Kind::Plain);
    files.push(("c.also", "def crying\n"));
    let options = json!({"beside": {"also": "also"}});
    let bench = Bench::new(behaviour, options, &files).await;
    let asking = bench.asking("symbols", json!({"query": "cry"}));
    let (first, second) = (bench.peer(0).await, bench.peer(1).await);
    for peer in [&first, &second] {
        peer.received("initialized", 1).await;
    }
    first.order("index").await;
    first.received("workspace/symbol", 1).await;
    bench.write("b.toy", "nothing\n");
    second.order("index").await;
    let answer = asking.await.unwrap().unwrap();
    let changed = "the files changed while the servers were asked; ask again";
    assert!(note(&answer).contains(changed), "{answer:#}");
    let again = bench.ask("symbols", json!({"query": "cry"})).await.unwrap();
    assert!(!note(&again).contains(changed), "{again:#}");
}

// ----------------------------------------------------------------------------------------
// Servers without a preset

async fn an_edit_is_sent_as_the_server_takes_it() {
    // The last line holds a mention, so that nothing of it can be left without a sign.
    let texts = [
        "use cry\nnothing\n",
        "nothing\r\nuse cry\r\nuse cry",
        "nothing\n😀 use cry\n😀é use cry",
        "",
        "nothing\rnothing\nuse cry",
        "nothing\n\nuse cry",
    ];
    let object = |change: u64| json!({"openClose": true, "change": change});
    for (sync, utf8) in [
        (json!(2), false),
        (object(2), true),
        (json!(1), false),
        (json!(0), false),
        (json!({"openClose": true}), false),
    ] {
        let behaviour = Behaviour {
            sync: sync.clone(),
            utf8,
            ..Behaviour::default()
        };
        let bench = Bench::new(behaviour, json!({}), &project(Kind::Plain)).await;
        // It has read the first text when the others come.
        agree(&bench, Kind::Plain, "a.toy", "cry", "at the start").await;
        for text in texts {
            bench.write("b.toy", text);
            let step = format!("{sync}, {text:?}");
            agree(&bench, Kind::Plain, "a.toy", "cry", &step).await;
            // From the first text on the document is open.
            let outline = bench.ask("symbols", json!({"path": "b.toy"})).await;
            assert_eq!(outline.unwrap()["symbols"], json!([]));
        }
        let peer = bench.peer(0).await;
        let changes = peer.params("textDocument/didChange").await.len();
        let opened = peer.params("textDocument/didOpen").await.len();
        assert_eq!(bench.starts().await, 1);
        // Where the fifth text ends depends on what the server takes for a line, so the document is
        // opened again instead of edited.
        match sync.as_u64().or(sync["change"].as_u64()) {
            Some(1) => assert_eq!((opened, changes), (2, 5), "{sync}"),
            Some(2) => assert_eq!((opened, changes), (3, 4), "{sync}"),
            _ => assert_eq!((opened, changes), (7, 0), "{sync}"),
        }
    }
}

async fn a_server_catches_up_before_it_is_asked() {
    let behaviour = Behaviour {
        behind: true,
        ..Behaviour::default()
    };
    let bench = Bench::new(behaviour, json!({}), &project(Kind::Plain)).await;
    agree(&bench, Kind::Plain, "a.toy", "cry", "at the start").await;
    for word in ["wail", "sob"] {
        bench.write("b.toy", &format!("def {word}\nuse cry\n"));
        let answer = bench.ask("symbols", json!({"path": "b.toy"})).await;
        let answer = answer.unwrap();
        assert_eq!(items(&answer)[0]["name"], word, "{answer}");
    }
    bench.write("b.toy", "nothing\nuse cry\n");
    agree(&bench, Kind::Plain, "a.toy", "cry", "a change").await;
}

async fn a_save_is_told_to_a_server_that_wants_to_know() {
    let saves = |save: Value| Behaviour {
        sync: json!({"openClose": true, "change": 2, "save": save}),
        diagnostics: "save".to_owned(),
        ..Behaviour::default()
    };
    let told = |peer: Arc<Peer>| async move {
        let saved = peer.params("textDocument/didSave").await;
        let name = |uri: &Value| uri.as_str().unwrap().rsplit('/').next().unwrap().to_owned();
        let one = |saved: Value| (name(&saved["textDocument"]["uri"]), saved["text"].clone());
        saved.into_iter().map(one).collect::<Vec<_>>()
    };
    let bench = Bench::new(saves(json!(true)), json!({}), &project(Kind::Plain)).await;
    let problems = async |path: &str| {
        let answer = bench.ask("diagnostics", json!({"path": path})).await;
        let answer = answer.unwrap();
        (places(&items(&answer)), note(&answer).to_owned())
    };
    assert!(problems("b.toy").await.0.is_empty());
    assert_eq!(told(bench.peer(0).await).await, []);
    // A change of one file breaks another one, and is taken back.
    bench.write("a.toy", "def wail\n");
    assert_eq!(problems("b.toy").await.0, ["b.toy:1"]);
    bench.write("a.toy", "def cry\n");
    let (listed, said) = problems("b.toy").await;
    assert!(
        listed.is_empty() && !said.contains("since the last change"),
        "{said}"
    );
    let saved = told(bench.peer(0).await).await;
    assert_eq!(
        saved,
        [
            ("a.toy".to_owned(), Value::Null),
            ("a.toy".to_owned(), Value::Null)
        ]
    );
    // Nothing that is open has changed.
    bench.remove("a.toy");
    assert_eq!(problems("b.toy").await.0, ["b.toy:1"]);
    assert_eq!(told(bench.peer(0).await).await[2].0, "b.toy");

    let text = json!({"includeText": true});
    let bench = Bench::new(saves(text), json!({}), &project(Kind::Plain)).await;
    bench.write("b.toy", "warn\n");
    bench
        .ask("symbols", json!({"path": "b.toy"}))
        .await
        .unwrap();
    bench.write("b.toy", "warn\nwarn\n");
    bench
        .ask("symbols", json!({"path": "b.toy"}))
        .await
        .unwrap();
    let saved = told(bench.peer(0).await).await;
    assert_eq!(
        saved.last().unwrap(),
        &("b.toy".to_owned(), json!("warn\nwarn\n"))
    );

    // One that does not want to know is not told, and says nothing of the other file.
    let bench = Bench::new(saves(json!(false)), json!({}), &project(Kind::Plain)).await;
    let args = json!({"path": "b.toy"});
    bench.ask("diagnostics", args.clone()).await.unwrap();
    bench.write("a.toy", "def wail\n");
    let answer = bench.ask("diagnostics", args).await.unwrap();
    let said = "toy has said nothing since the last change about b.toy, so what is listed may be \
                older; only a check shows all errors";
    assert_eq!(note(&answer), said);
    assert_eq!(told(bench.peer(0).await).await, []);
}

async fn a_server_that_reads_nothing_before_a_file_is_open_gets_one() {
    let lazy = |hold: bool| Behaviour {
        ready: "progress".to_owned(),
        lazy: true,
        hold,
        ..Behaviour::default()
    };
    let bench = Bench::new(lazy(false), json!({}), &project(Kind::Plain)).await;
    let answer = bench.ask("symbols", json!({"query": "cry"})).await.unwrap();
    assert_eq!(places(&items(&answer)), ["a.toy:1"]);
    assert_eq!(
        bench
            .peer(0)
            .await
            .params("textDocument/didOpen")
            .await
            .len(),
        1
    );

    // It is not asked about a file it was just given either.
    let bench = Bench::new(lazy(true), json!({}), &project(Kind::Plain)).await;
    let args = json!({"path": "a.toy", "line": 1, "symbol": "cry"});
    let asking = bench.asking("references", args);
    let peer = bench.peer(0).await;
    peer.received("textDocument/didOpen", 1).await;
    // Longer than it must be silent.
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(peer.params("textDocument/references").await.is_empty());
    peer.order("index").await;
    let answer = asking.await.unwrap().unwrap();
    assert_eq!(places(&items(&answer)), ["a.toy:1", "b.toy:1"]);
}

async fn settings_are_sent_and_not_only_answered() {
    const TOLD: &str = "workspace/didChangeConfiguration";
    for settings in [json!({"toy": {"calm": true}}), Value::Null] {
        let behaviour = Behaviour {
            diagnostics: "offer".to_owned(),
            ..Behaviour::default()
        };
        let files = [("a.toy", "warn\n")];
        let members = json!({"settings": settings.clone()});
        let bench = Bench::with(behaviour, json!({}), &files, members).await;
        let answer = bench.ask("diagnostics", json!({})).await.unwrap();
        let told = bench.peer(0).await.params(TOLD).await;
        if settings.is_null() {
            assert_eq!((items(&answer).len(), told.len()), (1, 0));
        } else {
            assert!(items(&answer).is_empty(), "{answer}");
            assert_eq!(told, [json!({ "settings": settings })]);
        }
    }

    // The servers of the presets ask, and some would lose their options.
    let behaviour = Behaviour {
        kind: Kind::Gopls,
        ..Behaviour::default()
    };
    let settings = json!({"gopls": {"a": 1}});
    let members = json!({"settings": settings});
    let bench = Bench::with(behaviour, json!({}), &project(Kind::Gopls), members).await;
    let args = json!({"path": "a.go"});
    bench.ask("symbols", args).await.unwrap();
    let told = bench.peer(0).await.params(TOLD).await;
    assert_eq!(told, Vec::<Value>::new());
}

async fn files_a_server_is_silent_about_are_waited_for_together() {
    let behaviour = Behaviour {
        diagnostics: "silent".to_owned(),
        ..Behaviour::default()
    };
    let mut files = project(Kind::Plain);
    let names: Vec<String> = (0..80).map(|number| format!("c/{number}.toy")).collect();
    files.extend(names.iter().map(|name| (name.as_str(), "nothing\n")));
    // Each group of files is waited for 5 s, which is too long when it has only ten.
    let bench = Bench::new(behaviour, json!({"wait_ms": 30_000}), &files).await;
    let answer = bench.ask("diagnostics", json!({})).await.unwrap();
    assert!(
        note(&answer).starts_with("toy has said nothing about 82 files, such as a.toy, so"),
        "{answer}"
    );

    // What is silent is said.
    let bench = Bench::new(
        Behaviour {
            diagnostics: "silent".to_owned(),
            ..Behaviour::default()
        },
        json!({}),
        &[("a.toy", "nothing\n"), ("b.toy", "use gone\n")],
    )
    .await;
    let answer = bench.ask("diagnostics", json!({})).await.unwrap();
    assert_eq!(places(&items(&answer)), ["b.toy:1"]);
    assert!(
        note(&answer).starts_with("toy has said nothing about a.toy, so"),
        "{answer}"
    );
    // It has answered, as far as it ever does: a change is told once.
    bench.write("b.toy", "use gone\nuse gone\n");
    for _ in 0..2 {
        let args = json!({"path": "b.toy"});
        let answer = bench.ask("diagnostics", args).await.unwrap();
        assert_eq!(items(&answer).len(), 2);
    }
    let told = bench.peer(0).await.params("textDocument/didChange").await;
    assert_eq!(told.len(), 1);
}

async fn what_a_server_cannot_do_is_said() {
    let place = json!({"path": "b.toy", "line": 1, "symbol": "cry"});
    let questions = [
        (
            "definition",
            "textDocument/definition",
            place.clone(),
            "find definitions",
        ),
        (
            "references",
            "textDocument/references",
            place,
            "find references",
        ),
        (
            "symbols",
            "textDocument/documentSymbol",
            json!({"path": "a.toy"}),
            "list the symbols of a file",
        ),
        (
            "symbols",
            "workspace/symbol",
            json!({"query": "cry"}),
            "find symbols by name",
        ),
    ];
    let methods = || questions.iter().map(|(_, method, ..)| (*method).to_owned());
    for claims in [false, true] {
        let behaviour = Behaviour {
            lacks: methods().collect(),
            claims,
            ..Behaviour::default()
        };
        let bench = Bench::new(behaviour, json!({}), &project(Kind::Plain)).await;
        for (tool, method, args, what) in &questions {
            let answer = bench.ask(tool, args.clone()).await.unwrap();
            assert!(items(&answer).is_empty());
            let said = format!("toy cannot {what}; use workspace.search");
            assert_eq!(note(&answer), said);
            let asked = bench.peer(0).await.params(method).await.len();
            assert_eq!(asked, usize::from(claims), "{method}");
        }
    }
    let behaviour = Behaviour {
        registers: methods().collect(),
        ..Behaviour::default()
    };
    let bench = Bench::new(behaviour, json!({}), &project(Kind::Plain)).await;
    for (tool, _, args, _) in &questions {
        let answer = bench.ask(tool, args.clone()).await.unwrap();
        assert!(!items(&answer).is_empty(), "{answer}");
    }
}

async fn what_is_no_longer_there_is_not_listed() {
    let behaviour = Behaviour {
        stale: true,
        ..Behaviour::default()
    };
    let mut files = project(Kind::Plain);
    files.extend([
        ("gone.toy", "use cry\ndef past\n"),
        (".gitignore", "out/\n"),
    ]);
    files.push(("out/made.toy", "use cry\n"));
    let bench = Bench::new(behaviour, json!({}), &files).await;
    let args = json!({"path": "a.toy", "line": 1, "symbol": "cry"});
    let answer = bench.ask("references", args.clone()).await.unwrap();
    assert_eq!(items(&answer).len(), 4, "{answer}");
    bench.remove("gone.toy");
    bench.write("b.toy", "use cry\ndef other\n");
    let answer = bench.ask("references", args).await.unwrap();
    let left = items(&answer);
    assert_eq!(places(&left[..2]), ["a.toy:1", "b.toy:1"]);
    // An ignored file is there, but not content of the workspace.
    let made = left[2]["external"].as_str().unwrap().replace('\\', "/");
    assert!(
        left.len() == 3 && made.ends_with("/out/made.toy"),
        "{answer}"
    );
    let named = async |query: &str| {
        let answer = bench.ask("symbols", json!({"query": query})).await;
        places(&items(&answer.unwrap()))
    };
    assert!(named("past").await.is_empty());
    assert_eq!(named("cry").await, ["a.toy:1"]);
    bench.write("a.toy", "nothing\ndef wail\n");
    assert!(named("cry").await.is_empty());
}

async fn a_note_ends_with_what_helps() {
    let again = "ask again in a moment, or use workspace.search";
    let check = "only a check shows all errors";
    let place = json!({"path": "b.toy", "line": 1, "symbol": "cry"});
    let sign = "toy gives no sign that it has read the whole project";
    let behaviour = Behaviour {
        diagnostics: "offer".to_owned(),
        ..Behaviour::default()
    };
    let bench = Bench::new(behaviour, json!({}), &project(Kind::Plain)).await;
    for (tool, args, end) in [
        ("definition", place.clone(), Some(again)),
        ("references", place, Some(again)),
        ("symbols", json!({"query": "cry"}), Some(again)),
        ("symbols", json!({"path": "a.toy"}), None),
        ("diagnostics", json!({"path": "a.toy"}), Some(check)),
        ("diagnostics", json!({}), Some(check)),
    ] {
        let answer = bench.ask(tool, args).await.unwrap();
        let end = end.map(|end| format!("; {end}")).unwrap_or_default();
        assert_eq!(note(&answer), format!("{sign}{end}"), "{tool}");
    }

    // The servers with a preset say other things, which end the same way.
    let mut files = project(Kind::RustAnalyzer);
    files.push(("a/src/c.rs", "use cry\n"));
    let bench = Bench::of(Kind::RustAnalyzer, &files).await;
    let answer = bench.ask("diagnostics", json!({})).await.unwrap();
    assert!(note(&answer).ends_with(&format!("; {check}")), "{answer}");
    let answer = bench.ask("symbols", json!({"query": "cry"})).await.unwrap();
    assert!(
        note(&answer).ends_with("; use workspace.search for a full answer"),
        "{answer}"
    );
    let behaviour = Behaviour {
        kind: Kind::RustAnalyzer,
        hold: true,
        ..Behaviour::default()
    };
    let bench = Bench::new(behaviour, json!({"wait_ms": 300}), &files).await;
    let path = json!({"path": "a/src/lib.rs"});
    for (tool, args, end) in [
        (
            "symbols",
            json!({"query": "cry"}),
            "use workspace.search now, or ask again later",
        ),
        ("symbols", path.clone(), "ask again later"),
        ("diagnostics", path, "ask again later"),
    ] {
        let answer = bench.ask(tool, args).await.unwrap();
        let expected = format!("toy is still loading the project; {end}");
        assert_eq!(note(&answer), expected, "{tool}");
    }
}

// ----------------------------------------------------------------------------------------
// What a server is told, and which files count

/// Every changed file is opened, and more than may stay open.
async fn a_file_that_is_asked_about_stays_open() {
    let bench = Bench::of(Kind::Pyright, &project(Kind::Pyright)).await;
    write_old(&bench.root.join("x.py"), "warn\n");
    let args = json!({"path": "x.py"});
    for round in 0..3 {
        let found = bench.all("diagnostics", args.clone()).await;
        assert_eq!(places(&found), ["x.py:1"], "round {round}");
        for number in 0..101 {
            bench.write(&format!("many/{number}.py"), &format!("# {round}\n"));
        }
    }
    assert_eq!(bench.starts().await, 1);
}

/// Only what `go mod vendor` made is not: it is beside a `go.mod` and has a list of the modules.
async fn a_directory_named_vendor_may_be_the_projects() {
    let paths = ["b/vendor/v.go", "internal/vendor/v.go", "vendor/v.go"];
    let mut files = project(Kind::Gopls);
    files.extend(paths.map(|path| (path, "def order\nuse cry\nuse nothing\n")));
    files.push(("b/vendor/modules.txt", ""));
    let bench = Bench::of(Kind::Gopls, &files).await;
    let left_out = "toy left out 3 files, such as b/vendor/v.go:";
    let answer = bench.ask("references", cry("a.go")).await.unwrap();
    assert!(note(&answer).contains(left_out), "{answer:#}");
    assert_eq!(also_in(&answer), paths);
    let answer = bench.ask("symbols", json!({"query": "order"})).await;
    assert!(note(&answer.unwrap()).contains(left_out));
    // Their errors are there, since they are asked for file by file.
    let answer = bench.ask("diagnostics", json!({})).await.unwrap();
    assert_eq!(
        places(&items(&answer)),
        paths.map(|path| format!("{path}:3"))
    );
}

async fn what_no_go_build_takes_is_not_checked_with_the_rest() {
    let paths = ["b/testdata/x/x.go", "_old/x.go", ".made/x.go", "b/_x.go"];
    let mut files = project(Kind::Gopls);
    files.extend(paths.map(|path| (path, "use nothing\n")));
    files.push(("b/_test/y.go", "//go:build other\n"));
    files.push(("test_data/x.go", "use nothing\n"));
    let bench = Bench::of(Kind::Gopls, &files).await;
    let found = bench.all("diagnostics", json!({})).await;
    assert_eq!(places(&found), ["test_data/x.go:1"]);
    for path in paths {
        let found = bench.all("diagnostics", json!({"path": path})).await;
        assert_eq!(places(&found), [format!("{path}:1")]);
    }
}

/// The server reads another text than the one that was looked at, and that comes back.
async fn a_file_that_changed_while_it_was_read_is_told_again() {
    let bench = Bench::of(Kind::Gopls, &project(Kind::Gopls)).await;
    agree(&bench, Kind::Gopls, "a.go", "cry", "at the start").await;
    let peer = bench.peer(0).await;
    peer.order("pause").await;
    peer.happened("paused").await;
    let text = "\nuse cry\nuse cry\n";
    bench.write("b/b.go", text);
    let asking = bench.asking("references", cry("a.go"));
    peer.happened("taken").await;
    bench.write("b/b.go", "nothing\n");
    peer.order("go").await;
    let answer = asking.await.unwrap().unwrap();
    assert_eq!(
        places(&items(&answer)),
        ["a.go:1"],
        "it read the other text"
    );
    bench.write("b/b.go", text);
    agree(&bench, Kind::Gopls, "a.go", "cry", "the text is back").await;

    // So may what it found in all files be about another text.
    bench.all("diagnostics", json!({})).await;
    let asked = peer.params("textDocument/diagnostic").await.len();
    bench.write("b/b.go", text);
    bench.all("diagnostics", json!({})).await;
    let again = peer.params("textDocument/diagnostic").await.len();
    assert!(again > asked, "{again}");
}

/// All that are open are in one project then, so an open one says nothing of those beside it.
async fn many_files_without_a_project_are_left_out_at_once() {
    let tests: Vec<String> = (0..120).map(|number| format!("test/{number}.ts")).collect();
    let mut files = vec![("lib/a.ts", "def cry\n")];
    files.extend(tests.iter().map(|path| (&path[..], "use cry\n")));
    let bench = Bench::of(Kind::TypeScript, &files).await;
    for text in [None, None, Some("use cry\nuse cry\n")] {
        if let Some(text) = text {
            bench.write("test/7.ts", text);
        }
        let answer = bench.ask("references", cry("lib/a.ts")).await.unwrap();
        let said = note(&answer);
        assert!(said.contains("no project it has loaded"), "{said}");
    }
    let opened = bench.peer(0).await.params("textDocument/didOpen").await;
    assert!(opened.len() < 5, "{}", opened.len());
}

/// Of a file in no project the server has only what is open.
async fn a_file_that_was_closed_is_not_forgotten() {
    let tests: Vec<String> = (0..75).map(|number| format!("test/{number}.ts")).collect();
    let others: Vec<String> = (0..100).map(|number| format!("lib/{number}.ts")).collect();
    let mut files = vec![("tsconfig.json", "only lib"), ("lib/a.ts", "def cry\n")];
    let empty = tests.iter().chain(&others);
    files.extend(empty.map(|path| (&path[..], "nothing\n")));
    let bench = Bench::of(Kind::TypeScript, &files).await;
    let answer = bench.ask("references", cry("lib/a.ts")).await.unwrap();
    assert_eq!(places(&items(&answer)), ["lib/a.ts:1"]);
    for path in &tests {
        bench.write(path, "use cry\n");
    }
    assert_eq!(bench.uses("lib/a.ts", "cry").await, bench.truth("cry"));
    for path in &others {
        bench.all("symbols", json!({"path": path})).await;
    }
    let answer = bench.ask("references", cry("lib/a.ts")).await.unwrap();
    assert!(places(&items(&answer)).len() < 76);
    assert!(
        note(&answer).contains("no project it has loaded"),
        "{answer:#}"
    );
}

// ----------------------------------------------------------------------------------------
// What a server is asked once more

/// For a server of each kind that says so: a file, and a text of it that needs `gone`.
const NEEDING: [(Kind, &str, &str); 2] = [
    (Kind::Gopls, "b/b.go", "use cry\nuse gone\n"),
    (Kind::RustAnalyzer, "a/Cargo.toml", "gone = \"1\"\n"),
];

/// Whatever was asked since it was seen to be missing.
async fn what_comes_is_in_the_next_answer() {
    for (kind, path, text) in NEEDING {
        for question in ["references", "definition", "diagnostics"] {
            let mut files = project(kind);
            files.push((".gitignore", "cache/\n"));
            let bench = Bench::of(kind, &files).await;
            assert!(bench.all("diagnostics", json!({})).await.is_empty());
            bench.write(path, text);
            let file = declaring(kind);
            let answer = bench.ask("references", cry(file)).await.unwrap();
            assert!(note(&answer).contains("gone"), "{answer:#}");
            for (tool, args) in [
                ("diagnostics", json!({})),
                ("symbols", json!({"path": file})),
                ("definition", cry(file)),
            ] {
                bench.ask(tool, args).await.unwrap();
            }
            bench.write("cache/gone.go", "def gone\n");
            match question {
                "references" => assert_eq!(bench.uses(file, "cry").await, bench.truth("cry")),
                "definition" => assert_eq!(bench.all(question, cry(file)).await.len(), 1),
                _ => assert!(bench.all(question, json!({})).await.is_empty(), "{kind:?}"),
            }
            assert_eq!(bench.starts().await, 1);
        }
    }
}

async fn a_finished_check_is_handed_out_while_something_is_missing() {
    let behaviour = Behaviour {
        trouble: "a build script failed".to_owned(),
        ..checking()
    };
    let options = json!({"wait_ms": 2_000});
    let bench = Bench::new(behaviour, options, &project(Kind::RustAnalyzer)).await;
    write_old(&bench.root.join("a/src/b.rs"), "warn\n");
    let peer = async |count| {
        let peer = bench.peer(0).await;
        peer.received(FLYCHECK, count).await;
        peer
    };
    for count in 1..3 {
        let answer = bench.ask("diagnostics", json!({})).await.unwrap();
        assert!(note(&answer).contains("still checking"), "{answer}");
        peer(count).await.order("check").await;
        // Also when another question comes first.
        bench.ask("definition", cry("a/src/lib.rs")).await.unwrap();
        let answer = bench.ask("diagnostics", json!({})).await.unwrap();
        assert!(note(&answer).contains("a build script failed"), "{answer}");
        assert_eq!(places(&items(&answer)), ["a/src/b.rs:1"]);
        // It is one of a state in which something was missing, so the next is another one.
        assert_eq!(peer(count).await.params(FLYCHECK).await.len(), count);
    }
}

/// What depends on it has no types, so uses are left out in other files, too.
async fn what_a_go_server_cannot_import_is_said_with_the_uses() {
    let bench = Bench::of(Kind::Gopls, &project(Kind::Gopls)).await;
    bench.write("b/b.go", "use cry\nuse gone\n");
    let answer = bench.ask("references", cry("a.go")).await.unwrap();
    let said = "toy reports a problem (gone is not declared); use workspace.search for a full \
                answer";
    assert_eq!(note(&answer), said);
    assert_eq!(places(&items(&answer)), ["a.go:1", "b/b.go:1"]);
    let answer = bench.ask("diagnostics", json!({})).await.unwrap();
    assert!(note(&answer).starts_with("toy reports a problem (gone is not declared)"));
    assert_eq!(places(&items(&answer)), ["b/b.go:2"]);
    // A search by name finds what is declared all the same.
    let named = bench.all("symbols", json!({"query": "cry"})).await;
    assert_eq!(places(&named), ["a.go:1"]);
}

/// As with a build script that works for a long time before it fails.
async fn a_server_that_loads_slowly_is_seldom_made_to() {
    let reload = "rust-analyzer/reloadWorkspace";
    let behaviour = Behaviour {
        kind: Kind::RustAnalyzer,
        trouble: "a build script failed".to_owned(),
        holds: vec![reload.to_owned()],
        ..Behaviour::default()
    };
    let bench = Bench::new(behaviour, json!({}), &project(Kind::RustAnalyzer)).await;
    let ask = async || {
        let answer = bench.ask("references", cry("a/src/lib.rs")).await.unwrap();
        assert!(note(&answer).contains("a build script failed"), "{answer}");
    };
    // It has just loaded.
    ask().await;
    let peer = bench.peer(0).await;
    assert!(peer.params(reload).await.is_empty());
    let slow = async {
        peer.received(reload, 1).await;
        tokio::time::sleep(Duration::from_millis(2_100)).await;
        peer.order("answer").await;
    };
    tokio::join!(ask(), slow);
    for _ in 0..3 {
        ask().await;
    }
    assert_eq!(peer.params(reload).await.len(), 1);
}

async fn a_note_that_ended_a_check_is_not_kept() {
    let behaviour = Behaviour {
        kind: Kind::Gopls,
        holds: vec!["textDocument/diagnostic".to_owned()],
        ..Behaviour::default()
    };
    // As long as a check may go on.
    let options = json!({"idle_ms": 2_000});
    let bench = Bench::new(behaviour, options, &project(Kind::Gopls)).await;
    let answer = bench.ask("diagnostics", json!({})).await.unwrap();
    assert!(note(&answer).contains("did not answer in time"), "{answer}");
    bench.peer(0).await.order("answer").await;
    assert!(bench.all("diagnostics", json!({})).await.is_empty());
    assert_eq!(bench.starts().await, 1);
}

// ----------------------------------------------------------------------------------------
// What is waited for, and what the check with cargo decides

async fn a_server_that_takes_long_to_end_is_not_called_busy() {
    let behaviour = Behaviour {
        kind: Kind::Pyright,
        stays: true,
        ..Behaviour::default()
    };
    let options = json!({"stop_ms": 60_000, "wait_ms": 3_000});
    let bench = Bench::new(behaviour, options, &project(Kind::Pyright)).await;
    // It may take longer than that to start.
    while bench.ask("definition", cry("a.py")).await.unwrap()["complete"] == false {}
    bench.write("pyproject.toml", "");
    let answer = bench.ask("definition", cry("a.py")).await.unwrap();
    let said = "toy is started again; use workspace.search now, or ask again later";
    assert_eq!(note(&answer), said);
}

async fn a_server_that_closes_its_input_is_started_again() {
    #[cfg(unix)]
    {
        let mut bench = Bench::of(Kind::Plain, &project(Kind::Plain)).await;
        // It has the first line of the first message, and answers that.
        let answer = r#"{"jsonrpc": "2.0", "id": 1, "result": {"capabilities": {}}}"#;
        let length = answer.len();
        let script = format!(
            "read line; exec 0</dev/null; printf 'Content-Length: {length}\\r\\n\\r\\n{answer}'; \
             exec sleep 60"
        );
        let toy = json!({"command": ["sh", "-c", script], "files": {"toy": "toy"}});
        let options = serde_json::from_value(json!({"stop_ms": 300, "servers": {"toy": toy}}));
        let options = options.unwrap();
        // The launcher of the others would keep the pipe open.
        bench.servers = LanguageServers::new(options, Arc::new(Executor::new())).unwrap();
        for _ in 0..2 {
            let error = bench.ask("definition", cry("a.toy")).await.unwrap_err();
            assert_eq!(reason(&error), "server_exited", "{error:?}");
        }
        bench.servers.stop().await;
    }
}

async fn a_file_a_server_is_silent_about_is_waited_for_as_long_as_others() {
    let behaviour = Behaviour {
        diagnostics: "silent".to_owned(),
        ..Behaviour::default()
    };
    let files = [("a.toy", "use lost\n"), ("b.toy", "nothing\n")];
    let bench = Bench::new(behaviour, json!({"wait_ms": 5_000}), &files).await;
    let mut asking = bench.asking("diagnostics", json!({"path": "b.toy"}));
    let peer = bench.peer(0).await;
    // It is busy with another file until the call, which has 60 s, is over.
    let mut pushes = 0;
    let answer = loop {
        tokio::select! {
            answer = &mut asking => break answer.unwrap().unwrap(),
            () = tokio::time::sleep(Duration::from_secs(1)) => peer.order("push").await,
        }
        pushes += 1;
    };
    let said = "toy has said nothing about b.toy, so";
    assert!(note(&answer).starts_with(said), "{answer}");
    assert!(pushes < 30, "{pushes}");
}

async fn what_only_seems_wrong_is_no_error_when_cargo_finds_none() {
    let bench = Bench::of(Kind::RustAnalyzer, &project(Kind::RustAnalyzer)).await;
    bench.write("a/src/b.rs", "seems\nlooks\nwarn\n");
    let args = json!({"path": "a/src/b.rs"});
    let answer = bench.ask("diagnostics", args.clone()).await.unwrap();
    assert_eq!(places(&items(&answer)), ["a/src/b.rs:2", "a/src/b.rs:3"]);
    let said =
        "cargo finds no error, but the server does in line 1 (seems wrong): it is wrong, or \
                cargo does not build this file; only a check shows all errors";
    assert_eq!(note(&answer), said);
    // An error may have many lines.
    bench.write("a/src/b.rs", "lacks\n");
    let answer = bench.ask("diagnostics", args.clone()).await.unwrap();
    let start = "cargo finds no error, but the server does in line 1 (lacks: - field - field";
    assert!(note(&answer).starts_with(start), "{answer}");
    assert!(note(&answer).ends_with("does not build this file; only a check shows all errors"));
    // Cargo may not have come to this file.
    bench.write("a/src/b.rs", "seems\nlooks\nwarn\n");
    bench.write("a/src/lib.rs", "def cry\nmod b;\nuse lost\n");
    let answer = bench.ask("diagnostics", args).await.unwrap();
    note(&answer);
    assert_eq!(items(&answer).len(), 3, "{answer}");
}

async fn the_first_error_of_cargo_is_named_wherever_it_is() {
    let mut files = project(Kind::RustAnalyzer);
    files.extend([(".gitignore", "made.rs\n"), ("a/src/made.rs", "use lost\n")]);
    let bench = Bench::of(Kind::RustAnalyzer, &files).await;
    bench.write("a/src/lib.rs", "def cry\nmod b;\nmod made;\n");
    for args in [json!({}), json!({"path": "a/src/b.rs"})] {
        let answer = bench.ask("diagnostics", args).await.unwrap();
        assert!(items(&answer).is_empty(), "{answer}");
        let said = "/a/src/made.rs: lost is not declared); correct them and ask again";
        assert!(note(&answer).ends_with(said), "{answer}");
    }
}

async fn a_check_is_ended_once_it_has_begun() {
    let mut behaviour = checking();
    behaviour.holds.push("begin".to_owned());
    let bench = Bench::new(behaviour, json!({}), &project(Kind::RustAnalyzer)).await;
    let asking = bench.asking("diagnostics", json!({}));
    let peer = bench.peer(0).await;
    peer.received(FLYCHECK, 1).await;
    // The check of the last state is not wanted any more before it has begun.
    bench.write("a/src/b.rs", "warn\n");
    for _ in 0..5 {
        bench.uses("a/src/lib.rs", "cry").await;
    }
    peer.order("begin").await;
    peer.received(FLYCHECK, 2).await;
    peer.order("begin").await;
    peer.order("check").await;
    let answer = asking.await.unwrap().unwrap();
    assert_eq!(places(&items(&answer)), ["a/src/b.rs:1"]);
}

async fn changed_files_are_checked_first() {
    let behaviour = Behaviour {
        diagnostics: "offer".to_owned(),
        ..Behaviour::default()
    };
    let names: Vec<String> = (0..203)
        .map(|number| format!("c/{number:03}.toy"))
        .collect();
    let files: Vec<_> = names.iter().map(|name| (&name[..], "nothing\n")).collect();
    let bench = Bench::new(behaviour, json!({}), &files).await;
    let about = json!({"path": "c/202.toy"});
    assert!(bench.ask("symbols", about).await.is_ok());
    bench.write("c/202.toy", "use lost\n");
    let answer = bench.ask("diagnostics", json!({})).await.unwrap();
    assert!(
        note(&answer).starts_with("3 files were left out"),
        "{answer}"
    );
    assert_eq!(places(&items(&answer)), ["c/202.toy:1"]);
}

// ----------------------------------------------------------------------------------------
// Arguments and what a note advises

async fn a_line_may_be_a_whole_number_with_a_point() {
    let bench = Bench::of(Kind::Gopls, &project(Kind::Gopls)).await;
    let args = |line: Value| json!({"path": "a.go", "line": line, "symbol": "cry", "limit": 2.0});
    let answer = bench.ask("references", args(json!(1.0))).await.unwrap();
    assert_eq!(items(&answer).len(), 2);
    for line in [
        json!(0),
        json!(0.0),
        json!(1.5),
        json!(-1),
        json!("1"),
        json!(1e300),
    ] {
        let error = bench.ask("references", args(line.clone())).await;
        let said = "line: it must be a whole number from 1 to 2147483647";
        assert!(error.unwrap_err().message.ends_with(said), "{line}");
    }
    let error = bench.ask("references", args(Value::Null)).await;
    assert!(error.unwrap_err().message.ends_with("line: it is required"));
}

async fn a_note_about_problems_advises_no_search() {
    let check = "; only a check shows all errors";
    let bench = Bench::of(Kind::Pyright, &project(Kind::Pyright)).await;
    std::fs::write(bench.root.join("latin.py"), b"# caf\xe9\n").unwrap();
    let path = json!({"path": "latin.py"});
    let answer = bench.ask("diagnostics", path.clone()).await.unwrap();
    let unread = "latin.py is larger than 2 MiB or not UTF-8 text, so toy is not asked about it";
    assert_eq!(note(&answer), format!("{unread}{check}"));
    // What is defined in it can be searched for.
    let answer = bench.ask("symbols", path).await.unwrap();
    assert_eq!(note(&answer), format!("{unread}; use workspace.search"));

    let bench = Bench::of(Kind::Gopls, &[("c.rb", "x")]).await;
    let answer = bench.ask("diagnostics", json!({})).await.unwrap();
    let nobody = "no configured language server handles a file of this workspace; configured: toy \
                  (.go)";
    assert_eq!(note(&answer), format!("{nobody}{check}"));
    let answer = bench.ask("symbols", json!({"query": "x"})).await.unwrap();
    assert_eq!(note(&answer), format!("{nobody}; use workspace.search"));

    // One of two servers is not installed.
    let mut files = project(Kind::Gopls);
    files.push(("c.rb", "x"));
    let behaviour = Behaviour {
        kind: Kind::Gopls,
        ..Behaviour::default()
    };
    let bench = Bench::new(behaviour, json!({"missing": {"rb": "ruby"}}), &files).await;
    let answer = bench.ask("diagnostics", json!({})).await.unwrap();
    let missing = "no-such-server is not installed";
    let said = format!("missing could not be asked: {missing}{check}");
    assert_eq!(note(&answer), said);
    let path = json!({"path": "c.rb"});
    let error = bench.ask("diagnostics", path.clone()).await.unwrap_err();
    assert_eq!(error.message, format!("{missing}{check}"));
    let error = bench.ask("symbols", path).await.unwrap_err();
    assert_eq!(
        error.message,
        format!("{missing}; use workspace.search instead")
    );
}

// ----------------------------------------------------------------------------------------
// Where the name is beside the places

async fn lines_with_the_name_and_no_place_are_listed() {
    // A place and other lines in one file, as many as are listed, and one more.
    let ten = "# cry\n".repeat(10);
    let texts = [
        (
            "a",
            "def cry\n# cry cry\n# crying\n\r\n# cry\nuse cry\n".to_owned(),
        ),
        ("b", ten.clone()),
        ("c", format!("use cry\n{ten}# cry\n")),
        ("d", "use cry\n".to_owned()),
        ("e", "#".repeat((2 << 20) + 1)),
    ];
    for kind in [Kind::Gopls, Kind::Pyright, Kind::TypeScript, Kind::Plain] {
        let bench = Bench::of(kind, &[("go.mod", ""), ("tsconfig.json", "{}")]).await;
        let path = |name: &str| format!("{name}.{}", bench.extension);
        for (name, text) in &texts {
            bench.write(&path(name), text);
        }
        let beside = json!([
            {"path": path("a"), "lines": [2, 5]},
            {"path": path("b"), "lines": [1, 2, 3, 4, 5, 6, 7, 8, 9, 10]},
            {"path": path("c"), "lines": [2, 3, 4, 5, 6, 7, 8, 9, 10, 11], "more": true},
            // It is too large to look into.
            {"path": path("e"), "lines": [], "more": true},
        ]);
        let mut args = cry(&path("a"));
        let answer = bench.ask("references", args.clone()).await.unwrap();
        assert_eq!(items(&answer).len(), 4, "{answer:#}");
        assert_eq!(answer["also_in"], beside, "{kind:?}");
        // A place that is not listed is one all the same.
        args["limit"] = 1.into();
        let answer = bench.ask("references", args).await.unwrap();
        assert_eq!((items(&answer).len(), &answer["more"]), (1, &json!(true)));
        assert_eq!(answer["also_in"], beside, "{kind:?}");
    }
}

async fn a_name_that_was_given_later_is_looked_for_too() {
    let user = "\
        from a import (\n    moan,\n    cry as weep, cry as wail,\n)\nimport cry as cry\n\
        weep\nuse cry as sob\nx = cry as sigh\n";
    let files = [
        ("pyproject.toml", "only src"),
        ("src/a.py", "def cry\n"),
        ("src/b.py", user),
        ("src/c.py", "# from a import cry as howl\n"),
        ("src/d.py", "weep\nuse wail weep\nhowl\n"),
        ("src/e.py", "sigh\n"),
        ("tests/t.py", "weep\n"),
        ("tests/u.py", "howl\n"),
    ];
    let bench = Bench::of(Kind::Pyright, &files).await;
    let answer = bench.ask("references", cry("src/a.py")).await.unwrap();
    let found = places(&items(&answer));
    let user = [3, 3, 5, 5, 7, 8].map(|line| format!("src/b.py:{line}"));
    assert_eq!(found, [&["src/a.py:1".to_owned()][..], &user].concat());
    // `howl` is in no place, and `sigh` is no name but what the value is taken for.
    let beside = json!([
        {"path": "src/b.py", "lines": [6]},
        {"path": "src/c.py", "lines": [1]},
        {"path": "src/d.py", "lines": [1, 2]},
        {"path": "tests/t.py", "lines": [1]},
    ]);
    assert_eq!(answer["also_in"], beside);
    assert!(note(&answer).contains("toy left out tests/t.py: its configuration"));

    // Only a few of them are looked for.
    let names: Vec<String> = (0..9).map(|number| format!("n{number}")).collect();
    let imports = names.iter().map(|name| format!("import cry as {name}\n"));
    bench.write("src/b.py", &imports.collect::<String>());
    bench.write("src/d.py", &(names.join("\n") + "\n"));
    let answer = bench.ask("references", cry("src/a.py")).await.unwrap();
    let beside = json!({"path": "src/d.py", "lines": [1, 2, 3, 4, 5]});
    assert_eq!(answer["also_in"][1], beside);
}

async fn the_uses_under_every_name_are_listed() {
    let at = |path: &str, line: usize, symbol: &str| json!({"path": path, "line": line, "symbol": symbol});
    // `weep` stands for `cry`, and the server lists only the uses of the name it is asked about.
    for kind in KINDS {
        let configuration = [("tsconfig.json", "{}"), ("go.mod", ""), ("Cargo.toml", "")];
        let bench = Bench::of(kind, &configuration).await;
        let path = |name: &str| match kind {
            Kind::RustAnalyzer => format!("src/{name}.rs"),
            _ => format!("{name}.{}", bench.extension),
        };
        for (name, text) in [
            (
                "lib",
                "def cry weep\nmod one;\nmod two;\nmod own;\nmod sobs;\nmod boos;\n",
            ),
            ("one", "import cry as weep\nuse weep\n"),
            ("two", "import cry as yell\nuse yell\n"),
            // Another one has its name.
            ("own", "import cry as sob\ndef sob\nuse sob\n"),
        ] {
            bench.write(&path(name), text);
        }
        bench.write(&path("sobs"), "def boo sob\n");
        bench.write(&path("boos"), "use boo\n");
        let asks = !matches!(kind, Kind::RustAnalyzer | Kind::Gopls);
        let of = |list: &[(&str, usize)]| -> Vec<String> {
            let mut list: Vec<String> = list
                .iter()
                .map(|(name, line)| format!("{}:{line}", path(name)))
                .collect();
            list.sort();
            list
        };
        let without_columns = |answer: &Value| -> Vec<String> {
            let mut places = places(&items(answer));
            places.sort();
            places.dedup();
            places
        };
        for line in [1, 2] {
            let answer = bench
                .ask("references", at(&path("one"), line, "weep"))
                .await
                .unwrap();
            let mut all = vec![("lib", 1), ("one", 1)];
            if kind != Kind::RustAnalyzer {
                all.push(("one", 2));
            }
            if kind != Kind::Gopls {
                all.extend([("two", 1), ("own", 1)]);
                // The name that an import among them gives is looked for.
                assert!(also_in(&answer).contains(&&path("two")[..]), "{answer:#}");
            }
            assert_eq!(without_columns(&answer), of(&all), "{kind:?}: {answer:#}");
            let said = answer["note"].as_str().unwrap_or_default();
            assert!(!said.contains("another name"), "{kind:?}: {said}");
            assert_eq!(answer["complete"], said.is_empty());
            assert_eq!(said.is_empty(), kind != Kind::Plain, "{kind:?}: {said}");
        }
        let peer = bench.peer(0).await;
        let asked = peer.params("textDocument/definition").await;
        if kind == Kind::TypeScript {
            // At a use it may know only the type of a function, so it is asked at the import.
            assert!(asked.is_empty());
            let asked = peer.params("workspace/executeCommand").await;
            let asked = asked.iter().map(|params| &params["arguments"]);
            let asked = asked.filter(|arguments| arguments[0] == "definition");
            let lines: Vec<&Value> = asked.map(|arguments| &arguments[1]["line"]).collect();
            assert_eq!(lines, [1, 1]);
        } else {
            assert_eq!(!asked.is_empty(), asks, "{kind:?}");
        }

        // It is defined in two places. The first is among those of the name, and the uses of the
        // other one are missing all the same. In TypeScript that one is no more than a type.
        let answer = bench
            .ask("references", at(&path("own"), 3, "sob"))
            .await
            .unwrap();
        let mut all = vec![("own", 1), ("own", 2), ("own", 3), ("sobs", 1)];
        if matches!(kind, Kind::Pyright | Kind::Plain) {
            all.push(("boos", 1));
        }
        assert_eq!(without_columns(&answer), of(&all), "{kind:?}: {answer:#}");
    }

    // `rust-analyzer` never counts the uses of a name that an import gives. Asked about one of them,
    // the lines with every other one are listed beside.
    let files = [
        ("Cargo.toml", ""),
        (
            "src/lib.rs",
            "def cry weep sob yell bawl\nmod one;\nmod two;\nmod three;\npub use one::cry as weep;\n\
             mod four;\n",
        ),
        ("src/one.rs", "use crate::weep as sob;\nsob\n"),
        ("src/two.rs", "use crate::cry as yell;\nyell\n"),
        ("src/three.rs", "use other::moan as wail;\nwail\n"),
        ("src/four.rs", "use crate::{one::{self, sob as bawl}};\nbawl\n"),
    ];
    let bench = Bench::of(Kind::RustAnalyzer, &files).await;
    for (path, line, name) in [
        ("src/lib.rs", 1, "cry"),
        ("src/lib.rs", 5, "weep"),
        ("src/one.rs", 2, "sob"),
        ("src/two.rs", 2, "yell"),
        // Three names away from the one in the definition.
        ("src/four.rs", 2, "bawl"),
    ] {
        let args = at(path, line, name);
        let answer = bench.ask("references", args).await.unwrap();
        assert_eq!(answer["complete"], true, "{name}: {answer:#}");
        let all = ["src/lib.rs:1", "src/lib.rs:5", "src/two.rs:1"];
        assert_eq!(places(&items(&answer)), all, "{name}: {answer:#}");
        let beside = json!([
            {"path": "src/four.rs", "lines": [1, 2]}, {"path": "src/one.rs", "lines": [1, 2]},
            {"path": "src/two.rs", "lines": [2]},
        ]);
        assert_eq!(answer["also_in"], beside, "{name}: {answer:#}");
    }

    // A server that cannot tell where something is defined has still answered.
    let lacks = |claims| Behaviour {
        lacks: vec!["textDocument/definition".to_owned()],
        claims,
        ..Behaviour::default()
    };
    let files = [("a.toy", "import cry as weep\nuse weep\n")];
    for claims in [false, true] {
        let bench = Bench::new(lacks(claims), json!({}), &files).await;
        let answer = bench
            .ask("references", at("a.toy", 2, "weep"))
            .await
            .unwrap();
        assert_eq!(places(&items(&answer)), ["a.toy:1", "a.toy:2"]);
        assert!(note(&answer).starts_with("\"weep\" is another name for \"cry\""));
    }
    // One that ends then has not.
    let behaviour = Behaviour {
        kind: Kind::Pyright,
        exits_in: vec!["textDocument/definition".to_owned()],
        ..Behaviour::default()
    };
    let bench = Bench::new(behaviour, json!({}), &project(Kind::Pyright)).await;
    let error = bench
        .ask("references", at("a.py", 1, "cry"))
        .await
        .unwrap_err();
    assert_eq!(reason(&error), "server_exited");
}

async fn a_name_whose_other_uses_are_not_found_is_said() {
    let at = |path: &str, line: usize, symbol: &str| json!({"path": path, "line": line, "symbol": symbol});
    let files = [
        ("tsconfig.json", "{}"),
        ("a.ts", "export default def moan\ndef cry\n"),
        ("b.ts", "import {\n  cry as weep,\n} from \"a\"\nuse weep\n"),
        (
            "c.ts",
            "import wail from \"a\"\nimport sob, { x } from \"a\"\nuse wail sob\n",
        ),
        ("d.ts", "use yell\nx = weep as yell\n"),
        ("e.ts", "import moan from \"a\"\n"),
        ("f.ts", "module.exports = def roar\n"),
        ("g.ts", "import roar from \"f\"\n"),
        ("i.ts", "export default howl\n"),
        ("j.ts", "import howl from \"i\"\n"),
        // One declaration can stand for many files.
        ("k.d.ts", "def hum tune\n"),
        ("l.ts", "import hum as tune\n"),
    ];
    let bench = Bench::of(Kind::TypeScript, &files).await;
    let named = |name: &str, first: &str, place: &str| {
        let what = format!("{name:?} is another name for {first:?}, given in {place}");
        format!("{what}; ask at {first:?} there for all uses")
    };
    let weep = named("weep", "cry", "b.ts:2");
    let default = |name: &str, place: &str| {
        let what = "is another name for a default export, given in";
        format!("{name:?} {what} {place}; ask where that is defined for all uses")
    };
    for (args, said) in [
        (at("b.ts", 2, "weep"), weep.clone()),
        (at("b.ts", 4, "weep"), weep),
        (at("c.ts", 3, "wail"), default("wail", "c.ts:1")),
        (at("c.ts", 3, "sob"), default("sob", "c.ts:2")),
        (at("l.ts", 1, "tune"), named("tune", "hum", "l.ts:1")),
    ] {
        let answer = bench.ask("references", args).await.unwrap();
        assert_eq!(note(&answer), said);
        assert!(!items(&answer).is_empty());
    }
    // `yell` is no name for it, and it is known what the others stand for.
    bench.all("references", at("d.ts", 1, "yell")).await;
    bench.all("references", at("e.ts", 1, "moan")).await;
    bench.all("references", at("g.ts", 1, "roar")).await;
    bench.all("references", at("j.ts", 1, "howl")).await;
    bench.all("references", at("b.ts", 2, "cry")).await;

    // One of the two things it stands for is outside of the workspace.
    let files = [
        ("a.py", "import std as weep\ndef weep\nuse weep\n"),
        ("b.py", "def std weep\n"),
    ];
    let bench = Bench::of(Kind::Pyright, &files).await;
    let answer = bench
        .ask("references", at("a.py", 3, "weep"))
        .await
        .unwrap();
    assert_eq!(note(&answer), named("weep", "std", "a.py:1"));
}

async fn the_uses_of_something_else_are_not_added() {
    let at = |path: &str, line: usize, symbol: &str| json!({"path": path, "line": line, "symbol": symbol});
    // All that is known about where `sob` is defined is the function `boo`.
    let files = [
        ("tsconfig.json", "{}"),
        ("a.ts", "def boo sob\nuse boo\n"),
        ("b.ts", "use sob\nuse boo\n"),
    ];
    let bench = Bench::of(Kind::TypeScript, &files).await;
    let found = bench.all("references", at("b.ts", 1, "sob")).await;
    assert_eq!(places(&found), ["a.ts:1", "b.ts:1"]);
    let answer = bench.ask("references", at("b.ts", 1, "sob")).await;
    assert!(answer.unwrap().get("also_in").is_none());

    // Many other things have the name that it has where it is defined, and an import gives each of
    // them one more. None of these is a name of it.
    let others: Vec<(String, String)> = (0..8)
        .map(|n| {
            (
                format!("src/m{n}.rs"),
                format!("use other::cry as n{n};\nn{n}\n"),
            )
        })
        .collect();
    let comments = "# cry\n".repeat(12);
    let user = format!("{comments}use crate::cry as weep;\nweep\n");
    let names = ["a", "z"].map(str::to_owned).into_iter();
    let names: Vec<String> = names.chain((0..8).map(|n| format!("m{n}"))).collect();
    let mods: String = names.iter().map(|name| format!("mod {name};\n")).collect();
    let root = format!("def cry weep yell\n{mods}");
    let mut files = vec![
        ("Cargo.toml", ""),
        ("src/lib.rs", &root),
        ("src/a.rs", &user),
        ("src/z.rs", "use crate::{\n  cry\n    as yell,\n};\nyell\n"),
    ];
    files.extend(others.iter().map(|(path, text)| (&path[..], &text[..])));
    let bench = Bench::of(Kind::RustAnalyzer, &files).await;
    let mut beside = vec![
        // What has only the first name is left out first.
        json!({"path": "src/a.rs", "lines": [1, 2, 3, 4, 5, 6, 7, 8, 9, 14], "more": true}),
    ];
    beside.extend((0..8).map(|n| json!({"path": format!("src/m{n}.rs"), "lines": [1]})));
    beside.push(json!({"path": "src/z.rs", "lines": [3, 5]}));
    for (path, line, name) in [
        ("src/lib.rs", 1, "cry"),
        ("src/a.rs", 13, "weep"),
        ("src/a.rs", 14, "weep"),
        ("src/z.rs", 5, "yell"),
    ] {
        let args = at(path, line, name);
        let answer = bench.ask("references", args).await.unwrap();
        assert_eq!(answer["complete"], true, "{name}: {answer:#}");
        let all = ["src/a.rs:13", "src/lib.rs:1", "src/z.rs:2"];
        assert_eq!(places(&items(&answer)), all, "{name}: {answer:#}");
        assert_eq!(answer["also_in"], json!(beside), "{name}: {answer:#}");
    }
}

async fn an_import_of_something_else_is_no_use() {
    let at = |path: &str, line: usize, symbol: &str| json!({"path": path, "line": line, "symbol": symbol});
    // `index` passes on what `a` has, but has a `cry` of its own. The server takes the imports of
    // that for uses of the first one, and knows better where each of them leads to.
    let files = [
        ("tsconfig.json", "{}"),
        ("src/a.ts", "def cry\n"),
        ("src/index.ts", "export * from \"./a\";\ndef other\n"),
        ("src/b.ts", "import { cry } from \"./index\";\nuse cry\n"),
        (
            "src/in/c.ts",
            "import {\n  cry,\n} from \"../index\";\nuse cry\n",
        ),
        ("src/d.ts", "import { cry } from \"./a\";\nuse cry\n"),
        ("src/e.ts", "export { cry } from \"./index\";\nuse cry\n"),
        ("src/f.ts", "import { x } from \"./index\";\nuse cry\n"),
    ];
    let leads = [
        ("src/b.ts:1", "src/index.ts:2"),
        ("src/in/c.ts:2", "src/index.ts:2"),
        ("src/e.ts:1", "src/index.ts:2"),
    ];
    let leads = leads.map(|(from, to)| (from.to_owned(), to.to_owned()));
    let behaviour = Behaviour {
        kind: Kind::TypeScript,
        leads: leads.into(),
        ..Behaviour::default()
    };
    let bench = Bench::new(behaviour.clone(), json!({}), &files).await;
    let answer = bench.ask("references", at("src/a.ts", 1, "cry")).await;
    let answer = answer.unwrap();
    assert_eq!(answer["complete"], true, "{answer:#}");
    // What is only passed on has no name in that file.
    let all = [
        "src/a.ts:1",
        "src/d.ts:1",
        "src/d.ts:2",
        "src/e.ts:2",
        "src/f.ts:2",
    ];
    assert_eq!(places(&items(&answer)), all, "{answer:#}");
    let beside = json!([
        {"path": "src/b.ts", "lines": [1, 2]}, {"path": "src/e.ts", "lines": [1]},
        {"path": "src/in/c.ts", "lines": [2, 4]},
    ]);
    assert_eq!(answer["also_in"], beside, "{answer:#}");
    // The same import in several files is asked about once.
    let peer = bench.peer(0).await;
    let asked = peer.params("workspace/executeCommand").await;
    let asked = asked.iter().map(|params| &params["arguments"]);
    let asked = asked.filter(|arguments| arguments[0] == "definition");
    let asked = asked.map(|arguments| arguments[1]["file"].as_str().unwrap());
    let asked: Vec<&str> = asked.map(|file| file.rsplit('/').next().unwrap()).collect();
    assert_eq!(asked, ["a.ts", "b.ts", "d.ts"]);

    // What is asked about stays, and without an answer everything does.
    let answer = bench.ask("references", at("src/b.ts", 2, "cry")).await;
    let found = places(&items(&answer.unwrap()));
    assert!(found.contains(&"src/b.ts:2".to_owned()), "{found:?}");
    let behaviour = Behaviour {
        holds: vec!["workspace/executeCommand definition src/b.ts".to_owned()],
        ..behaviour
    };
    let bench = Bench::new(behaviour, json!({}), &files).await;
    let cancel = CancelToken::new();
    let args = at("src/a.ts", 1, "cry");
    let asked = ask_within(
        4_000,
        &bench.servers,
        &bench.workspace,
        "references",
        args,
        cancel,
    );
    let answer = asked.await.unwrap();
    assert_eq!(answer["complete"], false, "{answer:#}");
    let said = "had no time to see where the imports lead to, so uses of something else can be";
    assert!(note(&answer).contains(said), "{answer:#}");
    assert!(places(&items(&answer)).contains(&"src/b.ts:2".to_owned()));

    // Without the definition among the places nothing can be told from where an import leads to.
    let files = [
        ("tsconfig.json", "{}"),
        ("a.ts", "def cry\n"),
        ("b.ts", "import { cry as weep } from \"./a\";\nuse weep\n"),
        ("c.ts", "import { weep } from \"./b\";\nuse weep\n"),
        ("d.ts", "def moan\n"),
    ];
    let behaviour = Behaviour {
        kind: Kind::TypeScript,
        leads: [("c.ts:1".to_owned(), "a.ts:1".to_owned())].into(),
        ..Behaviour::default()
    };
    let bench = Bench::new(behaviour, json!({}), &files).await;
    let answer = bench.ask("references", at("b.ts", 2, "weep")).await;
    let answer = answer.unwrap();
    assert!(note(&answer).starts_with("\"weep\" is another name for \"cry\""));
    let all = ["b.ts:1", "b.ts:2", "c.ts:1", "c.ts:2"];
    assert_eq!(places(&items(&answer)), all, "{answer:#}");
}

async fn the_uses_of_a_default_export_are_added() {
    let at = |path: &str, line: usize, symbol: &str| json!({"path": path, "line": line, "symbol": symbol});
    // Asked about `cry` the server does not list what uses the default export.
    let files = [
        ("tsconfig.json", "{}"),
        ("a.ts", "def cry\nexport default cry;\n"),
        ("b.ts", "import weep from \"a\"\nuse weep\n"),
        ("c.ts", "a.default\n"),
    ];
    let behaviour = Behaviour {
        kind: Kind::TypeScript,
        leads: [("a.ts:2".to_owned(), "a.ts:1".to_owned())].into(),
        ..Behaviour::default()
    };
    let bench = Bench::new(behaviour, json!({}), &files).await;
    let found = bench.all("references", at("a.ts", 1, "cry")).await;
    let all = ["a.ts:1", "a.ts:2", "a.ts:2", "b.ts:1", "b.ts:2", "c.ts:1"];
    assert_eq!(places(&found), all);
    // Asked at the `default` it lists only that, and says that `cry` is defined there.
    let found = bench.all("references", at("c.ts", 1, "default")).await;
    assert_eq!(places(&found), all);
}

async fn a_question_that_harms_the_server_when_it_is_cancelled_is_not() {
    let args = json!({"path": "a.py", "line": 1, "symbol": "cry"});
    for (kind, cancelled) in [(Kind::Pyright, false), (Kind::Plain, true)] {
        let behaviour = Behaviour {
            kind,
            holds: vec!["textDocument/references".to_owned()],
            ..Behaviour::default()
        };
        let bench = Bench::new(behaviour, json!({}), &project(kind)).await;
        let mut args = args.clone();
        args["path"] = format!("a.{}", bench.extension).into();
        let cancel = CancelToken::new();
        let asked = tokio::spawn(ask_within(
            60_000,
            &bench.servers,
            &bench.workspace,
            "references",
            args.clone(),
            cancel.clone(),
        ));
        let peer = bench.peer(0).await;
        peer.received("textDocument/references", 1).await;
        cancel.cancel();
        asked.await.unwrap().unwrap_err();
        // Whatever is told about it comes before the next question.
        bench
            .ask("symbols", json!({"path": args["path"]}))
            .await
            .unwrap();
        let told = peer.params("$/cancelRequest").await.len();
        assert_eq!(told, usize::from(cancelled), "{kind:?}");
    }
}

async fn what_gives_a_name_away_is_read_from_the_text() {
    let at = |path: &str, line: usize, symbol: &str| json!({"path": path, "line": line, "symbol": symbol});
    // Pyright does not list that `weep`, which is `cry`, is `sob` in another file. What is `cry` in
    // another module is something else.
    let files = [
        ("a.py", "def cry\n"),
        ("b.py", "if x: import cry as weep\n"),
        ("c.py", "import weep as sob\nuse sob\n"),
        ("d.py", "from other::m import cry as wail\nwail\n"),
    ];
    let bench = Bench::of(Kind::Pyright, &files).await;
    let answer = bench.ask("references", at("a.py", 1, "cry")).await.unwrap();
    assert_eq!(places(&items(&answer)), ["a.py:1", "b.py:1"]);
    let beside = json!([
        {"path": "c.py", "lines": [1, 2]}, {"path": "d.py", "lines": [1]},
    ]);
    assert_eq!(answer["also_in"], beside, "{answer:#}");
    assert_eq!(answer["complete"], true);

    // A function that is declared for many types is asked about once.
    let files = [
        ("a.py", "def cry weep\ndef cry weep\ndef cry weep\n"),
        ("b.py", "import cry as weep\nuse weep\n"),
    ];
    let bench = Bench::of(Kind::Pyright, &files).await;
    let found = bench.all("references", at("b.py", 2, "weep")).await;
    let found: BTreeSet<String> = places(&found).into_iter().collect();
    let all = ["a.py:1", "a.py:2", "a.py:3", "b.py:1", "b.py:2"];
    assert!(found.iter().eq(all), "{found:?}");
    let asked = bench.peer(0).await.params("textDocument/references").await;
    assert_eq!(asked.len(), 2);
}

async fn what_is_found_in_time_is_an_answer() {
    let at = |path: &str, line: usize, symbol: &str| json!({"path": path, "line": line, "symbol": symbol});
    let late = "toy did not say in time where \"weep\" is defined";
    let named = |line: usize| {
        format!("\"weep\" is another name for \"cry\", given in b.{{}}:{line}; ask at \"cry\"")
    };
    for (kind, held, whole, said) in [
        (Kind::Pyright, "textDocument/definition", false, named(1)),
        (
            Kind::Pyright,
            "textDocument/references a.py",
            false,
            named(1),
        ),
        (
            Kind::Pyright,
            "textDocument/completion c.py",
            true,
            "toy had no time for the other names of \"weep\"".to_owned(),
        ),
        (
            Kind::TypeScript,
            "workspace/executeCommand definition",
            false,
            named(1),
        ),
    ] {
        let behaviour = Behaviour {
            kind,
            holds: vec![held.to_owned()],
            ..Behaviour::default()
        };
        // With files that were there before it: one that is written later is open, and then the
        // server is not asked whether it has it.
        let end = if kind == Kind::Pyright { "py" } else { "ts" };
        let path = |name: &str| format!("{name}.{end}");
        let files = [
            ("tsconfig.json", "{}"),
            (&path("a")[..], "def cry weep\n"),
            (&path("b")[..], "import cry as weep\nuse weep\n"),
            (&path("c")[..], "use cry\n"),
        ];
        let bench = Bench::new(behaviour, json!({}), &files).await;
        let cancel = CancelToken::new();
        let args = at(&path("b"), 2, "weep");
        let asked = ask_within(
            4_000,
            &bench.servers,
            &bench.workspace,
            "references",
            args,
            cancel,
        );
        let answer = asked.await.unwrap();
        let mut found = places(&items(&answer));
        found.dedup();
        let mut all = vec![path("a") + ":1", path("b") + ":1", path("b") + ":2"];
        if whole {
            all.push(path("c") + ":1");
        }
        assert_eq!(found, all, "{held}: {answer:#}");
        let said = said.replace("{}", end);
        assert!(note(&answer).starts_with(&said), "{held}: {answer:#}");
    }

    // The text does not say that there is another name.
    for (behaviour, said) in [
        (
            Behaviour {
                holds: vec!["textDocument/definition".to_owned()],
                ..Behaviour::default()
            },
            late,
        ),
        (
            Behaviour {
                lacks: vec!["textDocument/definition".to_owned()],
                ..Behaviour::default()
            },
            "toy refused to say where \"weep\" is defined",
        ),
    ] {
        let behaviour = Behaviour {
            kind: Kind::Pyright,
            ..behaviour
        };
        let files = [("a.py", "def weep\n"), ("b.py", "use weep\n")];
        let bench = Bench::new(behaviour, json!({}), &files).await;
        let cancel = CancelToken::new();
        let args = at("b.py", 1, "weep");
        let asked = ask_within(
            4_000,
            &bench.servers,
            &bench.workspace,
            "references",
            args,
            cancel,
        );
        let answer = asked.await.unwrap();
        assert_eq!(places(&items(&answer)), ["a.py:1", "b.py:1"]);
        assert!(note(&answer).starts_with(said), "{answer:#}");
    }
}

async fn a_file_that_changes_before_it_is_read_is_said() {
    let behaviour = Behaviour {
        kind: Kind::Pyright,
        stale: true,
        ..Behaviour::default()
    };
    let files = [("a.py", "def cry\n"), ("b.py", "\n\n\nuse cry\n")];
    let bench = Bench::new(behaviour, json!({}), &files).await;
    bench.all("references", cry("a.py")).await;
    bench.write("b.py", "use cry\n");
    let answer = bench.ask("references", cry("a.py")).await.unwrap();
    assert_eq!(places(&items(&answer)), ["a.py:1", "b.py:4"]);
    let said = "a file changed before toy had read it, so lines can be wrong";
    assert!(note(&answer).starts_with(said), "{answer:#}");

    // Here the server may only count the lines in another way.
    bench.write("b.py", "# a\r\r\rb\nuse cry\n");
    let answer = bench.ask("references", cry("a.py")).await.unwrap();
    assert_eq!(places(&items(&answer)), ["a.py:1", "b.py:4"]);
    assert_eq!(answer["complete"], true, "{answer:#}");
}

async fn a_line_end_that_only_the_server_knows_is_said() {
    for (kind, end, known) in [
        (Kind::Pyright, "\r", true),
        (Kind::TypeScript, "\r", true),
        (Kind::TypeScript, "\u{2028}", true),
        (Kind::TypeScript, "\u{2029}", true),
        (Kind::Pyright, "\u{2028}", false),
        (Kind::Gopls, "\r", false),
        (Kind::Pyright, "\r\n", false),
        (Kind::TypeScript, "\r\n", false),
    ] {
        let bench = Bench::of(kind, &[("go.mod", ""), ("tsconfig.json", "{}")]).await;
        let path = format!("a.{}", bench.extension);
        let text = format!("def cry\n# a{end}b\nuse cry\nuse {end}cry\n");
        bench.write(&path, &text);
        let after = text.lines().position(|line| line == "use cry").unwrap() + 1;
        for (line, before) in [(1, false), (after, true), (text.lines().count(), true)] {
            for tool in ["definition", "references"] {
                let args = json!({"path": path, "line": line, "symbol": "cry"});
                let answer = bench.ask(tool, args).await.unwrap();
                assert!(!items(&answer).is_empty());
                let complete = !(before && known);
                assert_eq!(answer["complete"], complete, "{kind:?} {end:?}: {answer:#}");
                if !complete {
                    assert!(note(&answer).contains("also ends a line at a character"));
                }
            }
        }
        // The server may fail because of it: this one does where no name is.
        bench.write(&path, &format!("# a{end}b\na + b\n"));
        let args = json!({"path": path, "line": 2, "symbol": "+"});
        match bench.ask("definition", args).await {
            Ok(answer) => {
                assert!(known && items(&answer).is_empty(), "{kind:?} {end:?}");
                assert!(note(&answer).contains("also ends a line at a character"));
            }
            Err(error) => assert!(!known, "{kind:?} {end:?}: {error:?}"),
        }
    }
    // The lines with the name are listed then too.
    let behaviour = Behaviour {
        kind: Kind::Pyright,
        lacks: vec!["textDocument/references".to_owned()],
        ..Behaviour::default()
    };
    let files = [("a.py", "# a\rb\ndef cry\n"), ("b.py", "use cry\n")];
    let bench = Bench::new(behaviour, json!({}), &files).await;
    let args = json!({"path": "a.py", "line": 2, "symbol": "cry"});
    let answer = bench.ask("references", args).await.unwrap();
    assert!(items(&answer).is_empty());
    assert_eq!(also_in(&answer), ["a.py", "b.py"]);
    let said = note(&answer);
    assert!(
        said.ends_with("something else; use workspace.search"),
        "{said}"
    );
    // One that ends is not said to have failed because of it.
    let behaviour = Behaviour {
        kind: Kind::Pyright,
        exits_in: vec!["textDocument/definition".to_owned()],
        ..Behaviour::default()
    };
    let files = [("a.py", "# a\rb\ndef cry\n")];
    let bench = Bench::new(behaviour, json!({}), &files).await;
    let args = json!({"path": "a.py", "line": 2, "symbol": "cry"});
    let error = bench.ask("definition", args).await.unwrap_err();
    assert_eq!(reason(&error), "server_exited");
}
