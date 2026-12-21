//! The model endpoint allowlist (`models.allow_endpoints`): a run configuration may point a
//! built-in live adapter at another endpoint only when the runtime's settings list it. The bearer
//! tokens of MCP servers reached over HTTP come from the settings' files and variables only, and
//! never leave the runtime except to their server.

mod support;

use reins_runtime::{RuntimeOptions, Settings};
use serde_json::{json, Value};
use support::*;

fn with_models(run: &str, models: Value) -> Value {
    let config = json!({
        "version": 1,
        "controller": {"kind": "host", "name": "ctl"},
        "models": models,
    });
    start_params(run, json!({}), config, None)
}

/// The run finishes at once: no model is called, so nothing leaves the machine.
async fn finishes(host: &Host, run: &str) {
    let decide = host.next_request().await;
    host.decide(&decide, json!({}), json!({"type": "finish"}))
        .await;
    assert_eq!(host.settle(run).await["status"], "completed");
}

#[tokio::test]
async fn an_endpoint_the_settings_do_not_list_refuses_start() {
    let host = Host::start();
    host.hello(json!({"controllers": [{"name": "ctl"}], "models": [{"name": "scripted"}]}))
        .await;

    let error = host
        .err(
            "start",
            with_models(
                "r1",
                json!({"coder": {"provider": "anthropic", "options": {"base_url": "https://models.example.test"}}}),
            ),
        )
        .await;
    assert_eq!(error["code"], "denied", "{error}");
    assert_eq!(
        error["data"]["path"],
        "/config/models/coder/options/base_url"
    );
    assert_eq!(error["data"]["reason"], "endpoint_not_allowed");
    assert_eq!(error["data"]["source"], "settings", "{error}");
    assert!(!error["message"].as_str().unwrap().contains("example"));

    // In a fallback too.
    let error = host
        .err(
            "start",
            with_models(
                "r2",
                json!({"coder": {"provider": "scripted", "fallback": [
                    {"provider": "openai", "model": "m", "options": {"base_url": "http://127.0.0.1:9/v1"}}
                ]}}),
            ),
        )
        .await;
    assert_eq!(error["code"], "denied", "{error}");
    assert_eq!(
        error["data"]["path"],
        "/config/models/coder/fallback/0/options/base_url"
    );
    assert_eq!(error["data"]["source"], "settings", "{error}");

    // A refused start leaves no run behind.
    let error = host.err("result", json!({"run": "r1"})).await;
    assert_eq!(error["code"], "not_found");

    // The default endpoint needs no listing, and a provider the host serves is not the
    // runtime's to guard.
    host.ok(
        "start",
        with_models(
            "r3",
            json!({"coder": {"provider": "anthropic", "options": {"max_retries": 0}}}),
        ),
    )
    .await;
    finishes(&host, "r3").await;
    host.ok(
        "start",
        with_models(
            "r4",
            json!({"coder": {"provider": "scripted", "options": {"base_url": "https://models.example.test"}}}),
        ),
    )
    .await;
    finishes(&host, "r4").await;
    host.close().await;
    host.assert_clean();
}

#[tokio::test]
async fn a_listed_endpoint_is_allowed() {
    let mut settings = Settings::default();
    settings.models.allow_endpoints = vec!["https://models.example.test/v1/".into()];
    let host = Host::with(RuntimeOptions::new(settings));
    host.hello(json!({"controllers": [{"name": "ctl"}]})).await;
    host.ok(
        "start",
        with_models(
            "r1",
            json!({"coder": {"provider": "openai", "model": "m",
                "options": {"base_url": "https://models.example.test/v1"}}}),
        ),
    )
    .await;
    finishes(&host, "r1").await;

    // Only that one.
    let error = host
        .err(
            "start",
            with_models(
                "r2",
                json!({"coder": {"provider": "openai", "model": "m",
                    "options": {"base_url": "https://models.example.test/v2"}}}),
            ),
        )
        .await;
    assert_eq!(error["code"], "denied");
    host.close().await;
    host.assert_clean();
}

/// The `reins-runtime` binary with `--log`, spoken to on its pipes: every line it writes is kept.
struct Process {
    child: tokio::process::Child,
    stdin: Option<tokio::process::ChildStdin>,
    stdout: tokio::io::Lines<tokio::io::BufReader<tokio::process::ChildStdout>>,
    lines: Vec<String>,
    requests: std::collections::VecDeque<Value>,
    counter: u64,
}

impl Process {
    fn spawn(args: &[&std::ffi::OsStr], env: &[(&str, &str)]) -> Process {
        use tokio::io::AsyncBufReadExt;
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_reins-runtime"));
        command
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        for (name, value) in env {
            command.env(name, value);
        }
        let mut child = command.spawn().unwrap();
        let stdin = child.stdin.take();
        let stdout = tokio::io::BufReader::new(child.stdout.take().unwrap()).lines();
        Process {
            child,
            stdin,
            stdout,
            lines: Vec::new(),
            requests: Default::default(),
            counter: 0,
        }
    }

    async fn send(&mut self, message: Value) {
        use tokio::io::AsyncWriteExt;
        let stdin = self.stdin.as_mut().unwrap();
        stdin
            .write_all(format!("{message}\n").as_bytes())
            .await
            .unwrap();
        stdin.flush().await.unwrap();
    }

    async fn line(&mut self) -> Value {
        let line = tokio::time::timeout(WAIT, self.stdout.next_line())
            .await
            .expect("a line from the runtime")
            .unwrap()
            .expect("the output is open");
        self.lines.push(line.clone());
        serde_json::from_str(&line).unwrap()
    }

    /// Send the host operation `op` and return the reply; requests of the runtime that arrive
    /// meanwhile are kept for [`next_request`](Self::next_request).
    async fn request(&mut self, op: &str, params: Value) -> Value {
        self.counter += 1;
        let id = format!("h{}", self.counter);
        self.send(json!({"v": 1, "id": id, "op": op, "params": params}))
            .await;
        loop {
            let message = self.line().await;
            if message["id"] == id && message.get("op").is_none() {
                return message;
            }
            if message.get("op").is_some() && message.get("id").is_some() {
                self.requests.push_back(message);
            }
        }
    }

    async fn next_request(&mut self) -> Value {
        if let Some(request) = self.requests.pop_front() {
            return request;
        }
        loop {
            let message = self.line().await;
            if message.get("op").is_some() && message.get("id").is_some() {
                return message;
            }
        }
    }

    /// Close standard input, wait for the exit and return the rest of standard output and
    /// standard error.
    async fn finish(mut self) -> (Vec<String>, String) {
        use tokio::io::AsyncReadExt;
        drop(self.stdin.take());
        while let Some(line) = tokio::time::timeout(WAIT, self.stdout.next_line())
            .await
            .expect("the output ends")
            .unwrap()
        {
            self.lines.push(line);
        }
        tokio::time::timeout(WAIT, self.child.wait())
            .await
            .expect("the runtime exits")
            .unwrap();
        let mut stderr = String::new();
        self.child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .await
            .unwrap();
        (self.lines, stderr)
    }
}

/// Whether python3 runs the MCP fixture servers; `REINS_SKIP_PYTHON_TESTS=1` skips explicitly.
fn python() -> bool {
    let installed = std::process::Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success());
    if !installed && std::env::var("REINS_SKIP_PYTHON_TESTS").as_deref() != Ok("1") {
        panic!("this test needs python3; set REINS_SKIP_PYTHON_TESTS=1 to skip it explicitly");
    }
    installed
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn mcp_http_token_never_appears_in_events_logs_or_results() {
    if !python() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    // Made-up bearer values, distinct enough to be found in any output.
    let from_file = "fixture-bearer-read-from-a-file-5d1c";
    let from_variable = "fixture-bearer-read-from-a-variable-8e2a";
    let refused = "fixture-bearer-the-server-refuses-3b7f";
    let file = |name: &str, token: &str| {
        let path = dir.path().join(name);
        std::fs::write(&path, format!("{token}\n")).unwrap();
        path
    };
    let (file_a, file_b, file_wrong) = (
        file("a", from_file),
        file("b", from_variable),
        file("wrong", refused),
    );
    let server_a = support::mcp_http::McpHttpServer::start(Some(&file_a));
    let server_b = support::mcp_http::McpHttpServer::start(Some(&file_b));
    let settings = dir.path().join("settings.json");
    std::fs::write(
        &settings,
        json!({"mcp": {"stop_ms": 500, "servers": {
            "fa": {"url": server_a.url(), "token": {"file": file_a}, "effects": []},
            "fe": {"url": server_b.url(), "token": {"env": "REINS_TEST_MCP_BEARER"}, "effects": []},
            "fw": {"url": server_a.url(), "token": {"file": file_wrong}, "effects": []}
        }}})
        .to_string(),
    )
    .unwrap();
    let mut runtime = Process::spawn(
        &[
            "--settings".as_ref(),
            settings.as_os_str(),
            "--log".as_ref(),
        ],
        &[("REINS_TEST_MCP_BEARER", from_variable)],
    );
    let hello = runtime
        .request(
            "hello",
            json!({
                "protocol": {"min": 1, "max": 1},
                "host": {"name": "test-host", "version": "0.0.1"},
                "capabilities": ["model", "tool", "finish", "fail"],
                "provides": {"controllers": [{"name": "ctl"}]},
            }),
        )
        .await;
    assert!(hello.get("result").is_some(), "{hello}");
    let config = |tools: &[&str]| {
        json!({
            "version": 1,
            "controller": {"kind": "host", "name": "ctl"},
            "tools": tools,
            "policy": {"default": "allow"}
        })
    };
    let started = runtime
        .request(
            "start",
            start_params(
                "r1",
                json!({}),
                config(&["mcp.fa.echo", "mcp.fe.echo"]),
                None,
            ),
        )
        .await;
    assert!(started.get("result").is_some(), "{started}");
    let actions = [
        json!({"type": "tool", "name": "mcp.fa.echo", "args": {"text": "a"}}),
        json!({"type": "tool", "name": "mcp.fe.echo", "args": {"text": "b"}}),
        json!({"type": "finish", "output": {"done": true}}),
    ];
    let mut seen = Vec::new();
    for action in actions {
        let decide = runtime.next_request().await;
        assert_eq!(decide["op"], "decide", "{decide}");
        seen.push(decide["event"].clone());
        runtime
            .send(json!({"v": 1, "id": decide["id"], "state": {}, "action": action}))
            .await;
    }
    assert_eq!(seen[1]["value"]["content"][0]["text"], "a", "{}", seen[1]);
    assert_eq!(seen[2]["value"]["content"][0]["text"], "b", "{}", seen[2]);
    let result = runtime
        .request("result", json!({"run": "r1", "wait_ms": 10_000}))
        .await;
    assert_eq!(result["result"]["status"], "completed", "{result}");
    let events = runtime
        .request("events", json!({"run": "r1", "after": 0, "limit": 1000}))
        .await;
    assert!(
        events["result"]["events"].as_array().unwrap().len() > 3,
        "{events}"
    );
    // A server that refuses the token: the run is refused, and the error does not quote it.
    let error = runtime
        .request(
            "start",
            start_params("r2", json!({}), config(&["mcp.fw.echo"]), None),
        )
        .await;
    assert_eq!(error["error"]["code"], "validation_failed", "{error}");
    let (lines, stderr) = runtime.finish().await;
    assert!(!stderr.is_empty(), "--log writes diagnostics");
    for token in [from_file, from_variable, refused] {
        for line in &lines {
            assert!(!line.contains(token), "a token in the output: {line}");
        }
        assert!(!stderr.contains(token), "a token in the log: {stderr}");
    }
    // Each server got its own token with every request (the fixture checks the value).
    for (server, calls) in [(&server_a, 1), (&server_b, 1)] {
        let recorded = server.events();
        let tools_calls = recorded
            .iter()
            .filter(|event| event["method"] == "tools/call")
            .count();
        assert_eq!(tools_calls, calls, "{recorded:?}");
        for event in recorded.iter().filter(|event| event["event"] == "request") {
            assert_eq!(event["authorization"], "present", "{event}");
        }
    }
}
