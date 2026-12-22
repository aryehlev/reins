//! Running one scenario: its files, its runtime (or fake runtime, or raw channel), its host and
//! its steps; over the scenario's own transport, or over HTTP (protocol section 11, [`crate::http`]).

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::http::{self, Bridge, Principal, RemoteWorker, Server};
use crate::mutant::{Mutated, Mutation};
use crate::pattern::{self, Vars};
use crate::peer::{lock, negotiate, CallError, Host, Peer};

/// How long a waiting step waits when it names no `timeout_ms`.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

/// How long the runtime has to exit after its input ended.
const EXIT_TIMEOUT: Duration = Duration::from_secs(10);

/// Run a scenario over its own transport, or over HTTP when `over_http`: `Ok` when it passed,
/// the first problem otherwise.
pub fn run(scenario: &Value, runtime: &Path, over_http: bool) -> Result<(), String> {
    run_with(scenario, runtime, None, over_http)
}

/// Run a scenario against `runtime` whose output passes through `mutation` (a deliberately
/// broken runtime, see [`crate::mutant`]).
pub fn run_mutated(
    scenario: &Value,
    runtime: &Path,
    mutation: Option<Mutation>,
) -> Result<(), String> {
    run_with(scenario, runtime, mutation, false)
}

fn run_with(
    scenario: &Value,
    runtime: &Path,
    mutation: Option<Mutation>,
    over_http: bool,
) -> Result<(), String> {
    let tmp = tempfile::tempdir().map_err(|error| format!("a scratch directory: {error}"))?;
    let root = canonical(tmp.path()).map_err(|error| format!("the scratch directory: {error}"))?;
    let values = placeholders(scenario, &root)?;
    let scenario = substitute(scenario, &values);
    if let Some(missing) = missing_program(&scenario, &values) {
        return Err(missing);
    }
    for (path, content) in scenario["files"].as_object().cloned().unwrap_or_default() {
        let target = root.join(&path);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|error| format!("{path}: {error}"))?;
        }
        let content = content.as_str().unwrap_or_default();
        std::fs::write(&target, content).map_err(|error| format!("{path}: {error}"))?;
    }
    let args: Vec<String> = scenario["runtime"]["args"]
        .as_array()
        .map(|list| {
            list.iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let http_lease_ms = scenario["runtime"]["http_lease_ms"].as_u64();
    let host = Arc::new(Host::new(
        scenario.get("host").cloned().unwrap_or(json!({})),
    ));
    let mut runner = Runner {
        tmp: root,
        runtime: runtime.to_owned(),
        mutation,
        args,
        http_lease_ms,
        host,
        vars: Vars::new(),
        conn: None,
        raw: None,
        fake: None,
        http: over_http.then(|| Http {
            remote: scenario["remote_workers"]
                .as_object()
                .cloned()
                .unwrap_or_default(),
            server: None,
            principals: HashMap::new(),
            workers: Vec::new(),
        }),
        background: HashMap::new(),
    };
    let outcome = runner.play(&scenario);
    let closing = runner.finish();
    outcome?;
    closing?;
    match runner.host.problems().first() {
        Some(problem) => Err(problem.clone()),
        None => Ok(()),
    }
}

/// `path` without links. On Windows also without the `\\?\` prefix, which Go's file patterns do not
/// understand and which takes the `/` of the scenarios' paths literally.
fn canonical(path: &Path) -> std::io::Result<PathBuf> {
    Ok(reins_tools::path::for_programs(&path.canonicalize()?))
}

/// The values of the placeholders a scenario uses: `{tmp}` (the scenario directory), `{repo}`
/// (the repository's root), the interpreters `{python}` and `{node}`, looked up on `PATH` only
/// when the scenario names them, and `{gobin}`, the Go test workers, built the first time a
/// scenario names it ([`go_test_workers`]).
fn placeholders(scenario: &Value, tmp: &Path) -> Result<Vec<(&'static str, String)>, String> {
    let text = scenario.to_string();
    let mut values = vec![("{tmp}", tmp.to_string_lossy().into_owned())];
    let repo = canonical(
        crate::conformance_dir()
            .parent()
            .expect("conformance/ is inside the repository"),
    )
    .map_err(|error| format!("the repository's root: {error}"))?;
    values.push(("{repo}", repo.to_string_lossy().into_owned()));
    for (placeholder, program, what) in [
        ("{python}", "python3", "a Python 3.10 or later"),
        ("{node}", "node", "a Node.js 22.18 or later"),
    ] {
        if text.contains(placeholder) {
            let found = on_path(program).ok_or_else(|| {
                format!("the scenario needs {what} for {placeholder}, and there is no {program} on PATH")
            })?;
            values.push((placeholder, found.to_string_lossy().into_owned()));
        }
    }
    if text.contains("{gobin}") {
        let dir = go_test_workers(&repo)?;
        values.push(("{gobin}", dir.to_string_lossy().into_owned()));
    }
    Ok(values)
}

/// The directory of the Go test workers (`controller`, `texttool` and `remote`, with the
/// executable suffix of the platform), built once per runner process with
/// `go -C <repo>/bindings/go build -o <dir>/ ./worker/internal/testworkers/...` by the `go` on
/// `PATH`. The directory is `conformance-gobin-<process ID>` in cargo's scratch directory for
/// tests; those of earlier runs, last changed more than [`GOBIN_STALE`] ago, are removed (one of
/// a runner that is still running is left alone). A build that fails fails every scenario that
/// names `{gobin}`, with what `go` said.
fn go_test_workers(repo: &Path) -> Result<PathBuf, String> {
    static BUILT: std::sync::OnceLock<Result<PathBuf, String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| {
            let scratch = Path::new(env!("CARGO_TARGET_TMPDIR"));
            let name = format!("conformance-gobin-{}", std::process::id());
            if let Ok(entries) = std::fs::read_dir(scratch) {
                for entry in entries.flatten() {
                    let other = entry.file_name().to_string_lossy().into_owned();
                    let stale = entry
                        .metadata()
                        .and_then(|metadata| metadata.modified())
                        .ok()
                        .and_then(|modified| modified.elapsed().ok())
                        .is_some_and(|age| age > GOBIN_STALE);
                    if other.starts_with("conformance-gobin-") && other != name && stale {
                        let _ = std::fs::remove_dir_all(entry.path());
                    }
                }
            }
            let go = on_path("go").ok_or(
                "the scenario needs a Go toolchain for {gobin}, and there is no go on PATH",
            )?;
            let dir = scratch.join(name);
            build_go_mains(
                &go,
                &repo.join("bindings/go"),
                "./worker/internal/testworkers/...",
                &dir,
            )
            .map_err(|problem| format!("{{gobin}}: {problem}"))?;
            Ok(dir)
        })
        .clone()
}

/// How old the directory of the Go test workers of another runner process must be to be removed.
const GOBIN_STALE: Duration = Duration::from_secs(3600);

/// Build the main packages `pattern` of the Go module in `module` with `go` into `dir`, which is
/// emptied first: one executable per package, named after its directory.
fn build_go_mains(go: &Path, module: &Path, pattern: &str, dir: &Path) -> Result<(), String> {
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).map_err(|error| format!("{}: {error}", dir.display()))?;
    // A trailing separator makes `-o` a directory for every package of the pattern.
    let mut target = dir.to_string_lossy().into_owned();
    target.push(std::path::MAIN_SEPARATOR);
    let output = Command::new(go)
        .arg("-C")
        .arg(module)
        .args(["build", "-o", &target, pattern])
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("running go: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "go build of the Go test workers failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(())
}

/// `program` (on Windows `program.exe`) on `PATH`, as an absolute path.
fn on_path(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let program = &format!("{program}{}", std::env::consts::EXE_SUFFIX);
    std::env::split_paths(&path)
        .map(|dir| dir.join(program))
        .find(|candidate| candidate.is_file())
}

/// The programs and scripts that workers of the scenario run from the repository (`{repo}`) or
/// from the Go test workers (`{gobin}`) and that do not exist, as the problem to report (named
/// with their placeholder): without them the workers would only fail their handshakes. The
/// commands are those of `remote_workers` and of the `config.workers` of every step.
fn missing_program(scenario: &Value, placeholders: &[(&str, String)]) -> Option<String> {
    let mut roots: Vec<(&str, &str)> = placeholders
        .iter()
        .filter(|(placeholder, _)| matches!(*placeholder, "{repo}" | "{gobin}"))
        .map(|(placeholder, value)| (*placeholder, value.as_str()))
        .collect();
    // `{gobin}` is inside the repository (cargo's scratch directory): the longer root first.
    roots.sort_by_key(|(_, root)| std::cmp::Reverse(root.len()));
    let mut commands: Vec<&Value> = scenario["remote_workers"]
        .as_object()
        .into_iter()
        .flat_map(|workers| workers.values())
        .map(|worker| &worker["command"])
        .collect();
    for step in scenario["steps"].as_array().into_iter().flatten() {
        commands.extend(
            step["config"]["workers"]
                .as_object()
                .into_iter()
                .flat_map(|workers| workers.values())
                .map(|worker| &worker["command"]),
        );
    }
    let mut missing: Vec<String> = Vec::new();
    for word in commands
        .into_iter()
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(Value::as_str)
    {
        let Some((placeholder, rest)) = roots
            .iter()
            .find_map(|(placeholder, root)| Some((*placeholder, word.strip_prefix(root)?)))
        else {
            continue;
        };
        let named = format!("{placeholder}{rest}");
        let found = Path::new(word).exists()
            || (cfg!(windows) && Path::new(&format!("{word}.exe")).exists());
        if !found && !missing.contains(&named) {
            missing.push(named);
        }
    }
    (!missing.is_empty()).then(|| {
        format!(
            "the scenario's workers run programs that do not exist: {}",
            missing.join(", ")
        )
    })
}

/// Replace the placeholders in every string.
fn substitute(value: &Value, placeholders: &[(&str, String)]) -> Value {
    match value {
        Value::String(text) => {
            let mut text = text.clone();
            for (placeholder, replacement) in placeholders {
                text = text.replace(placeholder, replacement);
            }
            Value::String(text)
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| substitute(item, placeholders))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, item)| (key.clone(), substitute(item, placeholders)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// A runtime process the host is connected to.
struct Conn {
    peer: Arc<Peer>,
    child: Option<Child>,
    stderr: Arc<Mutex<Vec<u8>>>,
    hello: Value,
    negotiated: Vec<String>,
    /// Over HTTP: what connects the peer to the endpoint.
    bridge: Option<Bridge>,
}

/// A scenario played over HTTP: the runtime serving the endpoint, the connections of the other
/// principals and the remote worker processes.
struct Http {
    /// The scenario's `remote_workers`.
    remote: Map<String, Value>,
    server: Option<Server>,
    /// By the scenario's name for the principal (a step's `principal`).
    principals: HashMap<String, Conn>,
    workers: Vec<RemoteWorker>,
}

/// The endpoint's principals other than the host, by the scenario's name for them (`unknown`
/// has none: its token is in no settings).
const PRINCIPALS: [(&str, &str); 4] = [
    ("restricted", "conformance-restricted"),
    ("limited", "conformance-limited"),
    ("tenant", "conformance-tenant"),
    ("unknown", ""),
];

/// The fake runtime of transport `fake`.
struct Fake {
    writer: Arc<Mutex<Option<std::io::PipeWriter>>>,
    state: Arc<(Mutex<FakeState>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

#[derive(Clone, PartialEq)]
enum FakeState {
    Playing,
    Done,
    Failed(String),
}

/// A runtime process the runner writes raw lines to.
struct Raw {
    child: Child,
    stdin: Option<ChildStdin>,
    /// Set once a write found the runtime no longer reading (see the step `send`).
    input_broken: bool,
    lines: mpsc::Receiver<RawItem>,
    buffer: VecDeque<Value>,
    eof: bool,
    stderr: Arc<Mutex<Vec<u8>>>,
}

enum RawItem {
    Message(Value),
    Malformed(String),
    End,
}

struct Runner {
    tmp: PathBuf,
    runtime: PathBuf,
    /// Applied to the runtime's output (not to a fake runtime's).
    mutation: Option<Mutation>,
    args: Vec<String>,
    /// The setting `http.lease_ms`, over HTTP; the runtime's default when the scenario has none.
    http_lease_ms: Option<u64>,
    host: Arc<Host>,
    vars: Vars,
    conn: Option<Conn>,
    raw: Option<Raw>,
    fake: Option<Fake>,
    /// Set when the scenario is played over HTTP.
    http: Option<Http>,
    /// The subscriptions of `subscribe` steps with `background`: the peer and the subscription.
    background: HashMap<String, (Arc<Peer>, String)>,
}

fn collect_stderr(stream: impl Read + Send + 'static) -> Arc<Mutex<Vec<u8>>> {
    let buffer: Arc<Mutex<Vec<u8>>> = Arc::default();
    std::thread::spawn({
        let buffer = buffer.clone();
        move || {
            let mut stream = stream;
            let mut chunk = [0u8; 4096];
            while let Ok(count) = stream.read(&mut chunk) {
                if count == 0 {
                    break;
                }
                lock(&buffer).extend_from_slice(&chunk[..count]);
            }
        }
    });
    buffer
}

fn tail(buffer: &Arc<Mutex<Vec<u8>>>) -> String {
    let bytes = lock(buffer);
    let text = String::from_utf8_lossy(&bytes);
    let start = text.len().saturating_sub(2000);
    let start = (start..text.len())
        .find(|index| text.is_char_boundary(*index))
        .unwrap_or(0);
    text[start..].trim().to_owned()
}

/// Wait for a child to exit, killing it after `timeout`. The exit code, or None when it was
/// killed by a signal.
fn wait_exit(child: &mut Child, timeout: Duration) -> Result<Option<i32>, String> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status.code()),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "the runtime did not exit within {} ms and was killed",
                    timeout.as_millis()
                ));
            }
            Err(error) => return Err(format!("waiting for the runtime: {error}")),
        }
    }
}

fn timeout_of(step: &Value) -> Duration {
    step["timeout_ms"]
        .as_u64()
        .map(Duration::from_millis)
        .unwrap_or(DEFAULT_TIMEOUT)
}

fn optional(params: &mut Value, step: &Value, members: &[&str]) {
    for member in members {
        if let Some(value) = step.get(*member) {
            params[*member] = value.clone();
        }
    }
}

/// The outcome of a step: the result, or the error object the runtime answered with. A failure
/// of the runner (a broken connection, a timeout) is the outer error.
type StepOutcome = Result<Result<Value, Value>, String>;

fn outcome_of(result: Result<Value, CallError>) -> StepOutcome {
    match result {
        Ok(value) => Ok(Ok(value)),
        Err(CallError::Protocol(error)) => Ok(Err(error)),
        Err(CallError::Broken(reason)) => Err(reason),
    }
}

fn call(peer: &Arc<Peer>, op: &str, params: Value) -> StepOutcome {
    outcome_of(peer.call(op, params))
}

fn count_of(step: &Value) -> Option<usize> {
    step["count"].as_u64().map(|count| count as usize)
}

impl Runner {
    fn play(&mut self, scenario: &Value) -> Result<(), String> {
        let transport = scenario["transport"].as_str().unwrap_or_default();
        match transport {
            "raw" => self.raw = Some(self.start_raw()?),
            "fake" => {
                let transcript = scenario["fake"].as_array().cloned().unwrap_or_default();
                let (conn, fake) = self.start_fake(transcript);
                self.fake = Some(fake);
                match (conn, scenario.get("connect")) {
                    (Ok(conn), None) => self.conn = Some(conn),
                    (Ok(_), Some(_)) => {
                        return Err(
                            "connecting succeeded, but the scenario expects it to fail".into()
                        )
                    }
                    (Err(CallError::Protocol(error)), Some(connect)) => {
                        pattern::check(&connect["error"], Some(&error), "").map_err(
                            |mismatch| format!("connecting failed differently: {mismatch}"),
                        )?;
                    }
                    (Err(error), _) => return Err(format!("connecting failed: {error}")),
                }
            }
            _ => match (self.connect(), scenario.get("connect")) {
                (Ok(conn), None) => self.conn = Some(conn),
                (Ok(_), Some(_)) => {
                    return Err("connecting succeeded, but the scenario expects it to fail".into())
                }
                (Err(CallError::Protocol(error)), Some(connect)) => {
                    pattern::check(&connect["error"], Some(&error), "")
                        .map_err(|mismatch| format!("connecting failed differently: {mismatch}"))?;
                }
                (Err(error), _) => return Err(format!("connecting failed: {error}")),
            },
        }
        let steps = scenario["steps"].as_array().cloned().unwrap_or_default();
        for (index, step) in steps.iter().enumerate() {
            let op = step["op"].as_str().unwrap_or_default().to_owned();
            self.step(step, &op, transport == "raw")
                .map_err(|problem| match self.fake_failure() {
                    Some(fake) if op != "transcript" => {
                        format!("step {index} ({op}): {problem}; {fake}")
                    }
                    _ => format!("step {index} ({op}): {problem}"),
                })?;
            if let Some(problem) = self.host.problems().first() {
                return Err(format!("after step {index} ({op}): {problem}"));
            }
        }
        Ok(())
    }

    fn step(&mut self, step: &Value, op: &str, raw: bool) -> Result<(), String> {
        let mut expanded = Map::new();
        for (key, value) in step.as_object().cloned().unwrap_or_default() {
            expanded.insert(key, pattern::expand(&value, &self.vars, None)?);
        }
        let step = Value::Object(expanded);
        let outcome = if raw {
            self.raw_step(op, &step)?
        } else {
            self.binding_step(op, &step)?
        };
        let Some(outcome) = outcome else {
            return Ok(());
        };
        match (step.get("error"), outcome) {
            (Some(pattern), Err(error)) => {
                pattern::check(pattern, Some(&error), "").map_err(|mismatch| {
                    format!("the error does not match: {mismatch}; it was {error}")
                })
            }
            (Some(pattern), Ok(value)) => Err(format!(
                "expected an error like {pattern}, but the step succeeded: {}",
                brief(&value)
            )),
            (None, Err(error)) => Err(format!("failed: {error}")),
            (None, Ok(value)) => {
                if let Some(expect) = step.get("expect") {
                    pattern::check(expect, Some(&value), "").map_err(|mismatch| {
                        format!("{mismatch}; the outcome was {}", brief(&value))
                    })?;
                }
                if let Some(types) = step.get("types") {
                    let actual: Vec<Value> = value["events"]
                        .as_array()
                        .cloned()
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|event| event.get("ephemeral") != Some(&Value::Bool(true)))
                        .map(|event| event["type"].clone())
                        .collect();
                    if !pattern::equal(&Value::Array(actual.clone()), types) {
                        return Err(format!(
                            "the event types are {}, expected {types}",
                            Value::Array(actual)
                        ));
                    }
                }
                for (name, pointer) in step["save"].as_object().cloned().unwrap_or_default() {
                    let pointer = pointer.as_str().unwrap_or_default();
                    let saved = value.pointer(pointer).cloned().ok_or_else(|| {
                        format!("save {name}: the outcome has nothing at {pointer:?}")
                    })?;
                    self.vars.insert(name, saved);
                }
                Ok(())
            }
        }
    }

    fn conn(&self) -> Result<&Conn, String> {
        self.conn
            .as_ref()
            .ok_or_else(|| "there is no connection".to_owned())
    }

    /// The peer a step goes through: the host's, or that of the step's `principal`.
    fn peer_of(&mut self, step: &Value) -> Result<Arc<Peer>, String> {
        match step.get("principal").and_then(Value::as_str) {
            Some(principal) => self.principal_peer(principal),
            None => Ok(self.conn()?.peer.clone()),
        }
    }

    /// A step of transport `runtime` or `fake`. `None`: the step has no outcome to check.
    fn binding_step(
        &mut self,
        op: &str,
        step: &Value,
    ) -> Result<Option<Result<Value, Value>>, String> {
        let run = step.get("run").cloned().unwrap_or(Value::Null);
        let connected = !matches!(
            op,
            "hello" | "calls" | "restart" | "files" | "transcript" | "collect" | "release"
        );
        let peer = if connected {
            Some(self.peer_of(step)?)
        } else {
            None
        };
        let peer = || {
            peer.clone()
                .ok_or_else(|| "there is no connection".to_owned())
        };
        let outcome = match op {
            "hello" => {
                let conn = self.conn()?;
                let mut hello = conn.hello.clone();
                hello["negotiated"] = json!(conn.negotiated);
                Ok(hello)
            }
            "start" => call(
                &peer()?,
                "start",
                json!({"run": run, "task": step["task"], "config": step["config"]}),
            )?,
            "events" => {
                let mut params = json!({"run": run, "after": step["after"]});
                optional(&mut params, step, &["limit", "wait_ms"]);
                call(&peer()?, "events", params)?
            }
            "subscribe" => {
                let peer = peer()?;
                match step.get("background").and_then(Value::as_str) {
                    Some(name) => {
                        if self.background.contains_key(name) {
                            return Err(format!(
                                "a background subscription {name:?} is open already"
                            ));
                        }
                        match peer.open_subscription(&run, &step["after"]) {
                            Ok(sub) => {
                                self.background.insert(name.to_owned(), (peer, sub));
                                Ok(json!({}))
                            }
                            Err(error) => outcome_of(Err(error))?,
                        }
                    }
                    None => outcome_of(peer.subscribe(
                        &run,
                        &step["after"],
                        count_of(step),
                        timeout_of(step),
                    ))?,
                }
            }
            "collect" => {
                let name = step["subscription"].as_str().unwrap_or_default();
                let (peer, sub) = self
                    .background
                    .remove(name)
                    .ok_or_else(|| format!("no background subscription {name:?}"))?;
                outcome_of(peer.collect(&sub, count_of(step), timeout_of(step)))?
            }
            "signal" => call(
                &peer()?,
                "signal",
                json!({"run": run, "input": step["input"]}),
            )?,
            "resolve" => call(
                &peer()?,
                "resolve",
                json!({"run": run, "request": step["request"], "response": step["response"]}),
            )?,
            "cancel" => {
                let mut params = json!({"run": run});
                optional(&mut params, step, &["reason"]);
                call(&peer()?, "cancel", params)?
            }
            "resume" => resume(&peer()?, &run, step["retry_ms"].as_u64())?,
            "result" => {
                let mut params = json!({"run": run});
                optional(&mut params, step, &["wait_ms"]);
                call(&peer()?, "result", params)?
            }
            "artifact" => {
                let mut params = json!({"run": run, "ref": step["ref"]});
                optional(&mut params, step, &["offset", "limit"]);
                call(&peer()?, "artifact", params)?
            }
            "read_artifact" => read_artifact(&peer()?, &run, &step["ref"])?,
            "provide" => {
                // The host serves what the step adds before the runtime learns of it, and stops
                // serving what it withdraws; a provide that fails changes nothing.
                let provides = step.get("provides").cloned().unwrap_or(Value::Null);
                let withdraw = step.get("withdraw").cloned().unwrap_or(Value::Null);
                let mut params = json!({});
                if !provides.is_null() {
                    params["provides"] = self.host.provide_items(&provides);
                }
                if !withdraw.is_null() {
                    params["withdraw"] = withdraw.clone();
                }
                let before = self.host.provide(&provides, &withdraw);
                let outcome = call(&peer()?, "provide", params)?;
                if outcome.is_err() {
                    self.host.restore(before);
                }
                outcome
            }
            "await" => Ok(wait_for(&peer()?, &run, step)?),
            "calls" => {
                let kind = step["kind"].as_str().unwrap_or_default();
                let name = step["name"].as_str().unwrap_or_default();
                Ok(self
                    .host
                    .records
                    .wait(kind, name, &step["expect"], timeout_of(step))?)
            }
            "restart" => {
                self.restart(step["mode"].as_str().unwrap_or("close"))?;
                return Ok(None);
            }
            "release" => {
                let hold = step["hold"]
                    .as_str()
                    .ok_or("a release step names its hold")?;
                self.host.release(hold);
                return Ok(None);
            }
            "files" => {
                let mut files = Map::new();
                for path in step["expect"]
                    .as_object()
                    .cloned()
                    .unwrap_or_default()
                    .keys()
                {
                    let content = match std::fs::read(self.tmp.join(path)) {
                        Ok(bytes) => Value::String(String::from_utf8_lossy(&bytes).into_owned()),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Value::Null,
                        Err(error) => return Err(format!("{path}: {error}")),
                    };
                    files.insert(path.clone(), content);
                }
                Ok(Value::Object(files))
            }
            "transcript" => {
                self.wait_transcript(timeout_of(step))?;
                return Ok(None);
            }
            other => return Err(format!("unknown step {other:?}")),
        };
        Ok(Some(outcome))
    }

    /// The runtime's output as the host reads it: through the mutation, if there is one.
    fn output(&self, stdout: Box<dyn Read + Send>) -> Box<dyn Read + Send> {
        match self.mutation {
            Some(mutation) => Box::new(Mutated::new(stdout, mutation)),
            None => stdout,
        }
    }

    /// Connect the host: start the runtime and say hello on its pipes, or, over HTTP, start the
    /// runtime serving the endpoint and announce what the host serves.
    fn connect(&mut self) -> Result<Conn, CallError> {
        if self.http.is_some() {
            self.connect_http()
        } else {
            self.start_runtime()
        }
    }

    /// The runtime serving the endpoint, started with the runner's principals (and then the
    /// scenario's remote workers) the first time.
    fn server(&mut self) -> Result<&Server, String> {
        let http = self
            .http
            .as_mut()
            .ok_or("the scenario is not played over HTTP")?;
        if http.server.is_none() {
            let mut remote: Vec<String> = http.remote.keys().cloned().collect();
            remote.sort();
            let mut principals = vec![
                Principal {
                    name: "conformance-host",
                    host: true,
                    workers: vec![http::HOST_WORKER.to_owned()],
                    act_for_others: true,
                    process_workers: true,
                    own_runs: false,
                },
                Principal {
                    name: "conformance-restricted",
                    host: false,
                    workers: vec!["conformance-nobody".to_owned()],
                    act_for_others: false,
                    process_workers: false,
                    own_runs: false,
                },
                Principal {
                    name: "conformance-limited",
                    host: true,
                    workers: Vec::new(),
                    act_for_others: false,
                    process_workers: false,
                    own_runs: false,
                },
                Principal {
                    name: "conformance-tenant",
                    host: true,
                    workers: Vec::new(),
                    act_for_others: false,
                    process_workers: false,
                    own_runs: true,
                },
            ];
            if !remote.is_empty() {
                principals.push(Principal {
                    name: "conformance-workers",
                    host: false,
                    workers: remote.clone(),
                    act_for_others: false,
                    process_workers: false,
                    own_runs: false,
                });
            }
            let mut settings = json!({"heartbeat_ms": 1000});
            if let Some(lease_ms) = self.http_lease_ms {
                settings["lease_ms"] = json!(lease_ms);
            }
            let server = Server::start(
                &self.runtime,
                &self.tmp.join(".http"),
                &self.tmp,
                &self.args,
                &principals,
                settings,
            )
            .map_err(|problem| format!("starting the runtime: {problem}"))?;
            for name in remote {
                let worker = RemoteWorker::start(&name, &http.remote[&name], &server)?;
                http.workers.push(worker);
            }
            http.server = Some(server);
        }
        Ok(http.server.as_ref().expect("the server was started"))
    }

    /// The host over HTTP: a [`Bridge`] for the host's token, announcing what the host serves as
    /// the remote worker `conformance-host` when the peer says hello.
    fn connect_http(&mut self) -> Result<Conn, CallError> {
        // The host's policies are served by its remote worker with the worker capability
        // `policies` and the double announcement of section 11.6 (revision 1.4): see
        // `http::Bridge`. A policy of kind `host` is not rewritten.
        let host = self.host.clone();
        let server = self.server().map_err(CallError::Broken)?;
        let (bridge, reader, writer) = Bridge::new(
            &server.address(),
            &server.token("conformance-host"),
            host.clone(),
            Some(http::HOST_WORKER),
        );
        let peer = Peer::new(Box::new(reader), Box::new(writer), host, true);
        let mut conn = Conn {
            peer,
            child: None,
            stderr: Arc::default(),
            hello: Value::Null,
            negotiated: Vec::new(),
            bridge: Some(bridge),
        };
        match self.handshake(&mut conn) {
            Ok(()) => Ok(conn),
            Err(error) => {
                let _ = stop(&mut conn, false);
                Err(error)
            }
        }
    }

    /// The peer of another principal of the endpoint (a step's `principal`), connected the first
    /// time a step names it.
    fn principal_peer(&mut self, principal: &str) -> Result<Arc<Peer>, String> {
        let host = self.host.clone();
        let http = self.http.as_mut().ok_or_else(|| {
            format!("the step names the principal {principal:?}, which exists only over HTTP")
        })?;
        if let Some(conn) = http.principals.get(principal) {
            return Ok(conn.peer.clone());
        }
        let name = PRINCIPALS
            .iter()
            .find(|(known, _)| *known == principal)
            .map(|(_, name)| *name)
            .ok_or_else(|| format!("unknown principal {principal:?}"))?;
        let server = http.server.as_ref().ok_or("there is no runtime")?;
        let token = if name.is_empty() {
            http::new_token()
        } else {
            server.token(name)
        };
        let (bridge, reader, writer) = Bridge::new(&server.address(), &token, host.clone(), None);
        let peer = Peer::new(Box::new(reader), Box::new(writer), host, true);
        http.principals.insert(
            principal.to_owned(),
            Conn {
                peer: peer.clone(),
                child: None,
                stderr: Arc::default(),
                hello: Value::Null,
                negotiated: Vec::new(),
                bridge: Some(bridge),
            },
        );
        Ok(peer)
    }

    fn start_runtime(&self) -> Result<Conn, CallError> {
        let mut child = Command::new(&self.runtime)
            .args(&self.args)
            .current_dir(&self.tmp)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| {
                CallError::Broken(format!("starting {}: {error}", self.runtime.display()))
            })?;
        let stdin = child.stdin.take().expect("a piped stdin");
        let stdout = self.output(Box::new(child.stdout.take().expect("a piped stdout")));
        let stderr = collect_stderr(child.stderr.take().expect("a piped stderr"));
        let peer = Peer::new(stdout, Box::new(stdin), self.host.clone(), true);
        let mut conn = Conn {
            peer,
            child: Some(child),
            stderr,
            hello: Value::Null,
            negotiated: Vec::new(),
            bridge: None,
        };
        match self.handshake(&mut conn) {
            Ok(()) => Ok(conn),
            Err(error) => {
                let _ = stop(&mut conn, false);
                Err(error)
            }
        }
    }

    /// Send hello, check the chosen version against the offered range (only 1) and record
    /// the negotiated capability set (protocol section 3.2).
    fn handshake(&self, conn: &mut Conn) -> Result<(), CallError> {
        let hello = conn.peer.call("hello", self.host.hello_params())?;
        if hello["protocol"] != json!(1) {
            return Err(CallError::Protocol(json!({
                "code": "unsupported_version",
                "message": format!("the runtime chose protocol version {}, outside the offered range 1 to 1", hello["protocol"]),
                "data": {"received": hello["protocol"], "supported": {"min": 1, "max": 1}}
            })));
        }
        conn.negotiated = negotiate(&self.host.capabilities(), &hello["capabilities"]);
        conn.hello = hello;
        // The provide that follows hello (protocol sections 3.2 and 8.15, revision 1.4): what
        // hello cannot carry, when both sides list `provide`. Over HTTP the bridge's remote
        // worker announces it instead (its second announcement), so nothing is sent here.
        if conn.bridge.is_none() && conn.negotiated.iter().any(|name| name == "provide") {
            let provides = self.host.follow_up_provides();
            if !provides.is_empty() {
                conn.peer
                    .call("provide", json!({"provides": provides}))
                    .map_err(|error| match error {
                        CallError::Protocol(error) => CallError::Broken(format!(
                            "the provide that follows hello failed: {error}"
                        )),
                        broken => broken,
                    })?;
            }
        }
        Ok(())
    }

    fn start_fake(&self, transcript: Vec<Value>) -> (Result<Conn, CallError>, Fake) {
        let (host_reader, fake_writer) = std::io::pipe().expect("a pipe");
        let (fake_reader, host_writer) = std::io::pipe().expect("a pipe");
        let writer = Arc::new(Mutex::new(Some(fake_writer)));
        let state = Arc::new((Mutex::new(FakeState::Playing), Condvar::new()));
        let thread = std::thread::spawn({
            let writer = writer.clone();
            let state = state.clone();
            move || play_fake(&transcript, fake_reader, &writer, &state)
        });
        let fake = Fake {
            writer,
            state,
            thread: Some(thread),
        };
        let peer = Peer::new(
            Box::new(host_reader),
            Box::new(host_writer),
            self.host.clone(),
            false,
        );
        let mut conn = Conn {
            peer,
            child: None,
            stderr: Arc::default(),
            hello: Value::Null,
            negotiated: Vec::new(),
            bridge: None,
        };
        let outcome = match self.handshake(&mut conn) {
            Ok(()) => Ok(conn),
            Err(error) => {
                conn.peer.close_writer();
                Err(error)
            }
        };
        (outcome, fake)
    }

    /// How the fake runtime's transcript failed, if it did.
    fn fake_failure(&self) -> Option<String> {
        let fake = self.fake.as_ref()?;
        match &*lock(&fake.state.0) {
            FakeState::Failed(problem) => Some(problem.clone()),
            _ => None,
        }
    }

    fn wait_transcript(&self, timeout: Duration) -> Result<(), String> {
        let fake = self.fake.as_ref().ok_or("there is no fake runtime")?;
        let (state, changed) = &*fake.state;
        let deadline = Instant::now() + timeout;
        let mut current = lock(state);
        loop {
            match &*current {
                FakeState::Done => return Ok(()),
                FakeState::Failed(problem) => return Err(problem.clone()),
                FakeState::Playing => {}
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(format!(
                    "the fake runtime's transcript did not end within {} ms",
                    timeout.as_millis()
                ));
            }
            current = changed
                .wait_timeout(current, deadline - now)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }

    fn restart(&mut self, mode: &str) -> Result<(), String> {
        if let Some(raw) = self.raw.take() {
            close_raw(raw)?;
            self.raw = Some(self.start_raw()?);
            return Ok(());
        }
        if let Some(http) = &self.http {
            // The runtime stops (SIGKILL, or SIGTERM, which must end it with status 0) and starts
            // again on the same address, store and arguments. The connections stay: their
            // requests and event streams reconnect, and the host's remote worker announces
            // itself again when the runtime asks for it.
            let server = http
                .server
                .as_ref()
                .ok_or("there is no runtime to restart")?;
            if mode == "kill" {
                server.kill();
            } else {
                match server.stop() {
                    Ok(Some(0)) => {}
                    Ok(code) => {
                        return Err(format!(
                            "stopping the runtime: it exited with {code:?}: {}",
                            server.stderr()
                        ))
                    }
                    Err(problem) => return Err(format!("stopping the runtime: {problem}")),
                }
            }
            return server
                .restart()
                .map_err(|problem| format!("the new runtime: {problem}"));
        }
        let mut conn = self.conn.take().ok_or("there is no runtime to restart")?;
        stop(&mut conn, mode == "kill")?;
        self.conn = Some(
            self.start_runtime()
                .map_err(|error| format!("the new runtime: {error}"))?,
        );
        Ok(())
    }

    fn start_raw(&self) -> Result<Raw, String> {
        let mut child = Command::new(&self.runtime)
            .args(&self.args)
            .current_dir(&self.tmp)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| format!("starting {}: {error}", self.runtime.display()))?;
        let stdin = child.stdin.take();
        let stdout = self.output(Box::new(child.stdout.take().expect("a piped stdout")));
        let stderr = collect_stderr(child.stderr.take().expect("a piped stderr"));
        let (sender, lines) = mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = Vec::new();
            loop {
                line.clear();
                match reader.read_until(b'\n', &mut line) {
                    Ok(0) | Err(_) => {
                        let _ = sender.send(RawItem::End);
                        return;
                    }
                    Ok(_) => {}
                }
                let text = String::from_utf8_lossy(&line)
                    .trim_end_matches(['\n', '\r'])
                    .to_owned();
                let item = match serde_json::from_str::<Value>(&text) {
                    Ok(message @ Value::Object(_)) => RawItem::Message(message),
                    _ => RawItem::Malformed(text),
                };
                if sender.send(item).is_err() {
                    return;
                }
            }
        });
        Ok(Raw {
            child,
            stdin,
            input_broken: false,
            lines,
            buffer: VecDeque::new(),
            eof: false,
            stderr,
        })
    }

    /// A step of transport `raw`.
    fn raw_step(&mut self, op: &str, step: &Value) -> Result<Option<Result<Value, Value>>, String> {
        if op == "restart" {
            self.restart("close")?;
            return Ok(None);
        }
        let raw = self.raw.as_mut().ok_or("there is no runtime")?;
        match op {
            "send" => {
                let mut bytes = if let Some(line) = step.get("line") {
                    line.as_str().unwrap_or_default().as_bytes().to_vec()
                } else if let Some(message) = step.get("message") {
                    message.to_string().into_bytes()
                } else {
                    base64_decode(step["base64"].as_str().unwrap_or_default())?
                };
                if step.get("newline") != Some(&Value::Bool(false)) {
                    bytes.push(b'\n');
                }
                if raw.input_broken {
                    return Ok(None);
                }
                let stdin = raw.stdin.as_mut().ok_or("the runtime's input is closed")?;
                match stdin.write_all(&bytes).and_then(|()| stdin.flush()) {
                    Ok(()) => {}
                    // The runtime stopped reading, as it does after a connection fault
                    // (conformance/README.md: "the runtime stops reading and exits 0"), before it
                    // read all of this (a line of 16 MiB and one byte, say). What it did not read
                    // is dropped; the next step (closed, receive) says whether that was right. The
                    // other runners do the same.
                    Err(error) if input_gone(&error) => raw.input_broken = true,
                    Err(error) => return Err(format!("writing to the runtime: {error}")),
                }
                Ok(None)
            }
            "close_input" => {
                raw.stdin.take();
                Ok(None)
            }
            "receive" => {
                let wanted = step.get("match").cloned().unwrap_or(json!({}));
                let message = raw.receive(&wanted, timeout_of(step))?;
                Ok(Some(Ok(message)))
            }
            "closed" => {
                let deadline = Instant::now() + timeout_of(step);
                while !raw.eof {
                    let left = deadline.saturating_duration_since(Instant::now());
                    match raw.lines.recv_timeout(left) {
                        Ok(RawItem::Message(message)) => raw.buffer.push_back(message),
                        Ok(RawItem::Malformed(text)) => {
                            return Err(format!(
                                "the runtime wrote a line that is not a message: {text}"
                            ));
                        }
                        Ok(RawItem::End) => raw.eof = true,
                        Err(_) => return Err("the runtime did not end its output".into()),
                    }
                }
                let code = wait_exit(
                    &mut raw.child,
                    deadline.saturating_duration_since(Instant::now()),
                )?;
                if let Some(expected) = step.get("exit_code") {
                    if code.map(i64::from) != expected.as_i64() {
                        return Err(format!(
                            "the runtime exited with {code:?}, expected {expected}; it wrote {}",
                            tail(&raw.stderr)
                        ));
                    }
                }
                if !raw.buffer.is_empty() {
                    let left: Vec<String> = raw.buffer.iter().map(brief).collect();
                    return Err(format!("messages no step received: {}", left.join(", ")));
                }
                Ok(None)
            }
            other => Err(format!("unknown raw step {other:?}")),
        }
    }

    /// Close everything; the first problem.
    fn finish(&mut self) -> Result<(), String> {
        let mut problems = Vec::new();
        self.background.clear();
        if let Some(mut http) = self.http.take() {
            for (_, mut conn) in http.principals.drain() {
                let _ = stop(&mut conn, false);
            }
            for worker in &mut http.workers {
                worker.stop();
            }
            if let Some(mut conn) = self.conn.take() {
                if let Err(problem) = stop(&mut conn, false) {
                    problems.push(problem);
                }
            }
            if let Some(server) = http.server.take() {
                match server.stop() {
                    Ok(Some(0)) => {}
                    Ok(code) => problems.push(format!(
                        "stopping the runtime: it exited with {code:?}: {}",
                        server.stderr()
                    )),
                    Err(problem) => problems.push(format!("stopping the runtime: {problem}")),
                }
            }
        }
        if let Some(fake) = self.fake.as_mut() {
            lock(&fake.writer).take();
        }
        if let Some(mut conn) = self.conn.take() {
            if let Err(problem) = stop(&mut conn, false) {
                problems.push(problem);
            }
        }
        if let Some(mut fake) = self.fake.take() {
            if let Some(thread) = fake.thread.take() {
                let _ = thread.join();
            }
        }
        if let Some(raw) = self.raw.take() {
            if let Err(problem) = close_raw(raw) {
                problems.push(problem);
            }
        }
        match problems.into_iter().next() {
            Some(problem) => Err(problem),
            None => Ok(()),
        }
    }
}

/// Whether a write to the runtime failed because the runtime no longer reads its input.
fn input_gone(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
    )
}

impl Raw {
    fn receive(&mut self, wanted: &Value, timeout: Duration) -> Result<Value, String> {
        if let Some(index) = self
            .buffer
            .iter()
            .position(|message| pattern::check(wanted, Some(message), "").is_ok())
        {
            return Ok(self.buffer.remove(index).expect("an index of the buffer"));
        }
        let deadline = Instant::now() + timeout;
        loop {
            if self.eof {
                return Err(format!(
                    "the runtime ended its output without a message like {wanted}; {}",
                    tail(&self.stderr)
                ));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(RawItem::Message(message)) => {
                    if pattern::check(wanted, Some(&message), "").is_ok() {
                        return Ok(message);
                    }
                    self.buffer.push_back(message);
                }
                Ok(RawItem::Malformed(text)) => {
                    return Err(format!(
                        "the runtime wrote a line that is not a message: {text}"
                    ));
                }
                Ok(RawItem::End) => self.eof = true,
                Err(RecvTimeoutError::Timeout) => {
                    return Err(format!(
                        "no message like {wanted} within {} ms",
                        timeout.as_millis()
                    ));
                }
                Err(RecvTimeoutError::Disconnected) => self.eof = true,
            }
        }
    }
}

fn close_raw(mut raw: Raw) -> Result<(), String> {
    raw.stdin.take();
    wait_exit(&mut raw.child, EXIT_TIMEOUT).map(|_| ())
}

/// Stop a connected runtime: kill it at once, or close its input and wait for it to exit with
/// status 0.
fn stop(conn: &mut Conn, kill: bool) -> Result<(), String> {
    let Some(mut child) = conn.child.take() else {
        conn.peer.close_writer();
        if let Some(bridge) = conn.bridge.take() {
            // Over HTTP: what is in flight is aborted, and the peer sees the end of its input.
            bridge.stop();
        }
        conn.peer.join();
        return Ok(());
    };
    if kill {
        let _ = child.kill();
        let _ = child.wait();
        conn.peer.close_writer();
        conn.peer.join();
        return Ok(());
    }
    conn.peer.close_writer();
    let code = wait_exit(&mut child, EXIT_TIMEOUT)?;
    conn.peer.join();
    if code != Some(0) {
        return Err(format!(
            "the runtime exited with {code:?} after the end of its input: {}",
            tail(&conn.stderr)
        ));
    }
    Ok(())
}

fn resume(peer: &Arc<Peer>, run: &Value, retry_ms: Option<u64>) -> StepOutcome {
    let deadline = Instant::now() + Duration::from_millis(retry_ms.unwrap_or(0));
    loop {
        let outcome = call(peer, "resume", json!({"run": run}))?;
        let owned = matches!(&outcome, Err(error)
            if error["code"] == "conflict" && error["data"]["reason"] == "run_owned");
        if !owned || Instant::now() >= deadline {
            return Ok(outcome);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn read_artifact(peer: &Arc<Peer>, run: &Value, reference: &Value) -> StepOutcome {
    let mut bytes = Vec::new();
    let mut offset = 0u64;
    let descriptor = loop {
        let chunk = match call(
            peer,
            "artifact",
            json!({"run": run, "ref": reference, "offset": offset}),
        )? {
            Ok(chunk) => chunk,
            Err(error) => return Ok(Err(error)),
        };
        if chunk["offset"].as_u64() != Some(offset) {
            return Err(format!(
                "a chunk at {offset} says offset {}",
                chunk["offset"]
            ));
        }
        let content = chunk["content"].as_str().unwrap_or_default();
        match chunk["encoding"].as_str() {
            Some("utf8") => bytes.extend_from_slice(content.as_bytes()),
            Some("base64") => bytes.extend(base64_decode(content)?),
            other => return Err(format!("a chunk with the encoding {other:?}")),
        }
        let next = chunk["next"].as_u64().unwrap_or(0);
        if next != bytes.len() as u64 {
            return Err(format!(
                "a chunk ends at {next}, but the content read so far has {} bytes",
                bytes.len()
            ));
        }
        if chunk["eof"] == true {
            break chunk["artifact"].clone();
        }
        if next == offset {
            return Err("a chunk returned no bytes before the end".into());
        }
        offset = next;
    };
    if descriptor["bytes"].as_u64() != Some(bytes.len() as u64) {
        return Err(format!(
            "the artifact has {} bytes, its descriptor says {}",
            bytes.len(),
            descriptor["bytes"]
        ));
    }
    if let Some(digest) = descriptor["digest"].as_str() {
        let actual = format!("sha256:{}", reins_core::hash::sha256_hex(&bytes));
        if actual != digest {
            return Err(format!(
                "the artifact's digest is {actual}, its descriptor says {digest}"
            ));
        }
    }
    let text = String::from_utf8(bytes.clone()).ok();
    let mut outcome = json!({"artifact": descriptor, "size": bytes.len(), "text": text});
    if let Some(parsed) = text
        .as_deref()
        .and_then(|text| serde_json::from_str::<Value>(text).ok())
    {
        outcome["json"] = parsed;
    }
    Ok(Ok(outcome))
}

fn wait_for(peer: &Arc<Peer>, run: &Value, step: &Value) -> Result<Value, String> {
    let timeout = timeout_of(step);
    let deadline = Instant::now() + timeout;
    if let Some(status) = step.get("status") {
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let wait = left.min(Duration::from_secs(1)).as_millis() as u64;
            let result = call(peer, "result", json!({"run": run, "wait_ms": wait}))?
                .map_err(|error| format!("result failed: {error}"))?;
            if &result["status"] == status {
                return Ok(result);
            }
            let final_status = matches!(
                result["status"].as_str(),
                Some("completed" | "failed" | "cancelled")
            );
            if final_status || Instant::now() >= deadline {
                return Err(format!(
                    "the run did not become {status} (it is {}): {}",
                    result["status"],
                    brief(&result)
                ));
            }
            if result["status"] != "running" {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
    let wanted = &step["event"];
    let mut after = 0u64;
    let mut seen = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let wait = left.min(Duration::from_secs(1)).as_millis() as u64;
        let page = call(
            peer,
            "events",
            json!({"run": run, "after": after, "limit": 1000, "wait_ms": wait}),
        )?
        .map_err(|error| format!("events failed: {error}"))?;
        for event in page["events"].as_array().cloned().unwrap_or_default() {
            if pattern::check(wanted, Some(&event), "").is_ok() {
                return Ok(event);
            }
            seen.push(event["type"].clone());
        }
        after = page["next"].as_u64().unwrap_or(after);
        if page["done"] == true || Instant::now() >= deadline {
            return Err(format!(
                "no event matches {wanted}; the run has {}",
                Value::Array(seen)
            ));
        }
    }
}

/// Play a fake runtime's transcript on its side of the pipes.
fn play_fake(
    transcript: &[Value],
    reader: std::io::PipeReader,
    writer: &Mutex<Option<std::io::PipeWriter>>,
    state: &(Mutex<FakeState>, Condvar),
) {
    let mut reader = BufReader::new(reader);
    let mut last = Value::Null;
    let set = |next: FakeState| {
        *lock(&state.0) = next;
        state.1.notify_all();
    };
    let write = |line: &str| -> Result<(), String> {
        let mut writer = lock(writer);
        let writer = writer
            .as_mut()
            .ok_or("the fake runtime's output is closed")?;
        writer
            .write_all(format!("{line}\n").as_bytes())
            .and_then(|()| writer.flush())
            .map_err(|error| format!("the fake runtime could not write: {error}"))
    };
    let vars = Vars::new();
    // Messages of the binding that no `recv` took yet: the binding's requests and replies may
    // interleave with the steps' requests in any order.
    let mut unmatched: Vec<Value> = Vec::new();
    for (index, item) in transcript.iter().enumerate() {
        let outcome = if let Some(wanted) = item.get("recv") {
            let position = unmatched
                .iter()
                .position(|message| pattern::check(wanted, Some(message), "").is_ok());
            if let Some(position) = position {
                last = unmatched.remove(position);
                Ok(())
            } else {
                loop {
                    let mut line = Vec::new();
                    match reader.read_until(b'\n', &mut line) {
                        Ok(0) | Err(_) => {
                            break Err(format!(
                                "the binding ended the connection without a message like {}; unmatched: {}",
                                brief(wanted),
                                brief(&Value::Array(unmatched.clone()))
                            ))
                        }
                        Ok(_) => match serde_json::from_slice::<Value>(&line) {
                            Ok(message) if pattern::check(wanted, Some(&message), "").is_ok() => {
                                last = message;
                                break Ok(());
                            }
                            Ok(message) => unmatched.push(message),
                            Err(error) => {
                                break Err(format!(
                                    "the binding sent a line that is not JSON ({error}): {}",
                                    String::from_utf8_lossy(&line)
                                ))
                            }
                        },
                    }
                }
            }
        } else if let Some(message) = item.get("send") {
            pattern::expand(message, &vars, Some(&last))
                .and_then(|message| write(&message.to_string()))
        } else {
            write(item["send_line"].as_str().unwrap_or_default())
        };
        if let Err(problem) = outcome {
            set(FakeState::Failed(format!(
                "fake transcript item {index}: {problem}"
            )));
            // The binding sees the end of the connection, so its calls fail at once.
            lock(writer).take();
            break;
        }
    }
    if matches!(*lock(&state.0), FakeState::Playing) {
        set(FakeState::Done);
    }
    let mut line = Vec::new();
    while matches!(reader.read_until(b'\n', &mut line), Ok(count) if count > 0) {
        line.clear();
    }
}

fn brief(value: &Value) -> String {
    let text = value.to_string();
    if text.len() > 600 {
        let end = (0..=600)
            .rev()
            .find(|index| text.is_char_boundary(*index))
            .unwrap_or(0);
        format!("{}... ({} bytes)", &text[..end], text.len())
    } else {
        text
    }
}

/// Decode standard base64 (RFC 4648, with padding).
fn base64_decode(text: &str) -> Result<Vec<u8>, String> {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut values = Vec::with_capacity(text.len());
    for byte in text.bytes().filter(|byte| *byte != b'=') {
        let value = ALPHABET
            .iter()
            .position(|candidate| *candidate == byte)
            .ok_or_else(|| format!("not base64: {text:?}"))?;
        values.push(value as u32);
    }
    let mut bytes = Vec::with_capacity(values.len() * 3 / 4);
    for group in values.chunks(4) {
        let mut accumulator = 0u32;
        for (index, value) in group.iter().enumerate() {
            accumulator |= value << (18 - 6 * index);
        }
        let count = match group.len() {
            4 => 3,
            3 => 2,
            2 => 1,
            _ => return Err(format!("not base64: {text:?}")),
        };
        for index in 0..count {
            bytes.push((accumulator >> (16 - 8 * index)) as u8);
        }
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    /// A write to a runtime that has exited without reading its input is taken as the input gone,
    /// not as a failed step; an unrelated error is not.
    #[cfg(unix)]
    #[test]
    fn a_write_nobody_reads_is_the_input_gone() {
        use std::io::Write;
        let mut child = std::process::Command::new("true")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        child.wait().unwrap();
        let error = stdin
            .write_all(&vec![b'x'; 1 << 20])
            .and_then(|()| stdin.flush())
            .expect_err("nobody reads the pipe");
        assert!(super::input_gone(&error), "{error:?}");
        assert!(!super::input_gone(&std::io::Error::other("disk full")));
    }

    /// `{gobin}`: every main package of the pattern is built into the one directory, named after
    /// its own directory (without a Go toolchain on `PATH` there is nothing to check).
    #[test]
    fn go_main_packages_are_built_into_one_directory() {
        let Some(go) = super::on_path("go") else {
            return;
        };
        let module = tempfile::tempdir().unwrap();
        std::fs::write(
            module.path().join("go.mod"),
            "module example.com/gobin\n\ngo 1.21\n",
        )
        .unwrap();
        for name in ["first", "second"] {
            let package = module.path().join("internal/workers").join(name);
            std::fs::create_dir_all(&package).unwrap();
            std::fs::write(package.join("main.go"), "package main\n\nfunc main() {}\n").unwrap();
        }
        let out = tempfile::tempdir().unwrap();
        let dir = out.path().join("gobin");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("left-over"), "").unwrap();
        super::build_go_mains(&go, module.path(), "./internal/workers/...", &dir).unwrap();
        let mut built: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        built.sort();
        let suffix = std::env::consts::EXE_SUFFIX;
        assert_eq!(built, [format!("first{suffix}"), format!("second{suffix}")]);
        let broken = super::build_go_mains(&go, module.path(), "./internal/missing/...", &dir);
        assert!(broken
            .unwrap_err()
            .starts_with("go build of the Go test workers failed"));
    }

    /// A worker program missing from the repository or from `{gobin}` (which is inside it) is
    /// reported by its placeholder, once, with the others; programs outside both are not checked.
    #[test]
    fn missing_worker_programs_are_named() {
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path().to_string_lossy().into_owned();
        let gobin = repo.path().join("target/gobin");
        std::fs::create_dir_all(&gobin).unwrap();
        std::fs::write(repo.path().join("present.py"), "").unwrap();
        let values = vec![
            ("{repo}", root.clone()),
            ("{gobin}", gobin.to_string_lossy().into_owned()),
        ];
        let worker = |command: Vec<String>| serde_json::json!({"command": command});
        // As a scenario writes it: the placeholder, a `/` and the name.
        let remote = format!("{}/remote", gobin.to_string_lossy());
        let scenario = serde_json::json!({
            "remote_workers": {"remote": worker(vec![remote.clone()])},
            "steps": [
                {"op": "start", "config": {"workers": {
                    "a": worker(vec!["/usr/bin/python3".into(), format!("{root}/present.py")]),
                    "b": worker(vec!["/usr/bin/python3".into(), format!("{root}/absent.py")]),
                }}},
                {"op": "start", "config": {"workers": {
                    "c": worker(vec![remote.clone()]),
                }}},
            ],
        });
        assert_eq!(
            super::missing_program(&scenario, &values).unwrap(),
            "the scenario's workers run programs that do not exist: {gobin}/remote, {repo}/absent.py"
        );
        std::fs::write(gobin.join("remote"), "").unwrap();
        std::fs::write(repo.path().join("absent.py"), "").unwrap();
        assert_eq!(super::missing_program(&scenario, &values), None);
    }

    #[test]
    fn base64() {
        assert_eq!(super::base64_decode("aGk=").unwrap(), b"hi");
        assert_eq!(super::base64_decode("aGVsbG8=").unwrap(), b"hello");
        assert_eq!(super::base64_decode("/w==").unwrap(), [255]);
        assert_eq!(super::base64_decode("").unwrap(), b"");
    }
}
