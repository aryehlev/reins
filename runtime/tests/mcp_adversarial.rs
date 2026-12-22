//! MCP servers through the runtime, against hostile settings and servers: a tool whose effects
//! the settings do not declare runs only when the host allows it explicitly; servers with the
//! same tool names stay apart; a server gets the environment baseline and its `env` and nothing
//! else of the runtime's environment (through the real binary and its launcher); servers that
//! crash while starting or in the middle of a call; a runtime that shuts down while a call is in
//! flight leaves no process behind.

mod support;

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use reins_runtime::{RuntimeOptions, Settings};
use serde_json::{json, Value};
use support::*;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

/// Whether python3 can run the fixture servers. A missing python3 fails the tests loudly;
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
        "the MCP tests need python3 for the fixture servers of reins-mcp; install it, or set \
         REINS_SKIP_PYTHON_TESTS=1 to skip them explicitly"
    );
}

/// A fixture server of reins-mcp: `mcp_server.py` or `hostile_server.py`.
fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../adapters/mcp/tests/fixtures")
        .join(name)
}

/// The entry of a server running the fixture `script` with `args`, merged with `extra`.
fn server(script: &str, args: &[&str], extra: Value) -> Value {
    let mut command = vec![json!("python3"), json!(fixture(script).to_str().unwrap())];
    command.extend(args.iter().map(|arg| json!(arg)));
    let mut entry = json!({"command": command});
    for (key, value) in extra.as_object().unwrap() {
        entry[key] = value.clone();
    }
    entry
}

fn settings(servers: Value) -> Settings {
    Settings::from_json(
        &json!({"mcp": {"stop_ms": 500, "init_ms": 15000, "servers": servers}}).to_string(),
    )
    .unwrap()
}

/// The events a fixture recorded in `dir`.
fn recorded(dir: &Path) -> Vec<Value> {
    std::fs::read_to_string(dir.join("events.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// The names of the tools a fixture was asked to call (either fixture's record).
fn called(dir: &Path) -> Vec<String> {
    recorded(dir)
        .into_iter()
        .filter_map(|event| {
            if event["event"] == "request" && event["method"] == "tools/call" {
                Some(event["params"]["name"].as_str()?.to_owned())
            } else if event["event"] == "call" {
                Some(event["name"].as_str()?.to_owned())
            } else {
                None
            }
        })
        .collect()
}

fn call(tool: &str, args: Value) -> Value {
    json!({"type": "tool", "name": tool, "args": args})
}

/// Start `run` with the host controller, `config` merged into the defaults, and `workspace`.
async fn start(host: &Host, run: &str, config: Value, workspace: Option<Value>) {
    let mut full = json!({
        "version": 1,
        "controller": {"kind": "host", "name": "ctl"},
    });
    for (key, value) in config.as_object().unwrap() {
        full[key] = value.clone();
    }
    host.ok(
        "start",
        start_params(run, json!({"goal": "test"}), full, workspace),
    )
    .await;
}

/// Answer the first decide request of `run` with `action` and return the event the next decide
/// request carries, then finish the run; `None` when the run stops for an approval instead.
async fn one_step(host: &Host, run: &str, action: Value) -> Option<Value> {
    let first = host.next_request().await;
    assert_eq!(first["op"], "decide", "{first}");
    host.decide(&first, json!({}), action).await;
    let second = host.try_next_request(Duration::from_secs(5)).await?;
    assert_eq!(second["op"], "decide", "{second}");
    let event = second["event"].clone();
    host.decide(
        &second,
        json!({}),
        json!({"type": "finish", "output": "done"}),
    )
    .await;
    let result = host.settle(run).await;
    assert_eq!(result["status"], "completed", "{result}");
    Some(event)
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
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the process {pid} is still running");
}

const EVERY_GRANT: [&str; 5] = ["fs.read", "fs.write", "exec", "net", "model"];

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn a_tool_of_undeclared_effects_runs_only_when_the_host_allows_it_explicitly() {
    if !python() {
        return;
    }
    let record = tempfile::tempdir().unwrap();
    let host = Host::with(RuntimeOptions::new(settings(json!({
        "fx": server("mcp_server.py", &["--record", record.path().to_str().unwrap()], json!({}))
    }))));
    host.hello(json!({"controllers": [{"name": "ctl"}]})).await;
    let workspace = || Some(shout_workspace(&["fs.read", "fs.write", "exec"]));
    // `peek` claims to be read-only in its annotations; the settings declare nothing, so it
    // has every effect class, whatever the server says.
    let denied = [
        // Every grant, every workspace grant, no policy: the default policy denies.
        (
            "no policy",
            json!({"grants": EVERY_GRANT}),
            workspace(),
            "policy",
        ),
        // Rules for some effect classes only.
        (
            "effect rules",
            json!({"grants": EVERY_GRANT, "policy": {"default": "deny", "rules": [
                {"effect": "fs.read", "decision": "allow"},
                {"effect": "net", "decision": "allow"},
                {"effect": "model", "decision": "allow"}
            ]}}),
            workspace(),
            "policy",
        ),
        // Everything allowed but one class.
        (
            "all but exec",
            json!({"grants": EVERY_GRANT, "policy": {"default": "allow", "rules": [
                {"effect": "exec", "decision": "deny"}
            ]}}),
            workspace(),
            "policy",
        ),
        // A rule allowing another MCP tool by name.
        (
            "another tool",
            json!({"grants": EVERY_GRANT, "policy": {"default": "deny", "rules": [
                {"tool": "mcp.fx.echo", "decision": "allow"},
                {"tool": "mcp.fy.*", "decision": "allow"}
            ]}}),
            workspace(),
            "policy",
        ),
        // A path rule: the tool cannot tell its paths, so the rule never matches.
        (
            "path rule",
            json!({"grants": EVERY_GRANT, "policy": {"default": "deny", "rules": [
                {"paths": ["**"], "decision": "allow"}
            ]}}),
            workspace(),
            "policy",
        ),
        // Policy allows everything, but no workspace grants fs.read, fs.write or exec.
        (
            "no workspace",
            json!({"grants": EVERY_GRANT, "policy": {"default": "allow"}}),
            None,
            "grants",
        ),
        // Policy allows everything, but the run does not grant model.
        (
            "one grant short",
            json!({"grants": ["fs.read", "fs.write", "exec", "net"], "policy": {"default": "allow"}}),
            workspace(),
            "grants",
        ),
    ];
    for (index, (case, mut config, workspace, source)) in denied.into_iter().enumerate() {
        config["tools"] = json!(["mcp.fx.peek", "mcp.fx.echo"]);
        let run = format!("r{index}");
        start(&host, &run, config, workspace).await;
        let event = one_step(&host, &run, call("mcp.fx.peek", json!({})))
            .await
            .unwrap_or_else(|| panic!("{case}: the run stopped"));
        assert_eq!(event["type"], "tool", "{case}: {event}");
        assert_eq!(event["error"]["code"], "denied", "{case}: {event}");
        assert_eq!(event["error"]["data"]["source"], source, "{case}: {event}");
    }

    // A tool the run does not name is not called either, whatever the policy.
    start(
        &host,
        "unnamed",
        json!({"tools": ["mcp.fx.echo"], "grants": EVERY_GRANT, "policy": {"default": "allow"}}),
        workspace(),
    )
    .await;
    let event = one_step(&host, "unnamed", call("mcp.fx.peek", json!({})))
        .await
        .unwrap();
    assert_eq!(event["error"]["code"], "not_found", "{event}");

    // Deferred: the host is asked, says no, and the tool does not run.
    start(
        &host,
        "deferred",
        json!({"tools": ["mcp.fx.peek"], "grants": EVERY_GRANT, "policy": {"default": "defer"}}),
        workspace(),
    )
    .await;
    assert!(one_step(&host, "deferred", call("mcp.fx.peek", json!({})))
        .await
        .is_none());
    let result = host.settle("deferred").await;
    assert_eq!(result["status"], "awaiting_approval", "{result}");
    let request = result["pending"][0]["id"].as_str().unwrap().to_owned();
    host.ok(
        "resolve",
        json!({"run": "deferred", "request": request, "response": {"decision": "deny"}}),
    )
    .await;
    let next = host.next_request().await;
    assert_eq!(next["event"]["error"]["code"], "denied", "{next}");
    host.decide(
        &next,
        json!({}),
        json!({"type": "finish", "output": "done"}),
    )
    .await;
    assert_eq!(host.settle("deferred").await["status"], "completed");

    assert!(
        called(record.path()).is_empty(),
        "the server was asked to run {:?}",
        called(record.path())
    );

    // A rule naming the tool, with every grant it needs: it runs.
    start(
        &host,
        "allowed",
        json!({"tools": ["mcp.fx.peek"], "grants": EVERY_GRANT, "policy": {"default": "deny", "rules": [
            {"tool": "mcp.fx.peek", "decision": "allow"}
        ]}}),
        workspace(),
    )
    .await;
    let event = one_step(&host, "allowed", call("mcp.fx.peek", json!({})))
        .await
        .unwrap();
    assert_eq!(event["value"]["content"][0]["text"], "peek", "{event}");
    assert_eq!(called(record.path()), ["peek"]);
    host.close().await;
    host.assert_clean();
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn servers_with_the_same_tool_names_stay_apart() {
    if !python() {
        return;
    }
    let (fx_record, fy_record) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let host = Host::with(RuntimeOptions::new(settings(json!({
        "fx": server("mcp_server.py", &["--record", fx_record.path().to_str().unwrap()], json!({"effects": []})),
        "fy": server("mcp_server.py", &["--record", fy_record.path().to_str().unwrap()], json!({})),
    }))));
    host.hello(json!({"controllers": [{"name": "ctl"}]})).await;
    let tools = json!([
        "mcp.fx.echo",
        "mcp.fy.echo",
        "mcp.fx.dotted.name",
        "mcp.fy.dotted.name"
    ]);
    let grants = json!(["net", "model"]);
    let policy = json!({"default": "allow"});
    let cases = [
        ("mcp.fx.echo", json!({"text": "to fx"})),
        ("mcp.fx.dotted.name", json!({})),
        ("mcp.fy.echo", json!({"text": "to fy"})),
        ("mcp.fy.dotted.name", json!({})),
    ];
    let mut events = Vec::new();
    for (index, (tool, args)) in cases.into_iter().enumerate() {
        let run = format!("r{index}");
        start(
            &host,
            &run,
            json!({"tools": tools, "grants": grants, "policy": policy}),
            None,
        )
        .await;
        events.push(one_step(&host, &run, call(tool, args)).await.unwrap());
    }
    // fx declares its tools effect-free; fy declares nothing, so its tools of the same names
    // have every effect class and the run (net and model only) denies them.
    assert_eq!(events[0]["value"]["content"][0]["text"], "to fx");
    assert_eq!(events[1]["value"]["content"][0]["text"], "dotted.name");
    assert_eq!(events[2]["error"]["code"], "denied", "{}", events[2]);
    assert_eq!(events[3]["error"]["code"], "denied", "{}", events[3]);
    assert_eq!(called(fx_record.path()), ["echo", "dotted.name"]);
    assert!(called(fy_record.path()).is_empty());
    host.close().await;
    host.assert_clean();
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn servers_that_crash_while_starting_or_in_a_call() {
    if !python() {
        return;
    }
    let record = tempfile::tempdir().unwrap();
    let state = record.path().to_str().unwrap();
    // The second process crashes at tools/list: the first serves r1 until it crashes in a call;
    // the next call cannot start a server, and neither can the next run.
    let host = Host::with(RuntimeOptions::new(settings(json!({
        "fx": server(
            "hostile_server.py",
            &["--state", state, "--crash-at", "tools/list", "--crash-from", "2"],
            json!({"effects": []})
        )
    }))));
    host.hello(json!({"controllers": [{"name": "ctl"}]})).await;
    let config = json!({"tools": ["mcp.fx.echo", "mcp.fx.crash"], "grants": [], "policy": {"default": "allow"}});
    start(&host, "r1", config.clone(), None).await;
    let first = host.next_request().await;
    host.decide(&first, json!({}), call("mcp.fx.crash", json!({})))
        .await;
    let second = host.next_request().await;
    assert_eq!(
        second["event"]["error"]["code"], "unknown_outcome",
        "{second}"
    );
    host.decide(
        &second,
        json!({}),
        call("mcp.fx.echo", json!({"text": "x"})),
    )
    .await;
    let third = host.next_request().await;
    let error = &third["event"]["error"];
    assert_eq!(error["code"], "tool_failed", "{third}");
    assert_eq!(error["retryable"], true, "{third}");
    assert_eq!(error["data"]["reason"], "server_unavailable", "{third}");
    host.decide(
        &third,
        json!({}),
        json!({"type": "finish", "output": "done"}),
    )
    .await;
    assert_eq!(host.settle("r1").await["status"], "completed");
    let error = host
        .err(
            "start",
            start_params(
                "r2",
                json!({"goal": "test"}),
                {
                    let mut full =
                        json!({"version": 1, "controller": {"kind": "host", "name": "ctl"}});
                    for (key, value) in config.as_object().unwrap() {
                        full[key] = value.clone();
                    }
                    full
                },
                None,
            ),
        )
        .await;
    assert_eq!(error["code"], "validation_failed", "{error}");
    assert!(
        error["message"].as_str().unwrap().contains("tools/list"),
        "{error}"
    );
    host.close().await;
    host.assert_clean();
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn a_runtime_that_stops_with_a_call_in_flight_leaves_no_process_behind() {
    if !python() {
        return;
    }
    let record = tempfile::tempdir().unwrap();
    let host = Host::with(RuntimeOptions::new(settings(json!({
        "fx": server(
            "mcp_server.py",
            &["--record", record.path().to_str().unwrap(), "--ignore-term"],
            json!({"effects": []})
        )
    }))));
    host.hello(json!({"controllers": [{"name": "ctl"}]})).await;
    start(
        &host,
        "r1",
        json!({"tools": ["mcp.fx.spawn_child", "mcp.fx.pid", "mcp.fx.slow"], "grants": [], "policy": {"default": "allow"}}),
        None,
    )
    .await;
    let mut pids = Vec::new();
    let mut request = host.next_request().await;
    for tool in ["mcp.fx.spawn_child", "mcp.fx.pid"] {
        host.decide(&request, json!({}), call(tool, json!({})))
            .await;
        request = host.next_request().await;
        let text = request["event"]["value"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("{request}"));
        let value: Value = serde_json::from_str(text).unwrap();
        pids.push(value["child"].as_u64().or(value["pid"].as_u64()).unwrap());
    }
    host.decide(
        &request,
        json!({}),
        call("mcp.fx.slow", json!({"ms": 60000})),
    )
    .await;
    for _ in 0..500 {
        if called(record.path()).contains(&"slow".to_owned()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(called(record.path()).contains(&"slow".to_owned()));
    let began = Instant::now();
    host.close().await;
    assert!(
        began.elapsed() < Duration::from_secs(15),
        "{:?}",
        began.elapsed()
    );
    #[cfg(target_os = "linux")]
    for pid in pids {
        eventually_gone(pid).await;
    }
}

/// Three servers that run on after their input was closed and ignore SIGTERM, with the default
/// `mcp.stop_ms` of 2 s, which holds twice: one after another they would take 12 s. The limit of the
/// shutdown, here 22 s, is not what ends them.
#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn servers_that_do_not_stop_are_stopped_at_the_same_time() {
    if !python() {
        return;
    }
    for scope in ["runtime", "run"] {
        let entry = || {
            server(
                "mcp_server.py",
                &["--linger", "--ignore-term"],
                json!({"effects": [], "scope": scope}),
            )
        };
        let servers = json!({"a": entry(), "b": entry(), "c": entry()});
        let settings = json!({
            "mcp": {"init_ms": 15000, "servers": servers},
            "workers": {"stop_ms": 20000},
        });
        let host = Host::with(RuntimeOptions::new(
            Settings::from_json(&settings.to_string()).unwrap(),
        ));
        host.hello(json!({"controllers": [{"name": "ctl"}]})).await;
        let tools = ["mcp.a.pid", "mcp.b.pid", "mcp.c.pid"];
        let config = json!({"tools": tools, "grants": [], "policy": {"default": "allow"}});
        start(&host, "r1", config, None).await;
        host.next_request().await;
        let began = Instant::now();
        host.close().await;
        let took = began.elapsed();
        assert!(took < Duration::from_secs(8), "scope {scope}: {took:?}");
        host.assert_clean();
    }
}

/// The variables the runtime passes to a server: the baseline of protocol section 9 and the
/// server's `env`.
const BASELINE: [&str; 6] = ["PATH", "HOME", "LANG", "LC_ALL", "TZ", "TMPDIR"];

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn the_binary_gives_a_server_the_baseline_and_its_env_only() {
    if !python() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let settings_file = dir.path().join("settings.json");
    std::fs::write(
        &settings_file,
        json!({"mcp": {"servers": {"fx": server(
            "mcp_server.py",
            &[],
            json!({
                "effects": [],
                "env": {"REINS_FX_PLAIN": "1", "REINS_FX_COPIED": {"from": "REINS_FX_SOURCE"}, "HOME": "/elsewhere"}
            })
        )}}})
        .to_string(),
    )
    .unwrap();
    let path = std::env::var("PATH").unwrap_or_default();
    let mut child = Command::new(env!("CARGO_BIN_EXE_reins-runtime"))
        .args(["--settings", settings_file.to_str().unwrap()])
        .env_clear()
        .env("PATH", &path)
        .env("HOME", dir.path())
        .env("LANG", "C.UTF-8")
        .env("TZ", "UTC")
        .env("REINS_FX_SOURCE", "copied value")
        .env("REINS_FX_NOT_PASSED", "a value no server may see")
        .env("ANTHROPIC_API_KEY", "not-a-real-key")
        .env("LD_PRELOAD", "")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let messages = [
        json!({"v": 1, "id": "h1", "op": "hello", "params": {
            "protocol": {"min": 1, "max": 1},
            "host": {"name": "test-host", "version": "0.0.1"},
            "capabilities": ["model", "tool", "finish", "fail"],
            "provides": {"controllers": [{"name": "ctl"}]},
        }}),
        json!({"v": 1, "id": "h2", "op": "start", "params": start_params(
            "r1",
            json!({"goal": "test"}),
            json!({"version": 1, "controller": {"kind": "host", "name": "ctl"}, "tools": ["mcp.fx.env"], "grants": [], "policy": {"default": "allow"}}),
            None,
        )}),
    ];
    for message in messages {
        stdin
            .write_all(format!("{message}\n").as_bytes())
            .await
            .unwrap();
    }
    stdin.flush().await.unwrap();
    let mut env = None;
    while env.is_none() {
        let line = tokio::time::timeout(WAIT, lines.next_line())
            .await
            .expect("a line from the runtime")
            .unwrap()
            .expect("the output is open");
        let message: Value = serde_json::from_str(&line).unwrap();
        if message["op"] == "decide" {
            let action = if message["event"]["type"] == "tool" {
                let text = message["event"]["value"]["content"][0]["text"]
                    .as_str()
                    .unwrap_or_else(|| panic!("{message}"))
                    .to_owned();
                env = Some(serde_json::from_str::<Value>(&text).unwrap()["env"].clone());
                json!({"type": "finish", "output": "done"})
            } else {
                call("mcp.fx.env", json!({}))
            };
            let reply = json!({"v": 1, "id": message["id"], "state": {}, "action": action});
            stdin
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
            stdin.flush().await.unwrap();
        } else if message.get("error").is_some() {
            panic!("the runtime refused: {message}");
        }
    }
    drop(stdin);
    let status = tokio::time::timeout(WAIT, child.wait())
        .await
        .expect("the runtime exits")
        .unwrap();
    assert!(status.success(), "{status}");
    let env = env.unwrap();
    let names: Vec<&str> = env
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    for name in &names {
        assert!(
            BASELINE.contains(name)
                || name.starts_with("REINS_FX_")
                // macOS sets it in every process.
                || *name == "__CF_USER_TEXT_ENCODING",
            "the server sees {name}: {env}"
        );
    }
    assert_eq!(env["REINS_FX_PLAIN"], "1");
    assert_eq!(env["REINS_FX_COPIED"], "copied value");
    assert!(env.get("REINS_FX_SOURCE").is_none(), "{env}");
    assert!(env.get("REINS_FX_NOT_PASSED").is_none(), "{env}");
    assert_eq!(env["HOME"], "/elsewhere");
    assert_eq!(env["PATH"], path.as_str());
    assert_eq!(env["LANG"], "C.UTF-8");
    assert_eq!(env["TZ"], "UTC");
}

/// The process IDs of the starts a hostile fixture recorded in `dir`.
fn started_pids(dir: &Path) -> Vec<u64> {
    recorded(dir)
        .into_iter()
        .filter(|event| event["event"] == "start")
        .map(|event| event["pid"].as_u64().unwrap())
        .collect()
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn the_servers_of_a_run_are_stopped_however_it_ends() {
    if !python() {
        return;
    }
    let record = tempfile::tempdir().unwrap();
    let state = record.path().to_str().unwrap();
    let host = Host::with(RuntimeOptions::new(settings(json!({
        "fx": server("hostile_server.py", &["--state", state], json!({"effects": [], "scope": "run"}))
    }))));
    host.hello(json!({"controllers": [{"name": "ctl"}]})).await;

    // A start refused after the server was started (another tool does not exist).
    let error = host
        .err(
            "start",
            start_params(
                "refused",
                json!({"goal": "test"}),
                json!({"version": 1, "controller": {"kind": "host", "name": "ctl"}, "tools": ["mcp.fx.echo", "no_such_tool"], "grants": [], "policy": {"default": "allow"}}),
                None,
            ),
        )
        .await;
    assert!(
        error["message"].as_str().unwrap().contains("no_such_tool"),
        "{error}"
    );
    assert_eq!(started_pids(record.path()).len(), 1);
    #[cfg(target_os = "linux")]
    eventually_gone(started_pids(record.path())[0]).await;

    // A run cancelled while it waits for an approval.
    start(
        &host,
        "cancelled",
        json!({"tools": ["mcp.fx.echo"], "grants": [], "policy": {"default": "defer"}}),
        None,
    )
    .await;
    assert!(one_step(
        &host,
        "cancelled",
        call("mcp.fx.echo", json!({"text": "x"}))
    )
    .await
    .is_none());
    assert_eq!(
        host.settle("cancelled").await["status"],
        "awaiting_approval"
    );
    assert_eq!(started_pids(record.path()).len(), 2);
    host.ok("cancel", json!({"run": "cancelled"})).await;
    assert_eq!(host.settle("cancelled").await["status"], "cancelled");
    #[cfg(target_os = "linux")]
    eventually_gone(started_pids(record.path())[1]).await;

    // A run that fails.
    start(
        &host,
        "failed",
        json!({"tools": ["mcp.fx.echo"], "grants": [], "policy": {"default": "allow"}}),
        None,
    )
    .await;
    let first = host.next_request().await;
    host.decide(
        &first,
        json!({}),
        json!({"type": "fail", "error": {"code": "tool_failed", "message": "given up"}}),
    )
    .await;
    assert_eq!(host.settle("failed").await["status"], "failed");
    assert_eq!(started_pids(record.path()).len(), 3);
    #[cfg(target_os = "linux")]
    eventually_gone(started_pids(record.path())[2]).await;
    // Nothing called the tool.
    assert!(called(record.path()).is_empty());
    host.close().await;
    host.assert_clean();
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn a_runtime_that_stops_while_a_server_starts_stops_promptly() {
    if !python() {
        return;
    }
    let record = tempfile::tempdir().unwrap();
    let state = record.path().to_str().unwrap();
    let host = Host::with(RuntimeOptions::new(settings(json!({
        "fx": server("hostile_server.py", &["--state", state, "--start-delay-ms", "60000"], json!({"effects": []}))
    }))));
    host.hello(json!({"controllers": [{"name": "ctl"}]})).await;
    let starting = {
        let host = host.clone();
        tokio::spawn(async move {
            host.request(
                "start",
                start_params(
                    "r1",
                    json!({"goal": "test"}),
                    json!({"version": 1, "controller": {"kind": "host", "name": "ctl"}, "tools": ["mcp.fx.echo"], "grants": [], "policy": {"default": "allow"}}),
                    None,
                ),
            )
            .await
        })
    };
    for _ in 0..500 {
        if !started_pids(record.path()).is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let pid = started_pids(record.path())[0];
    let began = Instant::now();
    host.close().await;
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "the runtime took {:?} to stop",
        began.elapsed()
    );
    starting.abort();
    #[cfg(target_os = "linux")]
    eventually_gone(pid).await;
    let _ = pid;
}
