//! The life of a runtime: the end of input, a connection fault and a shutdown request stop it
//! cleanly; its workers are stopped; its runs stay in the store for the next connection, which
//! recovers them with the `recover` setting or `resume`.

mod support;

use std::path::Path;
use std::sync::Arc;

use reins_core::store::{MemoryStore, Store};
use reins_runtime::{serve_until, RuntimeOptions, Settings};
use serde_json::{json, Value};
use support::*;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

fn tool_worker() -> String {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/workers/tool_worker.py")
        .to_str()
        .unwrap()
        .to_owned()
}

/// A run of the host controller `driver` with the test worker `tw` and its tool `pid`.
fn with_worker(run: &str, log: &Path) -> Value {
    let config = json!({
        "version": 1,
        "controller": {"kind": "host", "name": "driver"},
        "workers": {"tw": {
            "command": ["python3", "-I", tool_worker()],
            "env": {"WORKER_LOG": log.to_str().unwrap()},
        }},
        "tools": ["pid"],
        "policy": {"default": "allow"},
    });
    start_params(run, json!({}), config, None)
}

fn recovering(store: &Arc<dyn Store>) -> RuntimeOptions {
    let settings = Settings {
        recover: true,
        ..Settings::default()
    };
    RuntimeOptions::new(settings).with_store(store.clone())
}

#[cfg(target_os = "linux")]
async fn exits(pid: u64) {
    for _ in 0..400 {
        if !Path::new(&format!("/proc/{pid}")).exists() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("the worker process {pid} is still running");
}

/// The run's `pid` tool answers with the worker's process ID; the next decide stays unanswered.
async fn worker_pid(host: &Host, run: &str) -> (u64, Value) {
    let decide = host.next_request().await;
    host.decide(
        &decide,
        json!({"asked": "pid"}),
        json!({"type": "tool", "name": "pid", "args": {}}),
    )
    .await;
    let decide = host.next_request().await;
    assert_eq!(decide["op"], "decide");
    assert_eq!(decide["run"], run);
    let pid = decide["event"]["value"]["pid"].as_u64().unwrap();
    (pid, decide)
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn the_end_of_input_stops_the_workers_and_a_new_connection_recovers_the_run() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("worker.log");
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let provides = json!({"controllers": [{"name": "driver"}]});

    let first = Host::with(RuntimeOptions::new(Settings::default()).with_store(store.clone()));
    first.hello(provides.clone()).await;
    first.ok("start", with_worker("r1", &log)).await;
    let (pid, decide) = worker_pid(&first, "r1").await;
    // The host goes away while the decide request is in flight.
    first.close().await;
    first.assert_clean();
    #[cfg(target_os = "linux")]
    exits(pid).await;
    let _ = pid;

    // Nothing was recorded as failed: a new connection recovers the run, asks the same
    // question again and starts the worker again.
    let second = Host::with(recovering(&store));
    second.hello(provides).await;
    let again = second.next_request().await;
    assert_eq!(again["op"], "decide");
    assert_eq!(again["id"], decide["id"]);
    assert_eq!(again["event"], decide["event"]);
    assert_eq!(again["state"], json!({"asked": "pid"}));
    second
        .decide(
            &again,
            json!({}),
            json!({"type": "tool", "name": "pid", "args": {}}),
        )
        .await;
    let next = second.next_request().await;
    let new_pid = next["event"]["value"]["pid"].as_u64().unwrap();
    assert_ne!(new_pid, pid);
    second
        .decide(
            &next,
            json!({}),
            json!({"type": "finish", "output": "done"}),
        )
        .await;
    assert_eq!(second.settle("r1").await["output"], "done");
    let types = Host::types(&second.events("r1").await);
    assert!(types.contains(&"run.resumed".to_owned()), "{types:?}");
    #[cfg(target_os = "linux")]
    exits(new_pid).await;
    second.close().await;
    second.assert_clean();
}

#[tokio::test]
async fn a_connection_fault_leaves_the_runs_as_they_were() {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let provides = json!({"controllers": [{"name": "ctl"}]});
    let config = json!({"version": 1, "controller": {"kind": "host", "name": "ctl"}});

    let first = Host::with(RuntimeOptions::new(Settings::default()).with_store(store.clone()));
    first.hello(provides.clone()).await;
    first
        .ok("start", start_params("r1", json!({}), config, None))
        .await;
    let decide = first.next_request().await;
    first.send_line("[1, 2").await;
    first.finished().await;
    first.assert_clean();

    // The decide request in flight failed with the connection, but the run did not record it:
    // a new connection asks again.
    let second = Host::with(recovering(&store));
    second.hello(provides).await;
    let again = second.next_request().await;
    assert_eq!(again["id"], decide["id"]);
    second
        .decide(&again, json!({}), json!({"type": "finish", "output": 1}))
        .await;
    let result = second.settle("r1").await;
    assert_eq!(result["status"], "completed");
    assert_eq!(result["output"], 1);
    let types = Host::types(&second.events("r1").await);
    assert!(!types.contains(&"run.failed".to_owned()), "{types:?}");
    second.close().await;
    second.assert_clean();
}

fn line_of(message: &Value) -> Vec<u8> {
    format!("{message}\n").into_bytes()
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn serve_until_stops_when_asked_and_writes_what_is_queued() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("worker.log");
    let (host_side, runtime_side) = tokio::io::duplex(1 << 16);
    let (runtime_reader, runtime_writer) = tokio::io::split(runtime_side);
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let serving = tokio::spawn(serve_until(
        runtime_reader,
        runtime_writer,
        RuntimeOptions::new(Settings::default()),
        async move {
            let _ = stopped.await;
        },
    ));
    let (host_reader, mut host_writer) = tokio::io::split(host_side);
    let mut lines = BufReader::new(host_reader).lines();
    let hello = json!({"v": 1, "id": "h1", "op": "hello", "params": {
        "protocol": {"min": 1, "max": 1},
        "host": {"name": "test-host", "version": "0.0.1"},
        "capabilities": ["model", "tool", "finish", "fail"],
        "provides": {"controllers": [{"name": "driver"}]},
    }});
    host_writer.write_all(&line_of(&hello)).await.unwrap();
    let reply: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(reply["id"], "h1");
    let start = json!({"v": 1, "id": "h2", "op": "start", "params": with_worker("r1", &log)});
    host_writer.write_all(&line_of(&start)).await.unwrap();
    let mut pid = None;
    let mut seen = Vec::new();
    while pid.is_none() {
        let line = tokio::time::timeout(WAIT, lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let message: Value = serde_json::from_str(&line).unwrap();
        if message["op"] == "decide" {
            if message["event"]["type"] == "start" {
                let action = json!({"type": "tool", "name": "pid", "args": {}});
                let reply = json!({"v": 1, "id": message["id"], "state": {}, "action": action});
                host_writer.write_all(&line_of(&reply)).await.unwrap();
            } else {
                pid = message["event"]["value"]["pid"].as_u64();
            }
        }
        seen.push(message);
    }

    // The shutdown request ends serve_until although the input stays open.
    stop.send(()).unwrap();
    tokio::time::timeout(WAIT, serving)
        .await
        .expect("serve_until returns")
        .unwrap()
        .unwrap();
    // The output ends.
    let rest = tokio::time::timeout(WAIT, async {
        let mut rest = Vec::new();
        while let Ok(Some(line)) = lines.next_line().await {
            rest.push(line);
        }
        rest
    })
    .await
    .unwrap();
    // The one thing left to say: the decide request in flight is no longer needed.
    let decide = seen.last().unwrap();
    let rest: Vec<Value> = rest
        .iter()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(rest, [json!({"v": 1, "op": "cancel", "id": decide["id"]})]);
    #[cfg(target_os = "linux")]
    exits(pid.unwrap()).await;
    drop(host_writer);
}
