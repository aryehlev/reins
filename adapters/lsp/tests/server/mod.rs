//! A language server for a toy language: `def NAME` declares a name, every other mention of the
//! word uses it, `use NAME` is an error where nothing declares it, and `warn` and `hint` are
//! problems by themselves. A line that begins with `#` is a comment.
//!
//! It reads the files on disk only when a message tells it to, and an open document hides the
//! file. A client that forgets a message gets an old answer from it. It plays the servers the
//! presets are for, with what is peculiar to each ([`Kind`]), and what goes wrong is chosen by the
//! test ([`Behaviour`]).
//!
//! It holds a connection to the test: what it receives is written there as lines of JSON, and the
//! test writes what it should do. The connection closes when the process ends, so nobody has to
//! ask the system whether it runs.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// The first argument that makes a test binary this server; a [`Behaviour`] follows.
pub const SERVER: &str = "--test-server";
/// How long it takes to load its projects again.
const LOAD: Duration = Duration::from_millis(50);
/// The first argument of the server's own child; the port follows.
const CHILD: &str = "--test-server-child";

/// The server it plays.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// It reads everything below the root, and answers at once with what it has read so far.
    #[default]
    Plain,
    /// It reads the packages with a `Cargo.toml` in the folders it is told of, says when it is
    /// ready, loads again when a file came or went and does not know a created one before that,
    /// leaves out files no `mod` declares, and checks everything when it is asked to. Its search
    /// for a name leaves out declarations within others.
    RustAnalyzer,
    /// It reads the modules with a `go.mod`, lets questions wait until it has read them, does not
    /// know a created file or one in `testdata` before it is asked about it, and leaves out files
    /// that begin with `//go:build` and those below a directory `vendor`. It takes up what has
    /// changed only when a document is opened or closed: the real one also does so by itself, but
    /// later.
    Gopls,
    /// It logs how many files it has read, and has no diagnostics for a file that is not open. A
    /// file that is not among its sources is in answers only as long as it is open, and never in
    /// those to a search for a name.
    Pyright,
    /// It reads the projects with a `tsconfig.json` that have an open file, and lets questions
    /// wait. A changed file is what it was until its project is asked about.
    TypeScript,
}

/// What it does that is not in the protocol, or not nice.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Behaviour {
    pub kind: Kind,
    /// Where the test listens.
    pub port: u16,
    /// It reads the project only when the test says `index`.
    pub hold: bool,
    /// For [`Kind::Plain`]: how it says that it is ready, `status` or `progress`.
    pub ready: String,
    pub utf8: bool,
    /// For [`Kind::Plain`]: `push`, `late` (first a wrong one), `offer`, `save` (what a change
    /// means for other files is pushed when it is told of a save, as by clangd), or `silent`
    /// (nothing is pushed for a file that was and is clean, as by lua-language-server).
    pub diagnostics: String,
    /// It exits as soon as it is started.
    pub exits: bool,
    /// Requests it exits in.
    pub exits_in: Vec<String>,
    /// Requests it does not answer before the test says `answer`, all of them or those about one
    /// file (`textDocument/references a.py`), for one command, or for that about one file
    /// (`workspace/executeCommand definition a.ts`). With `begin` a check begins only when the
    /// test says so, and never when it is ended before that.
    pub holds: Vec<String>,
    /// How many `textDocument/references` it refuses because the content was modified.
    pub modified: u32,
    /// What it writes instead of the answer to `workspace/symbol`: `header`, `length`, `deep`,
    /// `list`.
    pub writes: String,
    /// It starts a process, which leaves its group on Linux.
    pub child: bool,
    /// It asks its client for things, with the numbers its client uses too.
    pub asks: bool,
    /// It writes that much to its standard error before it reads anything.
    pub floods: usize,
    /// It does not react to `shutdown`, to `exit` and to the end of its input.
    pub stays: bool,
    /// For [`Kind::RustAnalyzer`]: its projects are one to cargo, which checks them in one run.
    pub one_check: bool,
    /// What it reports as a problem with itself.
    pub trouble: String,
    /// Its projects are too large to be analysed.
    pub disabled: bool,
    /// It finds by itself what the check finds, in other words.
    pub repeats: bool,
    /// For [`Kind::Plain`]: its `textDocumentSync`, else `{"openClose": true, "change": 1}`. With
    /// 2 an edit must say what it replaces, else it is lost, as with ruby-lsp. With 0 every edit
    /// is.
    pub sync: Value,
    /// It answers a question that comes behind a change about the text before it, as ruby-lsp
    /// does: that knows a new text once it has answered something after it.
    pub behind: bool,
    /// Requests it refuses because it has no such method.
    pub lacks: Vec<String>,
    /// It says that it has them.
    pub claims: bool,
    /// Requests of which it says only after its start that it answers them.
    pub registers: Vec<String>,
    /// It begins to read the project a moment after it was given a file, as clangd does.
    pub lazy: bool,
    /// It answers with what it read first, whatever has changed since.
    pub stale: bool,
    /// Lines (`b.ts:2`) whose names are defined in another one, whatever has the same name.
    pub leads: BTreeMap<String, String>,
}

/// Whether the compiler does not find the problem that [`Kind::RustAnalyzer`] finds.
fn only_seems(problem: &Value) -> bool {
    let message = problem["message"].as_str().unwrap();
    message.starts_with("seems") || message.starts_with("lacks:")
}

/// Requests and the capability of a server that answers them.
const ABILITIES: [(&str, &str); 4] = [
    ("textDocument/definition", "definitionProvider"),
    ("textDocument/references", "referencesProvider"),
    ("textDocument/documentSymbol", "documentSymbolProvider"),
    ("workspace/symbol", "workspaceSymbolProvider"),
];

/// What makes it do something.
enum Input {
    Message(Value),
    End,
    Told(Value),
}

/// Play the server or its child, if that is what the arguments say.
pub fn dispatch(args: &[String]) {
    match args {
        [first, port] if first == CHILD => child(port.parse().unwrap()),
        [first, behaviour] if first == SERVER => {
            Server::start(serde_json::from_str(behaviour).unwrap()).serve()
        }
        _ => {}
    }
}

/// `gopls` takes no file below a directory of that name for one of the project.
fn in_vendor(path: &str) -> bool {
    path.split('/').any(|dir| dir == "vendor")
}

fn child(port: u16) -> ! {
    // Only on Linux can a process be found that has left the group of its server.
    #[cfg(target_os = "linux")]
    let _ = rustix::process::setsid();
    let mut test = TcpStream::connect(("127.0.0.1", port)).unwrap();
    writeln!(test, "{}", json!({"event": "child"})).unwrap();
    let _ = test.read(&mut [0]);
    std::process::exit(0)
}

struct Server {
    behaviour: Behaviour,
    root: PathBuf,
    /// The folders it was told of, relative to the root.
    folders: Vec<String>,
    /// The files as it last read them.
    disk: BTreeMap<String, String>,
    open: BTreeMap<String, String>,
    /// What it still takes for the text of a changed file.
    old: BTreeMap<String, String>,
    /// Created files it does not know yet.
    unknown: BTreeSet<String>,
    /// What it was told of changed files and has not taken up.
    late: Vec<Value>,
    /// How many problems it last pushed for a file.
    pushed: BTreeMap<String, usize>,
    /// What it was told with `workspace/didChangeConfiguration`. It does not ask for it.
    settings: Value,
    /// When it has loaded its projects again.
    loads: Option<Instant>,
    read: bool,
    /// Requests that wait.
    waiting: Vec<Value>,
    /// Whether a check was asked for that has not begun.
    due: bool,
    /// Whether a check goes on.
    checks: bool,
    test: TcpStream,
    input: Receiver<Input>,
    /// Held while it reads no messages.
    gate: Arc<Mutex<()>>,
}

/// The place of a word in a file.
struct Place {
    path: String,
    line: usize,
    start: usize,
    end: usize,
}

impl Server {
    fn start(behaviour: Behaviour) -> Self {
        let test = TcpStream::connect(("127.0.0.1", behaviour.port)).unwrap();
        let (sender, input) = channel();
        let gate = Arc::new(Mutex::new(()));
        read_messages(sender.clone(), gate.clone());
        read_orders(sender, test.try_clone().unwrap());
        let root = std::env::current_dir().unwrap();
        let mut server = Self {
            root,
            folders: Vec::new(),
            disk: BTreeMap::new(),
            open: BTreeMap::new(),
            old: BTreeMap::new(),
            unknown: BTreeSet::new(),
            late: Vec::new(),
            pushed: BTreeMap::new(),
            settings: Value::Null,
            loads: None,
            read: false,
            waiting: Vec::new(),
            due: false,
            checks: false,
            test,
            input,
            gate,
            behaviour,
        };
        let variables: BTreeMap<String, String> = std::env::vars().collect();
        let start = json!({
            "event": "start",
            "directory": server.root,
            "temporary": std::env::temp_dir(),
            "variables": variables,
        });
        server.report(&start);
        if server.behaviour.child {
            let port = server.behaviour.port.to_string();
            let program = std::env::current_exe().unwrap();
            let mut command = std::process::Command::new(program);
            #[allow(clippy::zombie_processes)]
            command.args([CHILD, &port]).spawn().unwrap();
        }
        let line = "x".repeat(99) + "\n";
        for _ in 0..server.behaviour.floods / 100 {
            std::io::stderr().write_all(line.as_bytes()).unwrap();
        }
        if server.behaviour.exits {
            eprintln!("nothing works here");
            std::process::exit(3);
        }
        server
    }

    fn report(&mut self, event: &Value) {
        let _ = writeln!(self.test, "{event}");
    }

    fn serve(mut self) -> ! {
        loop {
            let input = match self.loads {
                None => self.input.recv().unwrap(),
                Some(at) => {
                    let left = at.saturating_duration_since(Instant::now());
                    let Ok(input) = self.input.recv_timeout(left) else {
                        self.loads = None;
                        self.unknown.clear();
                        if self.read {
                            self.say_ready(true);
                        } else {
                            self.say_ready(false);
                            if !self.behaviour.hold {
                                self.index();
                            }
                        }
                        continue;
                    };
                    input
                }
            };
            match input {
                Input::Message(message) => self.take(message),
                Input::End if self.behaviour.stays => {}
                Input::End => std::process::exit(0),
                Input::Told(order) => match order["do"].as_str().unwrap() {
                    "index" => self.index(),
                    "answer" => {
                        self.behaviour.holds.clear();
                        self.answer_waiting();
                    }
                    "check" => self.end_check(true),
                    "begin" => self.begin_check(),
                    // It goes on with its first file.
                    "push" => self.push("a.toy"),
                    // Cargo cannot check the first project, and checks the others.
                    "fail" => {
                        let failed = "cargo check failed to start: (exit 101): error: no lock\n\n";
                        let status =
                            json!({"health": "error", "quiescent": true, "message": failed});
                        self.tell("experimental/serverStatus", &status);
                        self.say_ready(true);
                        self.end_check(true);
                    }
                    "echo" => self.report(&order),
                    "pause" => self.pause(),
                    "exit" => std::process::exit(3),
                    other => panic!("{other}"),
                },
            }
        }
    }

    fn take(&mut self, message: Value) {
        let mut shown = message.clone();
        // What documents are told is long; their names are enough.
        if message["params"].to_string().len() > 10_000 {
            shown["params"] = json!({"textDocument": {
                "uri": message["params"]["textDocument"]["uri"],
            }});
        }
        self.report(&json!({"event": "message", "message": shown}));
        self.receive(message);
    }

    /// Up to `go` it takes one more message, which it says, and nothing after that.
    fn pause(&mut self) {
        let gate = self.gate.clone();
        let held = gate.lock().unwrap();
        self.report(&json!({"event": "paused"}));
        let mut taken = Vec::new();
        loop {
            match self.input.recv().unwrap() {
                Input::Message(message) => {
                    taken.push(message);
                    self.report(&json!({"event": "taken"}));
                }
                Input::End => std::process::exit(0),
                Input::Told(order) if order["do"] == "go" => break,
                Input::Told(order) => panic!("{order}"),
            }
        }
        drop(held);
        for message in taken {
            self.take(message);
        }
    }

    fn receive(&mut self, message: Value) {
        let Some(method) = message["method"].as_str().map(str::to_owned) else {
            return;
        };
        let params = &message["params"];
        if !message["id"].is_null() {
            if self.behaviour.exits_in.contains(&method) {
                eprintln!("a secret of the project");
                std::process::exit(3);
            }
            match method.as_str() {
                "initialize" => {}
                "shutdown" if self.behaviour.stays => return,
                "shutdown" => return self.respond(&message, Value::Null),
                _ => {
                    self.waiting.push(message);
                    return self.answer_waiting();
                }
            }
        }
        if ["textDocument/didOpen", "textDocument/didClose"].contains(&&method[..]) {
            for late in std::mem::take(&mut self.late) {
                self.changed(&late);
            }
        }
        match method.as_str() {
            "initialize" => {
                let folders = params["workspaceFolders"].as_array().unwrap();
                let folders = folders.iter().map(|folder| self.relative(&folder["uri"]));
                self.folders = folders.collect();
                let diagnostics = match self.behaviour.kind {
                    Kind::Plain => self.behaviour.diagnostics == "offer",
                    _ => true,
                };
                let encoding = self.behaviour.utf8.then_some("utf-8");
                let mut capabilities = json!({
                    "positionEncoding": encoding,
                    "diagnosticProvider": diagnostics.then(|| json!({})),
                });
                if self.behaviour.kind == Kind::Plain {
                    let sync = match &self.behaviour.sync {
                        Value::Null => json!({"openClose": true, "change": 1}),
                        sync => sync.clone(),
                    };
                    capabilities["textDocumentSync"] = sync;
                    for (method, member) in ABILITIES {
                        let method = method.to_owned();
                        let lacks = self.behaviour.lacks.contains(&method);
                        let lacks = lacks && !self.behaviour.claims;
                        let later = self.behaviour.registers.contains(&method);
                        capabilities[member] = (!lacks && !later).into();
                    }
                }
                self.respond(&message, json!({"capabilities": capabilities}));
            }
            "initialized" => {
                for method in self.behaviour.registers.clone() {
                    let params = json!({"registrations": [{"id": method, "method": method}]});
                    self.write(&json!({"id": "r", "method": "client/registerCapability", "params": params}));
                }
                if self.behaviour.lazy {
                    return;
                }
                if self.behaviour.asks {
                    let asks = [
                        ("workspace/applyEdit", json!({"edit": {}})),
                        (
                            "workspace/configuration",
                            json!({"items": [{"section": "toy.words"}, {"section": "other"}]}),
                        ),
                        ("workspace/workspaceFolders", Value::Null),
                        ("window/showMessageRequest", json!({"message": "?"})),
                        ("window/showDocument", json!({"uri": "file:///"})),
                        ("workspace/semanticTokens/refresh", Value::Null),
                        ("toy/unknown", Value::Null),
                    ];
                    let folders = self.folders.iter();
                    let items = folders
                        .map(|folder| json!({"section": "toy", "scopeUri": self.uri(folder)}));
                    let scoped = json!({"items": items.collect::<Vec<_>>()});
                    let asks = asks
                        .into_iter()
                        .chain([("workspace/configuration", scoped)]);
                    for (id, (method, params)) in asks.enumerate() {
                        self.write(&json!({"id": id + 1, "method": method, "params": params}));
                    }
                }
                if self.behaviour.hold {
                    // It is silent for a moment before it says that it loads.
                    std::thread::sleep(LOAD);
                }
                self.say_ready(false);
                if !self.behaviour.hold {
                    self.index();
                }
            }
            "exit" if !self.behaviour.stays => std::process::exit(0),
            "workspace/didChangeWatchedFiles" if self.behaviour.kind == Kind::Gopls => {
                self.late.push(params.clone());
            }
            "workspace/didChangeWatchedFiles" => self.changed(params),
            "textDocument/didOpen" => {
                let document = &params["textDocument"];
                let path = self.relative(&document["uri"]);
                assert_eq!(document["version"], 1);
                let text = document["text"].as_str().unwrap().to_owned();
                self.keep_old(&path, &text);
                assert!(
                    self.open.insert(path.clone(), text).is_none(),
                    "{path} is open"
                );
                self.push(&path);
                if self.behaviour.lazy && !self.read {
                    self.loads.get_or_insert_with(|| Instant::now() + LOAD);
                }
            }
            "textDocument/didChange" => {
                let path = self.relative(&params["textDocument"]["uri"]);
                let before = self.open.get(&path);
                let before = before.unwrap_or_else(|| panic!("{path} is not open"));
                let change = &params["contentChanges"][0];
                if let Some(text) = self.edited(before, change) {
                    self.keep_old(&path, &text);
                    self.open.insert(path.clone(), text);
                    self.push(&path);
                }
            }
            "textDocument/didSave" if self.behaviour.diagnostics == "save" => {
                for path in self.open.keys().cloned().collect::<Vec<_>>() {
                    if self.pushed[&path] != self.problems(&path).len() {
                        self.push(&path);
                    }
                }
            }
            "workspace/didChangeConfiguration" => self.settings = params["settings"].clone(),
            "textDocument/didClose" => {
                let path = self.relative(&params["textDocument"]["uri"]);
                assert!(self.open.remove(&path).is_some(), "{path} is not open");
            }
            "rust-analyzer/runFlycheck" => {
                self.due = true;
                if !self.behaviour.holds.contains(&"begin".to_owned()) {
                    self.begin_check();
                }
            }
            // The real one refuses it with parameters.
            "rust-analyzer/cancelFlycheck" if params.is_null() => {
                self.due = false;
                self.end_check(false);
            }
            _ => {}
        }
    }

    /// A document with the text `before` after an edit, if it takes it.
    fn edited(&self, before: &str, change: &Value) -> Option<String> {
        let text = change["text"].as_str().unwrap();
        let sync = &self.behaviour.sync;
        match sync.as_u64().or(sync["change"].as_u64()) {
            Some(0) => None,
            Some(2) => {
                let place = |position: &Value| {
                    let line = position["line"].as_u64()? as usize;
                    let character = position["character"].as_u64()? as usize;
                    let start: usize = before.split_inclusive('\n').take(line).map(str::len).sum();
                    let bytes = before[start..].char_indices().map(|(at, _)| start + at);
                    let mut bytes = bytes.chain([before.len()]);
                    bytes.find(|at| self.units(&before[start..*at]) == character)
                };
                let range = &change["range"];
                let start = place(&range["start"])?;
                let end = place(&range["end"])?;
                Some([&before[..start], text, &before[end..]].concat())
            }
            _ => Some(text.to_owned()),
        }
    }

    /// The files the client says have changed.
    fn changed(&mut self, params: &Value) {
        let mut structure = false;
        if self.behaviour.stale {
            return;
        }
        for change in params["changes"].as_array().unwrap() {
            let path = self.relative(&change["uri"]);
            structure |= change["type"] != 2 || path.ends_with("Cargo.toml");
            if path == "vendor/modules.txt" && self.read {
                self.index();
            }
            // Before it has read the project, a change is nothing to it.
            if !self.read {
                continue;
            }
            if change["type"] == 3 {
                self.disk.remove(&path);
                self.unknown.remove(&path);
            } else if let Some(text) = read(&self.root.join(&path)) {
                self.keep_old(&path, &text);
                if self.disk.insert(path.clone(), text).is_none() {
                    self.unknown.insert(path);
                }
            }
        }
        if structure && self.read && self.behaviour.kind == Kind::RustAnalyzer {
            self.say_ready(false);
            self.loads = Some(Instant::now() + LOAD);
        }
    }

    /// Read everything.
    fn index(&mut self) {
        let mut dirs = vec![self.root.clone()];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    dirs.push(path);
                } else if let Some(text) = read(&path) {
                    let path = slashes(path.strip_prefix(&self.root).unwrap());
                    if self.behaviour.kind == Kind::Gopls && path.contains("testdata/") {
                        self.unknown.insert(path.clone());
                    }
                    self.disk.insert(path, text);
                }
            }
        }
        self.read = true;
        self.report(&json!({"event": "read"}));
        self.say_ready(true);
        self.answer_waiting();
    }

    /// Whether a manifest names what is not there, so that no project could be loaded.
    fn has_nothing(&self) -> bool {
        let mut files = self.disk.iter();
        files.any(|(path, text)| path.ends_with(".toml") && text.contains("gone"))
            && !self.disk.contains_key("cache/gone.go")
    }

    fn say_ready(&mut self, ready: bool) {
        match (self.behaviour.kind, self.behaviour.ready.as_str()) {
            (Kind::RustAnalyzer, _) | (_, "status") => {
                let trouble = match self.has_nothing() {
                    true => "gone is missing",
                    false => &self.behaviour.trouble,
                };
                let health = if trouble.is_empty() { "ok" } else { "error" };
                let status = json!({"health": health, "message": trouble, "quiescent": ready});
                self.tell("experimental/serverStatus", &status);
            }
            (_, "progress") => self.progress("read", if ready { "end" } else { "begin" }),
            (Kind::Pyright, _) if ready => {
                let files = self.disk.keys().filter(|path| self.has(path)).count();
                let message = match files {
                    0 => "No source files found.".to_owned(),
                    1 => "Found 1 source file".to_owned(),
                    files => format!("Found {files} source files"),
                };
                self.tell("window/logMessage", &json!({"type": 3, "message": message}));
            }
            _ => {}
        }
    }

    fn progress(&mut self, token: &str, kind: &str) {
        self.tell(
            "$/progress",
            &json!({"token": token, "value": {"kind": kind}}),
        );
    }

    fn begin_check(&mut self) {
        if !std::mem::take(&mut self.due) {
            return;
        }
        self.checks = true;
        for number in 0..self.runs() {
            self.progress(&format!("flycheck/{number}"), "begin");
        }
        let holds = &self.behaviour.holds;
        if !holds.contains(&"rust-analyzer/runFlycheck".to_owned()) {
            self.end_check(true);
        }
    }

    fn end_check(&mut self, whole: bool) {
        if !std::mem::take(&mut self.checks) {
            return;
        }
        let files: Vec<String> = self.code().map(|(path, _)| path.clone()).collect();
        for path in files.iter().filter(|_| whole) {
            let mut problems = self.problems(path);
            problems.retain(|problem| !only_seems(problem));
            if self.behaviour.repeats {
                for problem in &mut problems {
                    problem["code"] = "E1".into();
                }
            }
            let params = json!({"uri": self.uri(path), "diagnostics": problems});
            self.tell("textDocument/publishDiagnostics", &params);
        }
        for number in 0..self.runs() {
            self.progress(&format!("flycheck/{number}"), "end");
        }
    }

    /// How many runs of cargo a check has.
    fn runs(&self) -> usize {
        if self.behaviour.one_check {
            1
        } else {
            self.folders.len()
        }
    }

    /// Tell the problems of a document, for a client that cannot ask.
    fn push(&mut self, path: &str) {
        let how = self.behaviour.diagnostics.clone();
        let pushes = ["push", "late", "save", "silent"].contains(&how.as_str());
        if self.behaviour.kind == Kind::Plain && pushes {
            let count = self.problems(path).len();
            let before = self.pushed.insert(path.to_owned(), count);
            if how == "silent" && before.unwrap_or(0) == 0 && count == 0 {
                return;
            }
            let mut params = json!({"uri": self.uri(path), "diagnostics": []});
            if how == "late" {
                self.tell("textDocument/publishDiagnostics", &params);
            }
            params["diagnostics"] = self.problems(path).into();
            self.tell("textDocument/publishDiagnostics", &params);
        }
    }

    fn answer_waiting(&mut self) {
        let waits = matches!(self.behaviour.kind, Kind::Gopls | Kind::TypeScript);
        if waits && !self.read {
            return;
        }
        let held = self.behaviour.holds.clone();
        for message in std::mem::take(&mut self.waiting) {
            let method = message["method"].as_str().unwrap();
            let params = &message["params"];
            let about = match params["arguments"][0].as_str() {
                Some(command) => command.to_owned(),
                None => self.relative(&params["textDocument"]["uri"]),
            };
            let about = format!("{method} {about}");
            let file = params["arguments"][1]["file"].as_str();
            let holds = |held: &String| match held.strip_prefix(&about) {
                Some("") => true,
                Some(end) => file.is_some_and(|file| file.ends_with(&end.replace(' ', "/"))),
                None => held == method,
            };
            if held.iter().any(holds) {
                self.waiting.push(message);
            } else if self.behaviour.modified > 0 && method == "textDocument/references" {
                self.behaviour.modified -= 1;
                // Or that it gave the request up, which it says of some.
                let code = -32801 - i64::from(self.behaviour.modified % 2);
                self.refuse(&message, code, "content modified");
            } else if self.behaviour.lacks.iter().any(|lacks| lacks == method) {
                self.refuse(&message, -32601, &format!("Unhandled method {method}"));
            } else {
                match self.answer(method, &message["params"]) {
                    Ok(result) => self.respond(&message, result),
                    Err(reason) => self.refuse(&message, -32603, &reason),
                }
            }
            if self.behaviour.behind {
                self.old.clear();
            }
        }
    }

    fn answer(&mut self, method: &str, params: &Value) -> Result<Value, String> {
        let path = self.relative(&params["textDocument"]["uri"]);
        let closed = !self.open.contains_key(&path);
        if self.behaviour.kind == Kind::Gopls && self.has_no_package(&path) {
            return Err("no package metadata for file".to_owned());
        }
        match method {
            "textDocument/definition" | "textDocument/references" => {
                if self.behaviour.kind == Kind::TypeScript && closed {
                    return Err("No Project.".to_owned());
                }
                if self.behaviour.kind == Kind::RustAnalyzer && !self.declared(&path) {
                    return Ok(json!([]));
                }
                if self.behaviour.kind == Kind::Pyright && !self.has(&path) {
                    return Ok(Value::Null);
                }
                self.found(method, &path, &params["position"])
            }
            "textDocument/completion" if self.behaviour.kind == Kind::Pyright => {
                let count = self.text(&path).unwrap_or_default().lines().count();
                assert!(params["position"]["line"].as_u64().unwrap() > count as u64);
                let none = json!({"isIncomplete": false, "items": []});
                Ok(if self.has(&path) { none } else { Value::Null })
            }
            "textDocument/documentSymbol" => {
                let text = self.text(&path).ok_or("no such file")?.to_owned();
                let mut symbols: Vec<Value> = Vec::new();
                for (number, line) in text.lines().enumerate() {
                    let Some(name) = line.trim().strip_prefix("def ") else {
                        continue;
                    };
                    let name = name.split(' ').next().unwrap();
                    let place = json!({"line": number, "character": 0});
                    let range = json!({"start": place, "end": place});
                    let symbol = json!({
                        "name": name, "kind": 12, "range": range, "selectionRange": range,
                        "children": [],
                    });
                    match symbols.last_mut().filter(|_| line.starts_with(' ')) {
                        Some(parent) => parent["children"].as_array_mut().unwrap().push(symbol),
                        None => symbols.push(symbol),
                    }
                }
                Ok(symbols.into())
            }
            "workspace/symbol" => {
                match self.behaviour.writes.as_str() {
                    "header" => print!("Content-Length: many\r\n\r\n"),
                    "length" => print!("Content-Length: {}\r\n\r\n", (64 << 20) + 1),
                    "list" => print!("Content-Length: 2\r\n\r\n[]"),
                    "deep" => {
                        let deep = "[".repeat(100_000) + &"]".repeat(100_000);
                        print!("Content-Length: {}\r\n\r\n{deep}", deep.len());
                    }
                    _ => {}
                }
                let _ = std::io::stdout().flush();
                let query = params["query"].as_str().unwrap();
                Ok(self.symbols(
                    query,
                    if self.behaviour.kind == Kind::Gopls {
                        100
                    } else {
                        1000
                    },
                ))
            }
            "textDocument/diagnostic" if self.has_nothing() => Err("file not found".to_owned()),
            "textDocument/diagnostic" => {
                if self.behaviour.kind == Kind::Gopls {
                    self.unknown.remove(&path);
                }
                let items = match self.behaviour.kind {
                    Kind::Pyright if closed => Vec::new(),
                    Kind::RustAnalyzer if self.behaviour.repeats => {
                        let mut problems = self.problems(&path);
                        for problem in &mut problems {
                            problem["message"] = "the same".into();
                            problem["code"] = "E1".into();
                        }
                        problems
                    }
                    // The rest is found by the check.
                    Kind::RustAnalyzer => {
                        let mut problems = self.problems(&path);
                        problems.retain(only_seems);
                        problems
                    }
                    _ => self.problems(&path),
                };
                Ok(json!({"kind": "full", "items": items}))
            }
            "rust-analyzer/reloadWorkspace" => {
                self.say_ready(false);
                self.index();
                Ok(Value::Null)
            }
            "experimental/parentModule" => {
                let parents = self
                    .declared(&path)
                    .then(|| json!({"targetUri": "file:///"}));
                Ok(parents.into_iter().collect())
            }
            "workspace/executeCommand" if self.behaviour.kind == Kind::Gopls => {
                let argument = &params["arguments"][0];
                if params["command"] == "gopls.packages" {
                    let path = self.relative(&argument["Files"][0]);
                    let known = !self.unknown.contains(&path) && !in_vendor(&path);
                    let package =
                        (known && self.beside_package(&path)).then(|| json!({"Path": "m"}));
                    return Ok(json!({ "Packages": package.map(|package| [package]) }));
                }
                if params["command"] == "gopls.diagnose_files" {
                    let files: Vec<String> = self.code().map(|(path, _)| path.clone()).collect();
                    for path in files {
                        let problems = self.problems(&path);
                        let params = json!({"uri": self.uri(&path), "diagnostics": problems});
                        self.tell("textDocument/publishDiagnostics", &params);
                    }
                    return Ok(Value::Null);
                }
                assert_eq!(params["command"], "gopls.list_imports");
                let path = self.relative(&argument["URI"]);
                self.unknown.remove(&path);
                if self.has_no_package(&path) {
                    return Err("no package metadata for file".to_owned());
                }
                Ok(json!({"Imports": []}))
            }
            "workspace/executeCommand" => {
                assert_eq!(params["command"], "typescript.tsserverRequest");
                let command = params["arguments"][0].as_str().unwrap();
                let arguments = &params["arguments"][1];
                let file = arguments["file"].as_str().map(|path| {
                    let path = Path::new(path).strip_prefix(&self.root).unwrap();
                    slashes(path)
                });
                let body = self.command(command, arguments, file.as_deref())?;
                Ok(json!({"success": true, "body": body}))
            }
            other => Err(format!("{other} is not known")),
        }
    }

    /// Where the word at `at` in the file `path` is defined, or everywhere it is.
    fn found(&mut self, method: &str, path: &str, at: &Value) -> Result<Value, String> {
        if let Some(project) = self.project(path) {
            self.update(&project);
        }
        let line = at["line"].as_u64().unwrap() as usize;
        let character = at["character"].as_u64().unwrap() as usize;
        let text = self.text(path).ok_or("no such file")?;
        let line = text.lines().nth(line).ok_or("no such line")?;
        let word = words(line)
            .find(|(start, word)| {
                let start = self.units(&line[..*start]);
                (start..start + self.units(word)).contains(&character)
            })
            .map(|(_, word)| word.to_owned())
            .ok_or("nothing there")?;
        let all = method == "textDocument/references";
        let from = format!("{path}:{}", at["line"].as_u64().unwrap() + 1);
        if let Some((path, line)) = self.behaviour.leads.get(&from).filter(|_| !all).map(|to| {
            let (path, line) = to.split_once(':').unwrap();
            (path.to_owned(), line.parse::<usize>().unwrap() - 1)
        }) {
            let text = self.text(&path).unwrap().lines().nth(line).unwrap();
            let end = 4 + words(text).nth(1).unwrap().1.len();
            let place = Place {
                path,
                line,
                start: 4,
                end,
            };
            return Ok(json!([self.location(&place)]));
        }
        let zero = json!({"line": 4, "character": 0});
        let range = json!({"start": zero, "end": zero});
        let outside = json!({"uri": "file:///outside/std.toy", "range": range});
        if word == "std" {
            return Ok(outside);
        }
        // `rust-analyzer` counts only the uses of the name that is defined, whichever it is asked
        // about.
        let alone = self.mentions(&word, |defines| defines).is_empty();
        let word = match all && alone && self.behaviour.kind == Kind::RustAnalyzer {
            true => {
                let lines = self.code().flat_map(|(_, text)| text.lines());
                let mut names = lines.filter_map(|line| line.strip_prefix("def "));
                let names = names.find(|names| names.split(' ').any(|name| name == word));
                let first = names.and_then(|names| names.split(' ').next());
                first.map_or(word, str::to_owned)
            }
            false => word,
        };
        let mut found = self.mentions(&word, |defines| all || defines);
        if all && word == "default" {
            // `import a from b` is one of the default export of the file `b`.
            let file = path.split('.').next().unwrap();
            let end = format!(" from \"{file}\"");
            let mut lines = self.code().flat_map(|(_, text)| text.lines());
            let import = lines.find(|line| line.starts_with("import ") && line.ends_with(&end));
            let name = import.and_then(|line| line.split([' ', ',']).nth(1));
            found.extend(name.map_or(Vec::new(), |name| self.mentions(name, |_| true)));
        }
        if !all {
            // `def a b` defines `a`, and `b` stands for it. `std` is not one of its files. What
            // `export default b` stands for has no name.
            let mut others = self.mentions(&word, |defines| !defines);
            others.retain_mut(|place| {
                let line = self.text(&place.path).unwrap().lines().nth(place.line);
                let line = line.unwrap();
                (place.start, place.end) = match line.strip_prefix("def ") {
                    Some(names) => (4, 4 + self.units(names.split(' ').next().unwrap())),
                    None => (0, self.units(line)),
                };
                place.start == 4 || line.starts_with("export default ")
            });
            found.extend(others);
        }
        let location = |place: &Place| {
            let line = self.text(&place.path).unwrap().lines().nth(place.line);
            match !all && line.unwrap().starts_with("def std ") {
                true => outside.clone(),
                false => self.location(place),
            }
        };
        Ok(found.iter().map(location).collect())
    }

    /// A command of the TypeScript server.
    fn command(
        &mut self,
        name: &str,
        arguments: &Value,
        file: Option<&str>,
    ) -> Result<Value, String> {
        if let Some(file) = file {
            if self
                .project(file)
                .is_none_or(|project| !self.loaded(&project))
            {
                return Err("No Project.".to_owned());
            }
        }
        let place = |item: &Value, end: &str| {
            let at = &item["range"][end];
            let (line, offset) = (
                at["line"].as_u64().unwrap(),
                at["character"].as_u64().unwrap(),
            );
            json!({"line": line + 1, "offset": offset + 1})
        };
        match name {
            "projectInfo" => {
                let project = self.project(file.unwrap());
                self.update(project.as_deref().unwrap());
                let files = self
                    .code()
                    .filter(|(path, _)| self.project(path) == project);
                let files = files.map(|(path, _)| format!("{}/{path}", slashes(&self.root)));
                Ok(json!({
                    "fileNames": files.collect::<Vec<_>>(),
                    "languageServiceDisabled": self.behaviour.disabled,
                }))
            }
            "navto" => {
                let found = self.symbols(arguments["searchValue"].as_str().unwrap(), 1000);
                let item = |item: &Value| {
                    json!({
                        "name": item["name"], "kind": "function",
                        "file": format!("{}/{}", slashes(&self.root), self.relative(&item["location"]["uri"])),
                        "start": place(&item["location"], "start"), "end": place(&item["location"], "end"),
                    })
                };
                Ok(found.as_array().unwrap().iter().map(item).collect())
            }
            "references" | "definition" => {
                let number = |name: &str| arguments[name].as_u64().unwrap() - 1;
                let at = json!({"line": number("line"), "character": number("offset")});
                let found = self.found(&format!("textDocument/{name}"), file.unwrap(), &at)?;
                let item = |item: &Value| {
                    let file = self.relative(&item["uri"]);
                    json!({
                        "file": format!("{}/{file}", slashes(&self.root)),
                        "start": place(item, "start"), "end": place(item, "end"),
                    })
                };
                let found = found.as_array().map_or(&[][..], Vec::as_slice);
                let found: Vec<Value> = found.iter().map(item).collect();
                Ok(match name {
                    "references" => json!({ "refs": found }),
                    _ => found.into(),
                })
            }
            "syntacticDiagnosticsSync" => Ok(json!([])),
            "semanticDiagnosticsSync" => {
                let item = |item: Value| {
                    let category = ["error", "warning", "", "suggestion"];
                    let severity = item["severity"].as_u64().unwrap() as usize;
                    json!({
                        "message": item["message"], "category": category[severity - 1],
                        "start": place(&item, "start"), "end": place(&item, "end"), "code": 1,
                    })
                };
                // What a file uses is in its project too, as it is now.
                let old = std::mem::take(&mut self.old);
                let problems = self.problems(file.unwrap());
                self.old = old;
                Ok(problems.into_iter().map(item).collect())
            }
            other => Err(format!("{other} is not known")),
        }
    }

    // ------------------------------------------------------------------------------------
    // What it has read

    fn text(&self, path: &str) -> Option<&str> {
        let text = self.old.get(path).or_else(|| self.open.get(path));
        text.or_else(|| self.disk.get(path)).map(String::as_str)
    }

    /// Before the file `path` has the text `new`.
    fn keep_old(&mut self, path: &str, new: &str) {
        let behaviour = &self.behaviour;
        if behaviour.kind == Kind::TypeScript || behaviour.behind || behaviour.stale {
            if let Some(old) = self.text(path).filter(|old| *old != new) {
                self.old.insert(path.to_owned(), old.to_owned());
            }
        }
    }

    /// Take what has changed in the project `project`.
    fn update(&mut self, project: &str) {
        let mut old = std::mem::take(&mut self.old);
        old.retain(|path, _| self.project(path).as_deref() != Some(project));
        self.old = old;
    }

    /// The directory of the nearest `tsconfig.json` that includes the file, else the file is a
    /// project of its own. `only DIR`: the other files are not included.
    fn project(&self, path: &str) -> Option<String> {
        let mut dir = path;
        loop {
            dir = dir.rsplit_once('/').map_or("", |(dir, _)| dir);
            let slash = if dir.is_empty() { "" } else { "/" };
            if let Some(config) = self.disk.get(&[dir, "tsconfig.json"].join(slash)) {
                let only = config.strip_prefix("only ");
                if only.is_none_or(|only| path.starts_with(&format!("{dir}{slash}{only}/"))) {
                    return Some(dir.to_owned());
                }
            }
            if dir.is_empty() {
                // All that are open without a configuration are in one.
                return self.open.contains_key(path).then(|| "*".to_owned());
            }
        }
    }

    fn loaded(&self, project: &str) -> bool {
        let mut open = self.open.keys();
        open.any(|path| self.project(path).as_deref() == Some(project))
    }

    /// Whether the package of a Rust file says that the file is part of it.
    fn declared(&self, path: &str) -> bool {
        if self.has_nothing() {
            return false;
        }
        let stem = Path::new(path).file_stem().unwrap().to_str().unwrap();
        stem == "lib"
            || self
                .disk
                .keys()
                .any(|other| self.text(other).unwrap().contains(&format!("mod {stem};")))
    }

    /// Whether the build leaves the Go file `path` out.
    fn excluded(&self, path: &str) -> bool {
        let text = self.text(path).unwrap_or_default();
        text.starts_with("//go:build")
    }

    /// Whether a package is in the directory of the Go file `path`.
    fn beside_package(&self, path: &str) -> bool {
        let dir = |path: &str| path.rsplit_once('/').map(|(dir, _)| dir.to_owned());
        let mut files = self.disk.keys().chain(self.open.keys());
        files
            .any(|other| other.ends_with(".go") && dir(other) == dir(path) && !self.excluded(other))
    }

    /// A Go file that is left out is refused, except that one without a package beside it is taken
    /// for a package of its own.
    fn has_no_package(&self, path: &str) -> bool {
        self.excluded(path) && self.beside_package(path)
    }

    /// Whether the code of the file `path` is in answers.
    fn has(&self, path: &str) -> bool {
        let extensions = [".toy", ".rs", ".go", ".py", ".ts"];
        if !extensions.iter().any(|extension| path.ends_with(extension)) {
            return false;
        }
        let in_folder = |manifest: &str| {
            self.folders.iter().any(|dir| {
                let inside = dir.is_empty() || path.starts_with(&format!("{dir}/"));
                let manifest = [dir, manifest].join(if dir.is_empty() { "" } else { "/" });
                inside && self.disk.contains_key(&manifest)
            })
        };
        match self.behaviour.kind {
            Kind::Plain => true,
            Kind::Pyright => self.open.contains_key(path) || self.is_source(path),
            Kind::RustAnalyzer => {
                in_folder("Cargo.toml") && self.declared(path) && !self.unknown.contains(path)
            }
            Kind::Gopls => {
                in_folder("go.mod")
                    && !self.excluded(path)
                    && !self.unknown.contains(path)
                    && !in_vendor(path)
            }
            Kind::TypeScript => self
                .project(path)
                .is_some_and(|project| self.loaded(&project)),
        }
    }

    /// Whether the configuration of a Python project includes the file `path`. `only DIR`: the
    /// others are not included.
    fn is_source(&self, path: &str) -> bool {
        let only = self.disk.get("pyproject.toml");
        let only = only.and_then(|text| text.strip_prefix("only "));
        only.is_none_or(|dir| path.starts_with(&format!("{dir}/")))
    }

    fn code(&self) -> impl Iterator<Item = (&String, &str)> {
        let paths: BTreeSet<&String> = self.disk.keys().chain(self.open.keys()).collect();
        let paths = paths.into_iter().filter(|path| self.has(path));
        paths.map(|path| (path, self.text(path).unwrap()))
    }

    /// The mentions of `word`; `wanted` is asked with whether it is a declaration.
    fn mentions(&self, word: &str, wanted: impl Fn(bool) -> bool) -> Vec<Place> {
        let mut found = Vec::new();
        for (path, text) in self.code() {
            // What is behind `other::` has the name too, but is something else.
            let lines = text.lines().enumerate();
            let about = |line: &str| !line.starts_with('#') && !line.contains("other::");
            for (number, line) in lines.filter(|(_, line)| about(line)) {
                let mut before = "";
                for (at, here) in words(line) {
                    if here == word && wanted(before == "def") {
                        found.push(Place {
                            path: path.clone(),
                            line: number,
                            start: self.units(&line[..at]),
                            end: self.units(&line[..at + here.len()]),
                        });
                    }
                    before = here;
                }
            }
        }
        found
    }

    /// The declared names that resemble `query`: real servers are generous too.
    fn symbols(&self, query: &str, limit: usize) -> Value {
        let mut found = Vec::new();
        let leaves_out = |path: &str, line: &str| match self.behaviour.kind {
            Kind::RustAnalyzer => line.starts_with(' '),
            Kind::Pyright => !self.is_source(path),
            _ => false,
        };
        for (path, text) in self.code() {
            let lines = text.lines().enumerate();
            for (number, line) in lines.filter(|(_, line)| !leaves_out(path, line)) {
                let Some(name) = line.trim().strip_prefix("def ") else {
                    continue;
                };
                let name = name.split(' ').next().unwrap();
                if name.to_lowercase().contains(&query[..1]) {
                    let place = Place {
                        path: path.clone(),
                        line: number,
                        start: 0,
                        end: 0,
                    };
                    found
                        .push(json!({"name": name, "kind": 12, "location": self.location(&place)}));
                }
            }
        }
        found.truncate(limit);
        found.into()
    }

    fn problems(&self, path: &str) -> Vec<Value> {
        let mut found = Vec::new();
        for (number, line) in self.text(path).unwrap_or_default().lines().enumerate() {
            let mut before = "";
            for (at, word) in words(line) {
                let problem = match (before, word) {
                    ("use", name) if self.mentions(name, |defines| defines).is_empty() => {
                        Some((1, format!("{name} is not declared")))
                    }
                    (_, "warn") if self.settings["toy"]["calm"] == true => None,
                    (_, "warn") => Some((2, "a warning".to_owned())),
                    (_, "hint") => Some((4, "a hint".to_owned())),
                    (_, "seems") => Some((1, "seems wrong".to_owned())),
                    (_, "lacks") => Some((1, format!("lacks:{}", "\n- field".repeat(200)))),
                    (_, "looks") => Some((2, "seems odd".to_owned())),
                    _ => None,
                };
                if let Some((severity, message)) = problem {
                    let place = json!({"line": number, "character": self.units(&line[..at])});
                    let mut problem = json!({
                        "severity": severity, "message": message, "source": "toy",
                        "range": {"start": place, "end": place},
                    });
                    // It stands for what is missing until it is installed.
                    if word == "gone" {
                        problem["code"] = "BrokenImport".into();
                    }
                    found.push(problem);
                }
                before = word;
            }
        }
        found
    }

    // ------------------------------------------------------------------------------------
    // The protocol

    /// How long `text` is in the units of the positions.
    fn units(&self, text: &str) -> usize {
        if self.behaviour.utf8 {
            text.len()
        } else {
            text.encode_utf16().count()
        }
    }

    fn uri(&self, path: &str) -> String {
        let root = slashes(&self.root);
        // As some servers do, it writes more in the long form than it has to.
        let path = path.replace('-', "%2D");
        format!(
            "file://{}{root}/{path}",
            if root.starts_with('/') { "" } else { "/" }
        )
    }

    fn relative(&self, uri: &Value) -> String {
        let Some(uri) = uri.as_str() else {
            return String::new();
        };
        let mut bytes = Vec::new();
        let mut rest = uri.strip_prefix("file://").unwrap().bytes();
        while let Some(byte) = rest.next() {
            bytes.push(if byte == b'%' {
                let digits = [rest.next().unwrap(), rest.next().unwrap()];
                u8::from_str_radix(std::str::from_utf8(&digits).unwrap(), 16).unwrap()
            } else {
                byte
            });
        }
        let path = String::from_utf8(bytes).unwrap();
        let root = slashes(&self.root);
        // `/c:/x` on Windows.
        let path = if root.starts_with('/') {
            &path[..]
        } else {
            &path[1..]
        };
        assert_eq!(path[..root.len()].to_lowercase(), root.to_lowercase());
        path[root.len()..].trim_matches('/').to_owned()
    }

    fn location(&self, place: &Place) -> Value {
        json!({
            "uri": self.uri(&place.path),
            "range": {
                "start": {"line": place.line, "character": place.start},
                "end": {"line": place.line, "character": place.end},
            },
        })
    }

    fn respond(&mut self, request: &Value, result: Value) {
        self.write(&json!({"id": request["id"], "result": result}));
    }

    fn refuse(&mut self, request: &Value, code: i64, message: &str) {
        self.write(&json!({"id": request["id"], "error": {"code": code, "message": message}}));
    }

    fn tell(&mut self, method: &str, params: &Value) {
        self.write(&json!({"method": method, "params": params}));
    }

    fn write(&mut self, message: &Value) {
        let mut message = message.clone();
        message["jsonrpc"] = "2.0".into();
        let message = message.to_string();
        let mut output = std::io::stdout().lock();
        let _ = write!(output, "Content-Length: {}\r\n\r\n{message}", message.len());
        let _ = output.flush();
    }
}

/// The words of a line and where they start.
fn words(line: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut at = 0;
    line.split(|letter: char| !(letter.is_alphanumeric() || letter == '_'))
        .map(move |word| {
            let start = at;
            // Every separator is one character, of any length.
            at += word.len();
            at += line[at..].chars().next().map_or(0, char::len_utf8);
            (start, word)
        })
        .filter(|(_, word)| !word.is_empty())
}

/// What is not UTF-8 in a file is something else to it, as to most servers.
fn read(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn slashes(path: &Path) -> String {
    path.to_str().unwrap().replace('\\', "/")
}

fn read_messages(sender: Sender<Input>, gate: Arc<Mutex<()>>) {
    std::thread::spawn(move || {
        let mut input = BufReader::new(std::io::stdin());
        loop {
            drop(gate.lock());
            let mut length = 0;
            loop {
                let mut line = String::new();
                if input.read_line(&mut line).unwrap_or(0) == 0 {
                    let _ = sender.send(Input::End);
                    return;
                }
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.strip_prefix("Content-Length: ") {
                    length = value.trim().parse().unwrap();
                }
            }
            let mut message = vec![0; length];
            input.read_exact(&mut message).unwrap();
            let message = serde_json::from_slice(&message).unwrap();
            if sender.send(Input::Message(message)).is_err() {
                return;
            }
        }
    });
}

fn read_orders(sender: Sender<Input>, test: TcpStream) {
    std::thread::spawn(move || {
        for line in BufReader::new(test).lines() {
            let Ok(line) = line else { return };
            let _ = sender.send(Input::Told(serde_json::from_str(&line).unwrap()));
        }
    });
}
