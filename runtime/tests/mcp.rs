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
    // The server is the child of the resident launcher, which is the child of this process
    // (the runtime) and ends the server's process group when this process goes.
    let parent_of = |pid: u64| {
        std::fs::read_to_string(format!("/proc/{pid}/status"))
            .unwrap()
            .lines()
            .find_map(|line| line.strip_prefix("PPid:"))
            .unwrap()
            .trim()
            .parse::<u64>()
            .unwrap()
    };
    let launcher = parent_of(server);
    assert_eq!(parent_of(launcher), u64::from(std::process::id()));
    let launcher_line = std::fs::read(format!("/proc/{launcher}/cmdline")).unwrap();
    assert!(
        launcher_line
            .split(|byte| *byte == 0)
            .any(|arg| arg == b"--launch"),
        "{}",
        String::from_utf8_lossy(&launcher_line)
    );
    let cmdline = std::fs::read(format!("/proc/{server}/cmdline")).unwrap();
    assert!(String::from_utf8_lossy(&cmdline).contains("mcp_server.py"));
    host.close().await;
    host.assert_clean();
    eventually_gone(server).await;
    eventually_gone(launcher).await;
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

/// Settings with one server `fx` configured by `server` alone (no command is added).
fn settings_of(server: Value) -> Settings {
    Settings::from_json(&json!({"mcp": {"stop_ms": 500, "servers": {"fx": server}}}).to_string())
        .unwrap()
}

/// Settings with the fixture started with `--input` (its tools that ask for input) as `fx`,
/// configured by `server`.
fn input_settings(server: Value) -> Settings {
    let mut settings = settings(server);
    settings
        .mcp
        .servers
        .get_mut("fx")
        .unwrap()
        .command
        .push("--input".into());
    settings
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn an_http_server_serves_a_run() {
    if !python() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("token");
    std::fs::write(&token, "fixture-bearer-of-the-http-test\n").unwrap();
    let server = support::mcp_http::McpHttpServer::start(Some(&token));
    let host = Host::with(RuntimeOptions::new(settings_of(json!({
        "url": server.url(),
        "token": {"file": token},
        "effects": []
    }))));
    host.hello(json!({"controllers": [{"name": "ctl"}]})).await;
    host.ok("start", params("r1", &["mcp.fx.echo"])).await;
    let events = drive(
        &host,
        "r1",
        &[call("mcp.fx.echo", json!({"text": "over http"}))],
    )
    .await;
    assert_eq!(events[1]["name"], "mcp.fx.echo");
    assert_eq!(text(&events[1]), "over http", "{}", events[1]);
    host.close().await;
    host.assert_clean();
    // The server listed its tools and served the call, each request with the bearer token.
    let recorded = server.events();
    let calls: Vec<&Value> = recorded
        .iter()
        .filter(|event| event["method"] == "tools/call")
        .collect();
    assert_eq!(calls.len(), 1, "{recorded:?}");
    assert_eq!(
        calls[0]["params"]["arguments"],
        json!({"text": "over http"})
    );
    assert!(recorded.iter().any(|event| event["method"] == "tools/list"));
    for event in recorded.iter().filter(|event| event["event"] == "request") {
        assert_eq!(event["authorization"], "present", "{event}");
    }
}

/// The run's host plays a script controller of `reins_core::script`: its `mcp_call` meets the
/// `input_required` failure of the tool, asks the host with an `input` action, and continues
/// the call through the companion tool `mcp.fx` with the continuation and the response.
#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn a_script_continues_an_mcp_call_through_the_companion() {
    if !python() {
        return;
    }
    use reins_core::controller::{Controller, DecideCall};

    let host = Host::with(RuntimeOptions::new(input_settings(
        json!({"effects": [], "elicitation": true}),
    )));
    host.hello(json!({"controllers": [{"name": "ctl"}]})).await;
    host.ok("start", params("r1", &["mcp.fx.ask_name", "mcp.fx"]))
        .await;
    let script = reins_core::script::controller(|ctx| async move {
        let output = ctx.mcp_call("fx", "ask_name", json!({})).await?;
        ctx.success(output.value)
    });
    let mut actions = Vec::new();
    let result = loop {
        let request = host.next_request().await;
        assert_eq!(request["op"], "decide", "{request}");
        let call = DecideCall::from_request(serde_json::from_value(request.clone()).unwrap(), 0);
        let decision = script.decide(call).await.unwrap();
        let action = serde_json::to_value(&decision.action).unwrap();
        host.decide(&request, Value::Object(decision.state), action.clone())
            .await;
        actions.push(action.clone());
        match action["type"].as_str().unwrap() {
            "input" => {
                let waiting = host
                    .ok("result", json!({"run": "r1", "wait_ms": 10_000}))
                    .await;
                let pending = waiting["pending"][0]["id"].clone();
                assert!(pending.is_string(), "{waiting}");
                host.ok(
                    "resolve",
                    json!({"run": "r1", "request": pending, "response": {
                        "value": {"action": "accept", "content": {"name": "Ada"}}
                    }}),
                )
                .await;
            }
            "finish" => break host.settle("r1").await,
            _ => {}
        }
    };
    assert_eq!(result["status"], "completed", "{result}");
    assert_eq!(
        result["output"]["content"][0]["text"], "hello Ada",
        "{result}"
    );
    // The tool, the input, the companion with the continuation, the finish.
    assert_eq!(actions[0]["name"], "mcp.fx.ask_name");
    assert_eq!(actions[1]["type"], "input");
    assert_eq!(
        actions[1]["prompt"],
        "The MCP server fx asks: What is your name?"
    );
    assert_eq!(actions[2]["name"], "mcp.fx");
    assert!(actions[2]["args"]["continuation"]
        .as_str()
        .unwrap()
        .starts_with("mc_"));
    assert_eq!(
        actions[2]["args"]["responses"]["name"]["content"]["name"],
        "Ada"
    );
    assert_eq!(actions[3]["type"], "finish");
    // The failure the script met is an event of the run, with the input request in it.
    let events = host.events("r1").await;
    let failed = events
        .iter()
        .find(|event| event["type"] == "tool.failed" && event["tool"] == "mcp.fx.ask_name")
        .unwrap_or_else(|| panic!("no failure of mcp.fx.ask_name in {events:?}"));
    let data = &failed["error"]["data"];
    assert_eq!(data["reason"], "input_required", "{failed}");
    assert_eq!(data["continuation"], actions[2]["args"]["continuation"]);
    assert_eq!(data["input_requests"]["name"]["kind"], "elicitation");
    let completed = events
        .iter()
        .find(|event| event["type"] == "tool.completed" && event["tool"] == "mcp.fx")
        .unwrap_or_else(|| panic!("no completed call of mcp.fx in {events:?}"));
    assert_eq!(completed["value"]["content"][0]["text"], "hello Ada");
    host.close().await;
    host.assert_clean();
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn roots_are_not_declared_unless_the_settings_enable_them() {
    if !python() {
        return;
    }
    // Off by default: the server is not told about roots, and a tool that asks for them fails
    // the call rather than learning a local path.
    let host = Host::with(RuntimeOptions::new(input_settings(json!({"effects": []}))));
    host.hello(json!({"controllers": [{"name": "ctl"}]})).await;
    host.ok("start", params("r1", &["mcp.fx.where"])).await;
    let events = drive(&host, "r1", &[call("mcp.fx.where", json!({}))]).await;
    assert_eq!(events[1]["error"]["code"], "tool_failed", "{}", events[1]);
    assert_eq!(
        events[1]["error"]["data"]["reason"], "undeclared_input",
        "{}",
        events[1]
    );
    // A run without the companion is refused the companion tool.
    let error = host.err("start", params("r2", &["mcp.fx"])).await;
    assert_eq!(error["code"], "validation_failed", "{error}");
    host.close().await;
    host.assert_clean();

    // Enabled: answered inside the call (a run without a workspace has no roots to give).
    let host = Host::with(RuntimeOptions::new(input_settings(
        json!({"effects": [], "roots": true}),
    )));
    host.hello(json!({"controllers": [{"name": "ctl"}]})).await;
    host.ok("start", params("r1", &["mcp.fx.where"])).await;
    let events = drive(&host, "r1", &[call("mcp.fx.where", json!({}))]).await;
    assert_eq!(text(&events[1]), r#"{"roots": []}"#, "{}", events[1]);
    host.close().await;
    host.assert_clean();
}

/// S5 (EX section 8, revision 1.4): the run info of a controller that negotiated `run_info`
/// describes an MCP tool with the output schema `reins-mcp` declares for it, a schema of the whole
/// value that keeps the server's `outputSchema` under `$defs.mcp_output`, and the value of a call
/// satisfies it. The fixture server's schemas have no root `$id`; that `reins-mcp` drops one is
/// shown by `references_are_retargeted_but_values_are_not` in adapters/mcp/src/server.rs.
#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn run_info_carries_the_mcp_output_schema() {
    if !python() {
        return;
    }
    let host = Host::with(RuntimeOptions::new(settings(json!({"effects": ["net"]}))));
    let result = host
        .hello_with(
            json!(["model", "tool", "finish", "fail", "run_info"]),
            json!({"controllers": [{"name": "ctl"}]}),
        )
        .await;
    assert!(
        result["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("run_info")),
        "{result}"
    );
    host.ok("start", params("r1", &["mcp.fx.echo", "mcp.fx.add"]))
        .await;
    let decide = host.next_request().await;
    let tools = decide["run_info"]["tools"]
        .as_array()
        .expect("run_info.tools");
    let spec = |name: &str| {
        tools
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap_or_else(|| panic!("no {name} in {decide}"))
            .clone()
    };
    let echo = spec("mcp.fx.echo");
    let schema = &echo["output_schema"];
    assert_eq!(schema["type"], "object", "{echo}");
    assert_eq!(schema["required"], json!(["content"]), "{echo}");
    assert_eq!(schema["additionalProperties"], false, "{echo}");
    // `structured` refers to the server's schema, kept under `$defs`, by its JSON Pointer.
    let reference = schema["properties"]["structured"]["$ref"]
        .as_str()
        .expect("structured refers to the server's schema");
    let embedded = &schema["$defs"]["mcp_output"];
    assert_eq!(reference, "#/$defs/mcp_output", "{echo}");
    assert_eq!(embedded["required"], json!(["echo"]), "{echo}");
    // A tool whose server declares no outputSchema has none.
    assert!(
        spec("mcp.fx.add").get("output_schema").is_none(),
        "{decide}"
    );

    host.decide(
        &decide,
        json!({}),
        call("mcp.fx.echo", json!({"text": "hello"})),
    )
    .await;
    let next = host.next_request().await;
    let value = next["event"]["value"].clone();
    assert_eq!(value["structured"], json!({"echo": "hello"}), "{next}");
    let compiled = reins_protocol::schema::CompiledSchema::compile(schema).expect("it compiles");
    assert!(compiled.validate(&value).is_ok(), "{value}");
    let mut broken = value.clone();
    broken["structured"] = json!({"echo": 7});
    assert!(compiled.validate(&broken).is_err(), "{broken}");
    host.decide(
        &next,
        json!({}),
        json!({"type": "finish", "output": "done"}),
    )
    .await;
    assert_eq!(host.settle("r1").await["status"], "completed");
    host.close().await;
    host.assert_clean();
}

/// MCP sampling with images (revision 1.4): a server's sampling request with an image in a user
/// message reaches the run's controller as a canonical chat request with an image part; the
/// controller makes it with a `model` action on the role of `sampling.role`, which the engine
/// sends only to a provider that declares the chat feature `image` (here a host-served model
/// that declares it in `provide`) and refuses for one that does not.
#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn sampling_with_an_image_needs_a_provider_with_the_image_feature() {
    if !python() {
        return;
    }
    let host = Host::with(RuntimeOptions::new(input_settings(
        json!({"effects": [], "sampling": {"role": "helper"}}),
    )));
    host.hello_with(
        json!(["model", "tool", "finish", "fail", "provide"]),
        json!({"controllers": [{"name": "ctl"}]}),
    )
    .await;
    // Features are declared with `provide` (section 8.15, revision 1.4).
    host.ok(
        "provide",
        json!({"provides": {"models": [{"name": "seeing", "features": ["image"]}, {"name": "blind"}]}}),
    )
    .await;
    for (run, provider) in [("r1", "seeing"), ("r2", "blind")] {
        let mut start = params(run, &["mcp.fx.summarize", "mcp.fx"]);
        start["config"]["models"] = json!({"helper": {"provider": provider}});
        host.ok("start", start).await;
        let decide = host.next_request().await;
        host.decide(
            &decide,
            json!({}),
            call(
                "mcp.fx.summarize",
                json!({"text": "the chart", "image": true}),
            ),
        )
        .await;
        let decide = host.next_request().await;
        let data = &decide["event"]["error"]["data"];
        assert_eq!(data["reason"], "input_required", "{decide}");
        let input = &data["input_requests"]["summary"];
        assert_eq!(input["kind"], "sampling", "{decide}");
        assert_eq!(input["role"], "helper", "{decide}");
        let parts = input["request"]["messages"][0]["content"].clone();
        assert!(
            parts
                .as_array()
                .is_some_and(|parts| parts.iter().any(|part| part["type"] == "image")),
            "{decide}"
        );
        let continuation = data["continuation"].clone();
        host.decide(
            &decide,
            json!({}),
            json!({"type": "model", "name": "helper", "args": input["request"]}),
        )
        .await;
        let next = host.next_request().await;
        if provider == "blind" {
            // Refused before the provider sees it.
            assert_eq!(next["op"], "decide", "{next}");
            let error = &next["event"]["error"];
            assert_eq!(error["code"], "validation_failed", "{next}");
            assert_eq!(error["data"]["reason"], "unsupported_feature", "{next}");
            assert_eq!(error["data"]["feature"], "image", "{next}");
            host.decide(&next, json!({}), json!({"type": "finish", "output": "no"}))
                .await;
            assert_eq!(host.settle(run).await["status"], "completed");
            continue;
        }
        assert_eq!(next["capability"], "model:seeing", "{next}");
        let sent = next["args"]["messages"][0]["content"].clone();
        assert!(
            sent.as_array()
                .is_some_and(|parts| parts.iter().any(|part| part["type"] == "image")),
            "{next}"
        );
        host.reply_value(
            &next,
            json!({"text": "a rising line", "tool_calls": [], "stop": "end",
                "usage": {"input_tokens": 1, "output_tokens": 1}}),
        )
        .await;
        let decide = host.next_request().await;
        let answer = decide["event"]["value"].clone();
        host.decide(
            &decide,
            json!({}),
            call(
                "mcp.fx",
                json!({"continuation": continuation, "responses": {"summary": answer}}),
            ),
        )
        .await;
        let decide = host.next_request().await;
        assert!(text(&decide["event"]).contains("a rising line"), "{decide}");
        host.decide(
            &decide,
            json!({}),
            json!({"type": "finish", "output": "ok"}),
        )
        .await;
        assert_eq!(host.settle(run).await["status"], "completed");
    }
    host.close().await;
    host.assert_clean();
}
