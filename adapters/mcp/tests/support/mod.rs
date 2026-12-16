//! What the tests of reins-mcp share: the fixture server and calls the way the engine makes them.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reins_core::call::{CancelToken, DeltaSink};
use reins_core::store::{Commit, LeaseChange, MemoryStore, Store};
use reins_core::tool::{Tool, ToolCall};
use reins_mcp::{McpOptions, McpServer, McpTool, ServerConfig};
use reins_protocol::ident::{Id, RunId};
use reins_protocol::ErrorObject;
use serde_json::{json, Value};
use tempfile::TempDir;

/// Whether python3 can run the fixture server. The tests are required, so a missing python3
/// fails them loudly; `REINS_SKIP_PYTHON_TESTS=1` skips them explicitly.
pub fn python() -> bool {
    let installed = std::process::Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success());
    if installed {
        return true;
    }
    if std::env::var("REINS_SKIP_PYTHON_TESTS").as_deref() == Ok("1") {
        eprintln!("python3 is not installed; REINS_SKIP_PYTHON_TESTS=1 skips this test");
        return false;
    }
    panic!(
        "the tests of reins-mcp need python3 for their fixture server; install it, or set \
         REINS_SKIP_PYTHON_TESTS=1 to skip them explicitly"
    );
}

/// The fixture server script.
pub fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mcp_server.py")
}

/// A server of the fixture, its record directory and its diagnostics.
pub struct Fx {
    pub server: Arc<McpServer>,
    pub dir: TempDir,
    pub lines: Arc<Mutex<Vec<String>>>,
}

impl Fx {
    /// Every event the fixture recorded, in order.
    pub fn events(&self) -> Vec<Value> {
        events(self.dir.path())
    }

    /// The requests the fixture received, by method.
    pub fn requests(&self, method: &str) -> Vec<Value> {
        self.events()
            .into_iter()
            .filter(|event| event["event"] == "request" && event["method"] == method)
            .collect()
    }

    /// The diagnostic lines so far.
    pub fn lines(&self) -> Vec<String> {
        self.lines.lock().unwrap().clone()
    }

    /// Whether some diagnostic line contains `text`.
    pub fn said(&self, text: &str) -> bool {
        self.lines().iter().any(|line| line.contains(text))
    }

    /// The tool with the MCP name `name`.
    pub fn tool(&self, name: &str) -> Arc<McpTool> {
        self.server
            .tool(name)
            .unwrap_or_else(|| panic!("the server offers no tool {name}"))
    }
}

/// The events in `dir/events.jsonl`.
pub fn events(dir: &Path) -> Vec<Value> {
    std::fs::read_to_string(dir.join("events.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// Options with short timeouts whose diagnostics go to `lines`.
pub fn options(lines: &Arc<Mutex<Vec<String>>>) -> McpOptions {
    let lines = lines.clone();
    let mut options = McpOptions::default().with_diagnostics(move |line| {
        lines.lock().unwrap().push(line.to_owned());
    });
    options.init_ms = 15_000;
    options.probe_ms = 5_000;
    options.stop_ms = 500;
    options
}

/// A server named `fx` running the fixture with `args`; `config` is merged into its
/// configuration and `tweak` adjusts the options.
pub fn server_with(args: &[&str], config: Value, tweak: impl FnOnce(&mut McpOptions)) -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let mut command = vec![
        json!("python3"),
        json!(fixture().to_str().unwrap()),
        json!("--record"),
        json!(dir.path().to_str().unwrap()),
    ];
    command.extend(args.iter().map(|arg| json!(arg)));
    let mut value = json!({"command": command});
    if let Value::Object(extra) = config {
        for (key, member) in extra {
            value[key] = member;
        }
    }
    let config: ServerConfig = serde_json::from_value(value).unwrap();
    let lines = Arc::new(Mutex::new(Vec::new()));
    let mut options = options(&lines);
    tweak(&mut options);
    let server = McpServer::new("fx", config, options).unwrap();
    Fx { server, dir, lines }
}

/// A server of the fixture with `args`.
pub fn server(args: &[&str]) -> Fx {
    server_with(args, json!({}), |_| {})
}

/// A started server of the fixture with `args`.
pub async fn started(args: &[&str]) -> Fx {
    let fx = server(args);
    fx.server.start().await.unwrap();
    fx
}

/// The run every call belongs to.
pub fn run() -> RunId {
    RunId::new("run_mcp").unwrap()
}

/// A store that holds the run [`run`], so that artifacts of it can be stored.
pub async fn store_with_run() -> Arc<MemoryStore> {
    let store = Arc::new(MemoryStore::new());
    store
        .create(Commit {
            run: run(),
            owner: "test".to_owned(),
            expected_version: 0,
            now_ms: 0,
            record: json!({}),
            events: Vec::new(),
            effects: Vec::new(),
            artifacts: Vec::new(),
            lease: LeaseChange::Release,
            force: false,
        })
        .await
        .unwrap();
    store
}

/// A call of `tool` with `args`, as the engine makes it.
pub fn call(tool: &McpTool, args: Value, deadline_ms: u64) -> ToolCall {
    ToolCall {
        call: Id::new("call_1").unwrap(),
        effect: Id::new("effect_1").unwrap(),
        run: run(),
        tool: tool.spec().name,
        args: args.as_object().unwrap().clone(),
        deadline_ms,
        handle: None,
        workspace: None,
        base_hashes: None,
        forks: None,
    }
}

/// Invoke `tool` with `args` and a deadline of 30 seconds.
pub async fn invoke(tool: &McpTool, args: Value) -> Result<Value, ErrorObject> {
    tool.invoke(
        call(tool, args, 30_000),
        DeltaSink::discard(),
        CancelToken::new(),
    )
    .await
    .map(|output| output.value)
}

/// Wait until `condition` holds, for at most ten seconds.
pub async fn eventually(what: &str, mut condition: impl FnMut() -> bool) {
    for _ in 0..1000 {
        if condition() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{what} did not happen within ten seconds");
}

/// Whether the process `pid` is gone (or a zombie nobody reaped yet).
#[cfg(target_os = "linux")]
pub fn gone(pid: u32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Err(_) => true,
        Ok(stat) => stat
            .rsplit_once(')')
            .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z')),
    }
}

/// The misbehaving fixture server script.
pub fn hostile_fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/hostile_server.py")
}

/// A server named `name` running the misbehaving fixture with `args` (its state directory is
/// the server's record directory); `config` is merged into its configuration and `tweak`
/// adjusts the options.
pub fn hostile_named(
    name: &str,
    args: &[&str],
    config: Value,
    tweak: impl FnOnce(&mut McpOptions),
) -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let mut command = vec![
        json!("python3"),
        json!(hostile_fixture().to_str().unwrap()),
        json!("--state"),
        json!(dir.path().to_str().unwrap()),
    ];
    command.extend(args.iter().map(|arg| json!(arg)));
    let mut value = json!({"command": command});
    if let Value::Object(extra) = config {
        for (key, member) in extra {
            value[key] = member;
        }
    }
    let config: ServerConfig = serde_json::from_value(value).unwrap();
    let lines = Arc::new(Mutex::new(Vec::new()));
    let mut options = options(&lines);
    tweak(&mut options);
    let server = McpServer::new(name, config, options).unwrap();
    Fx { server, dir, lines }
}

/// A server `fx` running the misbehaving fixture with `args`.
pub fn hostile(args: &[&str]) -> Fx {
    hostile_named("fx", args, json!({}), |_| {})
}

/// Invoke `tool` with `args` and a deadline of `deadline_ms`.
pub async fn invoke_within(
    tool: &McpTool,
    args: Value,
    deadline_ms: u64,
) -> Result<Value, ErrorObject> {
    tool.invoke(
        call(tool, args, deadline_ms),
        DeltaSink::discard(),
        CancelToken::new(),
    )
    .await
    .map(|output| output.value)
}

/// Write `tools` as the listing file of the misbehaving fixture; its path.
pub fn listing(dir: &Path, tools: &Value) -> String {
    let path = dir.join("tools.json");
    std::fs::write(&path, tools.to_string()).unwrap();
    path.to_str().unwrap().to_owned()
}
