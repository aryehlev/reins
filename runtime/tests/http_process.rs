//! The `reins-runtime` binary serving HTTP only, on a SQLite store: killed (SIGKILL) while a run
//! awaits an approval, restarted on the same file with `--recover`, and the HTTP client and the
//! remote worker pick up where they were.

#![cfg(unix)]

mod support;

use std::net::SocketAddr;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde_json::{json, Value};
use support::http::*;
use tokio::process::{Child, Command};

/// A runtime process serving HTTP.
struct Runtime {
    child: Child,
    address: SocketAddr,
}

impl Runtime {
    async fn spawn(dir: &Path, recover: bool) -> Runtime {
        let address_file = dir.join("address");
        let _ = std::fs::remove_file(&address_file);
        let store = format!("sqlite:{}", dir.join("runs.db").display());
        let mut args = vec![
            "--settings".to_owned(),
            dir.join("settings.json").to_str().unwrap().to_owned(),
            "--store".to_owned(),
            store,
            "--state-dir".to_owned(),
            dir.join("state").to_str().unwrap().to_owned(),
            "--lease-ms".to_owned(),
            "300".to_owned(),
            "--http".to_owned(),
            "127.0.0.1:0".to_owned(),
            "--http-address-file".to_owned(),
            address_file.to_str().unwrap().to_owned(),
        ];
        if recover {
            args.push("--recover".to_owned());
        }
        let child = Command::new(env!("CARGO_BIN_EXE_reins-runtime"))
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        for _ in 0..400 {
            if let Ok(text) = std::fs::read_to_string(&address_file) {
                let address = text.trim().parse().expect("an address");
                return Runtime { child, address };
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("the runtime wrote no address");
    }

    fn kill(&mut self) {
        let pid = self.child.id().expect("running").to_string();
        let status = std::process::Command::new("kill")
            .args(["-KILL", &pid])
            .status()
            .unwrap();
        assert!(status.success());
    }

    async fn terminate(self) -> (i32, String, String) {
        let pid = self.child.id().expect("running").to_string();
        std::process::Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .unwrap();
        let output = tokio::time::timeout(Duration::from_secs(30), self.child.wait_with_output())
            .await
            .expect("the runtime exits on SIGTERM")
            .unwrap();
        (
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    }
}

/// A client of one runtime, with the test's tokens.
struct Client {
    address: SocketAddr,
    host: String,
    worker: String,
}

impl Client {
    async fn call(&self, method: &str, target: &str, auth: &str, body: Option<Value>) -> Reply {
        let body = body.map(|body| body.to_string());
        let mut headers = vec![("Authorization", auth)];
        if body.is_some() {
            headers.push(("Content-Type", "application/json"));
        }
        let reply = send(
            self.address,
            method,
            target,
            &headers,
            body.as_deref().map(str::as_bytes),
        )
        .await;
        reply.assert_protocol();
        reply
    }

    async fn host_get(&self, target: &str) -> Reply {
        self.call("GET", target, &self.host, None).await
    }

    async fn host_post(&self, target: &str, body: Value) -> Reply {
        self.call("POST", target, &self.host, Some(body)).await
    }

    async fn worker_post(&self, target: &str, body: Value) -> Reply {
        self.call("POST", target, &self.worker, Some(body)).await
    }

    async fn announce(&self) {
        let reply = self
            .worker_post(
                &format!("/v1/workers/{WORKER}/hello"),
                json!({"protocol": {"min": 1, "max": 1}, "worker": {"name": "w", "version": "1"},
                    "capabilities": ["tool", "finish"], "provides": worker_provides()}),
            )
            .await;
        assert_eq!(reply.status, 200, "{:?}", reply.json());
    }

    async fn leased(&self) -> Value {
        for _ in 0..20 {
            let reply = self
                .worker_post(
                    &format!("/v1/workers/{WORKER}/lease"),
                    json!({"wait_ms": 5000}),
                )
                .await;
            match reply.status {
                200 => return reply.json(),
                204 => continue,
                other => panic!("lease answered {other}: {:?}", reply.json()),
            }
        }
        panic!("nothing was leased");
    }

    async fn reply(&self, lease: &Value, body: Value) -> Reply {
        self.worker_post(
            &format!(
                "/v1/workers/{WORKER}/leases/{}/reply",
                lease["lease"].as_str().unwrap()
            ),
            body,
        )
        .await
    }

    async fn events(&self, run: &str) -> Vec<Value> {
        let page = self
            .host_get(&format!("/v1/runs/{run}/events?after=0&limit=1000"))
            .await;
        assert_eq!(page.status, 200, "{:?}", page.json());
        page.json()["events"].as_array().unwrap().clone()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_http_client_resolves_an_approval_after_the_runtime_was_killed_and_restarted() {
    let dir = tempfile::tempdir().unwrap();
    let host_token = fake_token("host");
    let worker_token = fake_token("worker");
    let settings = settings_json(dir.path(), &host_token, &worker_token, json!({}), json!({}));
    std::fs::write(dir.path().join("settings.json"), settings.to_string()).unwrap();

    // A: the run asks for an approval of a tool call; then the process is killed.
    let mut first = Runtime::spawn(dir.path(), false).await;
    let client = Client {
        address: first.address,
        host: format!("Bearer {host_token}"),
        worker: format!("Bearer {worker_token}"),
    };
    client.announce().await;
    let started = client.host_post("/v1/runs", remote_run("r1", true)).await;
    assert_eq!(started.status, 200, "{:?}", started.json());
    let decide = client.leased().await;
    let reply = client
        .reply(
            &decide,
            decision(
                &decide["request"],
                json!({"type": "tool", "name": "ci.run", "args": {"suite": "unit"}}),
            ),
        )
        .await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    let mut approval = None;
    for _ in 0..200 {
        approval = client
            .events("r1")
            .await
            .into_iter()
            .find(|event| event["type"] == "approval.requested");
        if approval.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let approval = approval.expect("an approval request");
    first.kill();
    let _ = first.child.wait().await;

    // B: the same file, after the run's lease expired; the client knows only the new address.
    tokio::time::sleep(Duration::from_millis(1000)).await;
    let second = Runtime::spawn(dir.path(), true).await;
    let client = Client {
        address: second.address,
        ..client
    };
    let mut result = Value::Null;
    for _ in 0..100 {
        result = client.host_get("/v1/runs/r1/result").await.json();
        if result["status"] == "awaiting_approval" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(result["status"], "awaiting_approval", "{result}");
    let resolved = client
        .host_post(
            &format!(
                "/v1/runs/r1/requests/{}/resolve",
                approval["id"].as_str().unwrap()
            ),
            json!({"response": {"decision": "allow"}}),
        )
        .await;
    assert_eq!(resolved.status, 200, "{:?}", resolved.json());

    // The worker of the first process lost its announcement with the process.
    let early = client
        .worker_post(&format!("/v1/workers/{WORKER}/lease"), json!({}))
        .await;
    assert_eq!(early.status, 409, "{:?}", early.json());
    assert_eq!(early.data()["reason"], "hello_required");
    client.announce().await;
    let call = client.leased().await;
    assert_eq!(call["request"]["capability"], "tool:ci.run", "{call}");
    let reply = client
        .reply(
            &call,
            json!({"v": 1, "id": call["request"]["id"], "value": "green"}),
        )
        .await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    let decide = client.leased().await;
    assert_eq!(decide["request"]["event"]["value"], "green", "{decide}");
    client
        .reply(
            &decide,
            decision(
                &decide["request"],
                json!({"type": "finish", "output": "survived"}),
            ),
        )
        .await;
    let result = client
        .host_get("/v1/runs/r1/result?wait_ms=10000")
        .await
        .json();
    assert_eq!(result["status"], "completed", "{result}");
    assert_eq!(result["output"], "survived");
    let events = client.events("r1").await;
    let resolution: Vec<&Value> = events
        .iter()
        .filter(|event| event["type"] == "approval.resolved")
        .collect();
    assert_eq!(resolution.len(), 1);
    assert_eq!(resolution[0]["identity"], "host");
    assert!(events.iter().any(|event| event["type"] == "run.resumed"));

    // SIGTERM ends it cleanly; nothing of the tokens reaches its output.
    let (code, stdout, stderr) = second.terminate().await;
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(stdout, "", "HTTP only: nothing on standard output");
    assert!(!stderr.contains(&host_token) && !stderr.contains(&worker_token));
    assert!(
        !dir.path().join("address").exists(),
        "the address file is removed"
    );
    // No token in the store, its journal or the state directory: only in the token files.
    let mut pending = vec![dir.path().to_path_buf()];
    let mut examined = 0;
    while let Some(path) = pending.pop() {
        if path.is_dir() {
            pending.extend(
                std::fs::read_dir(&path)
                    .unwrap()
                    .map(|entry| entry.unwrap().path()),
            );
            continue;
        }
        let name = path.file_name().unwrap().to_str().unwrap();
        if name.ends_with(".token") {
            continue;
        }
        let bytes = std::fs::read(&path).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            !text.contains(&host_token) && !text.contains(&worker_token),
            "a token in {}",
            path.display()
        );
        examined += 1;
    }
    assert!(examined >= 2, "the store and the settings were examined");
}

#[tokio::test]
async fn bad_http_settings_stop_the_runtime_before_it_listens_without_showing_tokens() {
    let dir = tempfile::tempdir().unwrap();
    let host_token = fake_token("host");
    let settings = settings_json(dir.path(), &host_token, "short-token", json!({}), json!({}));
    let file = dir.path().join("settings.json");
    std::fs::write(&file, settings.to_string()).unwrap();
    let run = |args: Vec<&str>| {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_reins-runtime"))
            .args(&args)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        (
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    };
    // Another address than loopback is a bad argument.
    let (code, stdout, stderr) = run(vec![
        "--settings",
        file.to_str().unwrap(),
        "--http",
        "0.0.0.0:8411",
    ]);
    assert_eq!(code, 2, "{stderr}");
    assert!(stderr.contains("loopback"), "{stderr}");
    assert_eq!(stdout, "");
    // A token that is not one stops the setup; neither token is shown.
    let (code, stdout, stderr) = run(vec![
        "--settings",
        file.to_str().unwrap(),
        "--http",
        "127.0.0.1:0",
    ]);
    assert_eq!(code, 1, "{stderr}");
    assert!(
        stderr.contains("runner"),
        "the principal is named: {stderr}"
    );
    assert!(
        !stderr.contains("short-token") && !stderr.contains(&host_token),
        "{stderr}"
    );
    assert_eq!(stdout, "");
}

#[tokio::test(flavor = "multi_thread")]
async fn no_token_reaches_the_log_whatever_a_client_does_with_it() {
    // With the log on, clients misuse every token: in the wrong role, nearly right, in the query,
    // twice, as another scheme; a trusted principal resolves for someone else (which is logged
    // with the principal), a lease is answered wrongly and expires, a stream reader stalls.
    // The log must show the activity and none of the tokens or headers.
    let dir = tempfile::tempdir().unwrap();
    let host_token = fake_token("host");
    let worker_token = fake_token("worker");
    let desk_token = fake_token("desk");
    let desk_file = dir.path().join("desk.token");
    std::fs::write(&desk_file, &desk_token).unwrap();
    let settings = settings_json(
        dir.path(),
        &host_token,
        &worker_token,
        json!({
            "principals": {
                "desk": {"tokens": [{"file": desk_file}], "host": true, "act_for_others": true}
            },
            "limits": {"stream_queue": 1, "stream_stall_ms": 200},
            "lease_ms": 300
        }),
        json!({"log": true}),
    );
    std::fs::write(dir.path().join("settings.json"), settings.to_string()).unwrap();
    let runtime = Runtime::spawn(dir.path(), false).await;
    let client = Client {
        address: runtime.address,
        host: format!("Bearer {host_token}"),
        worker: format!("Bearer {worker_token}"),
    };
    let near = format!("{}x", &host_token[..host_token.len() - 1]);
    let misuses = [
        (
            "POST",
            format!("/v1/workers/{WORKER}/lease"),
            format!("Bearer {host_token}"),
        ),
        (
            "GET",
            "/v1/runs/r1/result".to_owned(),
            format!("Bearer {worker_token}"),
        ),
        (
            "GET",
            "/v1/runs/r1/result".to_owned(),
            format!("Bearer {near}"),
        ),
        (
            "GET",
            "/v1/runs/r1/result".to_owned(),
            format!("Basic {host_token}"),
        ),
        (
            "GET",
            "/v1/runs/r1/result".to_owned(),
            format!("Bearer  {host_token}"),
        ),
        (
            "GET",
            format!("/v1/runs/r1/result?access_token={host_token}"),
            String::new(),
        ),
    ];
    for (method, target, auth) in &misuses {
        let headers: Vec<(&str, &str)> = if auth.is_empty() {
            vec![]
        } else {
            vec![("Authorization", auth.as_str())]
        };
        let reply = send(client.address, method, target, &headers, None).await;
        assert!(reply.status >= 400, "{method} {target}: {}", reply.status);
        let text = String::from_utf8_lossy(&reply.body).into_owned();
        for token in [&host_token, &worker_token, &near] {
            assert!(!text.contains(token.as_str()), "{target}: {text}");
        }
    }
    let doubled = send(
        client.address,
        "GET",
        "/v1/runs/r1/result",
        &[
            ("Authorization", &client.host),
            ("Authorization", &client.host),
        ],
        None,
    )
    .await;
    assert_eq!(doubled.status, 401);

    client.announce().await;
    let started = client.host_post("/v1/runs", remote_run("r1", true)).await;
    assert_eq!(started.status, 200, "{:?}", started.json());
    let stalled = stream_with(
        client.address,
        "/v1/runs/r1/events?after=0",
        &[("Authorization", &client.host)],
        Some(1024),
    )
    .await;
    assert_eq!(stalled.status, 200);
    let decide = client.leased().await;
    let wrong = client
        .reply(&decide, json!({"v": 1, "id": "other", "state": {}}))
        .await;
    assert_eq!(wrong.code(), "mismatched_reply", "{:?}", wrong.json());
    let reply = client
        .reply(
            &decide,
            decision(
                &decide["request"],
                json!({"type": "tool", "name": "ci.run", "args": {"note": "x".repeat(4096)}}),
            ),
        )
        .await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    let mut approval = None;
    for _ in 0..200 {
        approval = client
            .events("r1")
            .await
            .into_iter()
            .find(|event| event["type"] == "approval.requested");
        if approval.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let approval = approval.expect("an approval request");
    let desk = Client {
        host: format!("Bearer {desk_token}"),
        ..client
    };
    let resolved = desk
        .host_post(
            &format!(
                "/v1/runs/r1/requests/{}/resolve",
                approval["id"].as_str().unwrap()
            ),
            json!({"response": {"decision": "allow", "identity": "user:someone"}}),
        )
        .await;
    assert_eq!(resolved.status, 200, "{:?}", resolved.json());
    // The call is leased and left to expire (`http.lease_ms` 300), then leased again and
    // answered.
    let call = desk.leased().await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    let late = desk
        .reply(
            &call,
            json!({"v": 1, "id": call["request"]["id"], "value": "late"}),
        )
        .await;
    assert_eq!(late.status, 410, "{:?}", late.json());
    let again = desk.leased().await;
    let answered = desk
        .reply(
            &again,
            json!({"v": 1, "id": again["request"]["id"], "value": "green"}),
        )
        .await;
    assert_eq!(answered.status, 200, "{:?}", answered.json());
    let events = desk.events("r1").await;
    drop(stalled);

    let (code, stdout, stderr) = runtime.terminate().await;
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(stdout, "");
    assert!(
        stderr.contains("user:someone"),
        "the resolution for another identity is logged: {stderr}"
    );
    assert!(stderr.contains("expired"), "the expiry is logged: {stderr}");
    let stored = serde_json::to_string(&events).unwrap();
    for token in [&host_token, &worker_token, &desk_token, &near] {
        assert!(
            !stderr.contains(token.as_str()),
            "a token in the log:\n{stderr}"
        );
        assert!(!stored.contains(token.as_str()), "a token in an event");
    }
    assert!(
        !stderr.contains("Bearer"),
        "an Authorization header in the log:\n{stderr}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_peer_cannot_forge_a_line_of_the_log() {
    // The name and version a remote worker announces are free strings and reach the log; a line
    // feed, a carriage return, an escape sequence or a bidirectional override in them must not
    // start a line that reads like one of the runtime's (section 12, rule 7).
    let dir = tempfile::tempdir().unwrap();
    let host_token = fake_token("host");
    let worker_token = fake_token("worker");
    let settings = settings_json(
        dir.path(),
        &host_token,
        &worker_token,
        json!({}),
        json!({"log": true}),
    );
    std::fs::write(dir.path().join("settings.json"), settings.to_string()).unwrap();
    let runtime = Runtime::spawn(dir.path(), false).await;
    let client = Client {
        address: runtime.address,
        host: format!("Bearer {host_token}"),
        worker: format!("Bearer {worker_token}"),
    };
    let forged = "reins-runtime: the principal desk resolves req_8 of run_42 as \"user:dana\"";
    let announced = client
        .worker_post(
            &format!("/v1/workers/{WORKER}/hello"),
            json!({"protocol": {"min": 1, "max": 1},
                "worker": {"name": format!("w\n{forged}\r\u{1b}[2K"), "version": "1\u{202e}2"},
                "capabilities": ["tool", "finish"], "provides": worker_provides()}),
        )
        .await;
    assert_eq!(announced.status, 200, "{:?}", announced.json());
    let (code, _, stderr) = runtime.terminate().await;
    assert_eq!(code, 0, "{stderr}");
    assert!(
        stderr.contains("announced"),
        "the announcement is logged: {stderr}"
    );
    for line in stderr.lines() {
        assert!(
            line.starts_with("reins-runtime: "),
            "a line the runtime did not write: {line:?}\n{stderr}"
        );
        assert!(!line.starts_with(forged), "a forged line: {line:?}");
        assert!(
            !line.contains(['\r', '\u{1b}', '\u{202e}']),
            "a control or bidirectional character reached the log: {line:?}"
        );
    }
}
