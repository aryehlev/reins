//! MCP servers of the settings (`mcp.servers`): a run uses their tools as `mcp.<server>.<tool>`;
//! a server is shared by the runs of the runtime or started for each run; a run that names a tool
//! no server offers, or a server that cannot be started, is refused; settings naming a program
//! that does not exist fail the setup; servers are stopped when the runtime shuts down.

mod support;

use std::path::{Path, PathBuf};

use reins_runtime::{RuntimeError, RuntimeOptions, Settings};
use serde_json::{json, Value};
use support::*;

/// Whether python3 can run the fixture server. A missing python3 fails the tests loudly;
/// `REINS_SKIP_PYTHON_TESTS=1` skips them explicitly.
fn python() -> bool {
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
        "the MCP tests need python3 for the fixture server of reins-mcp; install it, or set \
         REINS_SKIP_PYTHON_TESTS=1 to skip them explicitly"
    );
}

/// The fixture MCP server of reins-mcp.
fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../adapters/mcp/tests/fixtures/mcp_server.py")
}

/// Settings with the fixture as the server `fx`, configured by `server` (merged in).
fn settings(server: Value) -> Settings {
    let mut entry = json!({"command": ["python3", fixture().to_str().unwrap()]});
    for (key, value) in server.as_object().unwrap() {
        entry[key] = value.clone();
    }
    Settings::from_json(&json!({"mcp": {"stop_ms": 500, "servers": {"fx": entry}}}).to_string())
        .unwrap()
}

/// A run with a host controller `ctl`, the tools `tools`, every grant but the workspace ones,
/// and a policy that allows what the grants cover.
fn params(run: &str, tools: &[&str]) -> Value {
    start_params(
        run,
        json!({"goal": "test"}),
        json!({
            "version": 1,
            "controller": {"kind": "host", "name": "ctl"},
            "tools": tools,
            "grants": ["net", "model"],
            "policy": {"default": "allow"}
        }),
        None,
    )
}

/// Answer decide requests of `run` with `actions`, then finish with the events seen.
async fn drive(host: &Host, run: &str, actions: &[Value]) -> Vec<Value> {
    let mut seen = Vec::new();
    for step in 0..=actions.len() {
        let decide = host.next_request().await;
        assert_eq!(decide["op"], "decide", "{decide}");
        assert_eq!(decide["run"], run, "{decide}");
        seen.push(decide["event"].clone());
        let action = actions
            .get(step)
            .cloned()
            .unwrap_or_else(|| json!({"type": "finish", "output": {"steps": step}}));
        host.decide(&decide, json!({}), action).await;
    }
    let result = host.settle(run).await;
    assert_eq!(result["status"], "completed", "{result}");
    seen
}

fn call(tool: &str, args: Value) -> Value {
    json!({"type": "tool", "name": tool, "args": args})
}

/// The text of the first content block of a tool event's value.
fn text(event: &Value) -> String {
    event["value"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("no text in {event}"))
        .to_owned()
}

fn pid(event: &Value) -> u64 {
    serde_json::from_str::<Value>(&text(event)).unwrap()["pid"]
        .as_u64()
        .unwrap()
}

#[cfg(target_os = "linux")]
fn gone(pid: u64) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Err(_) => true,
        Ok(stat) => stat
            .rsplit_once(')')
            .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z')),
    }
}

#[cfg(target_os = "linux")]
async fn eventually_gone(pid: u64) {
    for _ in 0..500 {
        if gone(pid) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("the process {pid} is still running");
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn a_run_uses_the_tools_of_an_mcp_server() {
    if !python() {
        return;
    }
    let host = Host::with(RuntimeOptions::new(settings(json!({
        "effects": ["net"],
        "tools": {"fail": {"effects": ["net"]}}
    }))));
    host.hello(json!({"controllers": [{"name": "ctl"}]})).await;
    host.ok("start", params("r1", &["mcp.fx.echo", "mcp.fx.fail"]))
        .await;
    let events = drive(
        &host,
        "r1",
        &[
            call("mcp.fx.echo", json!({"text": "hello"})),
            call("mcp.fx.fail", json!({"path": "/nowhere"})),
        ],
    )
    .await;
    assert_eq!(events[1]["type"], "tool");
    assert_eq!(events[1]["name"], "mcp.fx.echo");
    assert_eq!(
        events[1]["value"],
        json!({"content": [{"type": "text", "text": "hello"}], "structured": {"echo": "hello"}})
    );
    assert_eq!(events[2]["error"]["code"], "tool_failed", "{}", events[2]);
    assert!(events[2]["error"]["message"]
        .as_str()
        .unwrap()
        .contains("the file does not exist: /nowhere"));
    host.close().await;
    host.assert_clean();
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn a_tool_without_configured_effects_declares_every_class() {
    if !python() {
        return;
    }
    let host = Host::with(RuntimeOptions::new(settings(json!({}))));
    host.hello(json!({"controllers": [{"name": "ctl"}]})).await;
    // The run grants net and model only: an unclassified tool is denied before policy.
    host.ok("start", params("r1", &["mcp.fx.peek"])).await;
    let events = drive(&host, "r1", &[call("mcp.fx.peek", json!({}))]).await;
    assert_eq!(events[1]["error"]["code"], "denied", "{}", events[1]);
    assert_eq!(events[1]["error"]["data"]["source"], "grants");
    host.close().await;
    host.assert_clean();
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn one_process_serves_every_run_unless_the_scope_is_run() {
    if !python() {
        return;
    }
    // Scope runtime: the runs share the process; it outlives them and ends with the runtime.
    let host = Host::with(RuntimeOptions::new(settings(json!({"effects": []}))));
    host.hello(json!({"controllers": [{"name": "ctl"}]})).await;
    let mut pids = Vec::new();
    for run in ["r1", "r2"] {
        host.ok("start", params(run, &["mcp.fx.pid"])).await;
        let events = drive(&host, run, &[call("mcp.fx.pid", json!({}))]).await;
        pids.push(pid(&events[1]));
    }
    assert_eq!(pids[0], pids[1]);
    #[cfg(target_os = "linux")]
    assert!(!gone(pids[0]), "the shared server outlives the runs");
    host.close().await;
    host.assert_clean();
    #[cfg(target_os = "linux")]
    eventually_gone(pids[0]).await;

    // Scope run: each run has its own process, stopped when the run ends here.
    let host = Host::with(RuntimeOptions::new(settings(
        json!({"effects": [], "scope": "run"}),
    )));
    host.hello(json!({"controllers": [{"name": "ctl"}]})).await;
    let mut pids = Vec::new();
    for run in ["r1", "r2"] {
        host.ok("start", params(run, &["mcp.fx.pid"])).await;
        let events = drive(&host, run, &[call("mcp.fx.pid", json!({}))]).await;
        pids.push(pid(&events[1]));
        #[cfg(target_os = "linux")]
        eventually_gone(pids[pids.len() - 1]).await;
    }
    assert_ne!(pids[0], pids[1]);
    host.close().await;
    host.assert_clean();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn servers_are_started_through_the_worker_launcher() {
    if !python() {
        return;
    }
    let host = Host::with(
        RuntimeOptions::new(settings(json!({"effects": []})))
            .with_worker_launcher(env!("CARGO_BIN_EXE_reins-runtime")),
    );
    host.hello(json!({"controllers": [{"name": "ctl"}]})).await;
    host.ok("start", params("r1", &["mcp.fx.pid"])).await;
    let events = drive(&host, "r1", &[call("mcp.fx.pid", json!({}))]).await;
    let server = pid(&events[1]);
    // The launcher executed the server in its place, after asking for SIGKILL when its parent
    // (this process) dies.
    let status = std::fs::read_to_string(format!("/proc/{server}/status")).unwrap();
    let parent = status
        .lines()
        .find_map(|line| line.strip_prefix("PPid:"))
        .unwrap()
        .trim()
        .parse::<u32>()
        .unwrap();
    assert_eq!(parent, std::process::id());
    let cmdline = std::fs::read(format!("/proc/{server}/cmdline")).unwrap();
    assert!(String::from_utf8_lossy(&cmdline).contains("mcp_server.py"));
    host.close().await;
    host.assert_clean();
    eventually_gone(server).await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn a_run_naming_a_tool_no_server_offers_is_refused() {
    if !python() {
        return;
    }
    let host = Host::with(RuntimeOptions::new(settings(json!({}))));
    host.hello(json!({"controllers": [{"name": "ctl"}]})).await;
    let error = host
        .err("start", params("r1", &["mcp.fx.echo", "mcp.fx.nope"]))
        .await;
    assert_eq!(error["code"], "validation_failed", "{error}");
    assert_eq!(error["data"]["path"], "/config/tools/1");
    assert!(error["message"]
        .as_str()
        .unwrap()
        .contains("does not offer a tool nope"));
    let error = host
        .err("start", params("r2", &["mcp.fx.remote_ref"]))
        .await;
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("cannot be used"),
        "{error}"
    );
    // A server name that is not in the settings: the engine finds no such tool.
    let error = host.err("start", params("r3", &["mcp.other.echo"])).await;
    assert_eq!(error["code"], "validation_failed");
    assert!(error["message"]
        .as_str()
        .unwrap()
        .contains("mcp.other.echo"));
    host.close().await;
    host.assert_clean();

    // A server that cannot be started.
    let mut broken = settings(json!({}));
    broken.mcp.servers.get_mut("fx").unwrap().command =
        vec!["python3".into(), "-c".into(), "raise SystemExit(3)".into()];
    let host = Host::with(RuntimeOptions::new(broken));
    host.hello(json!({"controllers": [{"name": "ctl"}]})).await;
    let error = host.err("start", params("r1", &["mcp.fx.echo"])).await;
    assert_eq!(error["code"], "validation_failed");
    assert_eq!(error["data"]["path"], "/config/tools/0");
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("could not be started"),
        "{error}"
    );
    host.close().await;
    host.assert_clean();
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn a_tool_the_host_provides_as_well_is_refused() {
    if !python() {
        return;
    }
    let host = Host::with(RuntimeOptions::new(settings(json!({}))));
    host.hello(json!({
        "controllers": [{"name": "ctl"}],
        "tools": [{
            "name": "mcp.fx.echo",
            "description": "Another echo.",
            "input_schema": {"type": "object"},
            "effects": [],
            "idempotent": true
        }]
    }))
    .await;
    let error = host.err("start", params("r1", &["mcp.fx.echo"])).await;
    assert_eq!(error["code"], "validation_failed");
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("provided twice: by the host and the MCP server fx"),
        "{error}"
    );
    host.close().await;
    host.assert_clean();
}

#[tokio::test]
async fn settings_naming_a_missing_program_fail_the_setup() {
    let settings = Settings::from_json(
        r#"{"mcp": {"servers": {"fx": {"command": ["reins-no-such-mcp-server"]}}}}"#,
    )
    .unwrap();
    let (_host, runtime) = tokio::io::duplex(1024);
    let (reader, writer) = tokio::io::split(runtime);
    let outcome = tokio::time::timeout(
        WAIT,
        reins_runtime::serve(reader, writer, RuntimeOptions::new(settings)),
    )
    .await
    .unwrap();
    match outcome {
        Err(RuntimeError::Setup(message)) => {
            assert!(message.contains("mcp.servers.fx.command.0"), "{message}")
        }
        other => panic!("expected a setup error, got {other:?}"),
    }
    let settings = Settings::from_json(
        r#"{"mcp": {"servers": {"fx": {"command": ["python3"], "env": {"X": {"from": "REINS_MCP_SURELY_UNSET"}}}}}}"#,
    )
    .unwrap();
    let (_host, runtime) = tokio::io::duplex(1024);
    let (reader, writer) = tokio::io::split(runtime);
    match reins_runtime::serve(reader, writer, RuntimeOptions::new(settings)).await {
        Err(RuntimeError::Setup(message)) => {
            assert!(message.contains("REINS_MCP_SURELY_UNSET"), "{message}")
        }
        other => panic!("expected a setup error, got {other:?}"),
    }
}
