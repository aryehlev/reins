//! Workers that misbehave (protocol sections 2.7, 7 and 9): noise and floods on standard output,
//! a line past the size limit, calls they never answer, `cancel` and the end of their input
//! ignored, crashes, and processes of their own left running.

mod support;

use std::path::{Path, PathBuf};
use std::time::Duration;

use reins_runtime::{RuntimeOptions, Settings};
use serde_json::{json, Value};
use support::*;

fn adversarial_worker() -> String {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/workers/adversarial_worker.py")
        .to_str()
        .unwrap()
        .to_owned()
}

fn worker(log: &Path, ignore_eof: bool) -> Value {
    let mut env = json!({"WORKER_LOG": log.to_str().unwrap()});
    if ignore_eof {
        env["WORKER_IGNORE_EOF"] = json!("1");
    }
    json!({"command": ["python3", "-I", adversarial_worker()], "env": env})
}

fn driven(run: &str, worker: Value, tools: &[&str], extra: Value) -> Value {
    let mut config = json!({
        "version": 1,
        "controller": {"kind": "host", "name": "driver"},
        "workers": {"aw": worker},
        "tools": tools,
        "policy": {"default": "allow"},
    });
    for (key, value) in extra.as_object().unwrap() {
        config[key] = value.clone();
    }
    start_params(run, json!({}), config, None)
}

fn call(tool: &str, args: Value) -> Value {
    json!({"type": "tool", "name": tool, "args": args})
}

/// Decide `action` and return the next decide request.
async fn step(host: &Host, decide: &Value, action: Value) -> Value {
    host.decide(decide, json!({}), action).await;
    let next = host.next_request().await;
    assert_eq!(next["op"], "decide", "{next}");
    next
}

async fn hello_as_driver(host: &Host) {
    host.hello(json!({"controllers": [{"name": "driver"}]}))
        .await;
}

/// Every message the worker read: `(pid, message)`.
fn worker_log(log: &Path) -> Vec<(u64, Value)> {
    let Ok(text) = std::fs::read_to_string(log) else {
        return Vec::new();
    };
    text.lines()
        .map(|line| {
            let entry: Value = serde_json::from_str(line).unwrap();
            (entry["pid"].as_u64().unwrap(), entry["message"].clone())
        })
        .collect()
}

/// Whether the process is gone: it does not exist, or it is a zombie no one reaped yet (a
/// process that lost its parent may wait for a reaper that never comes in a container).
#[cfg(target_os = "linux")]
fn gone(pid: u64) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Err(_) => true,
        Ok(stat) => stat
            .rsplit_once(')')
            .and_then(|(_, rest)| rest.split_whitespace().next())
            .is_some_and(|state| state == "Z" || state == "X"),
    }
}

#[cfg(target_os = "linux")]
async fn ends(pid: u64, what: &str) {
    for _ in 0..400 {
        if gone(pid) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("{what} ({pid}) is still running");
}

fn scratch() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("worker.log");
    (dir, log)
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn noise_floods_and_an_overlong_line_on_a_workers_output_harm_nothing_else() {
    let (_dir, log) = scratch();
    let host = Host::start();
    hello_as_driver(&host).await;
    host.ok(
        "start",
        driven(
            "r1",
            worker(&log, false),
            &["noise", "deltas", "huge", "pid"],
            json!({}),
        ),
    )
    .await;
    let decide = host.next_request().await;
    // Lines that are not replies for this connection: answered or dropped, and the call works.
    let decide = step(&host, &decide, call("noise", json!({}))).await;
    assert_eq!(decide["event"]["value"], json!({"ok": true}), "{decide}");
    let decide = step(&host, &decide, call("pid", json!({}))).await;
    let first = decide["event"]["value"]["pid"].as_u64().unwrap();
    // Twenty thousand deltas, then the value.
    let decide = step(&host, &decide, call("deltas", json!({}))).await;
    assert_eq!(
        decide["event"]["value"],
        json!({"deltas": 20000}),
        "{decide}"
    );
    // A line past the limit: the call fails, the worker is killed and the next call restarts it.
    let decide = step(&host, &decide, call("huge", json!({}))).await;
    let error = &decide["event"]["error"];
    assert_eq!(error["code"], "tool_failed", "{decide}");
    assert_eq!(
        error["data"]["cause"]["code"], "invalid_message",
        "{decide}"
    );
    let decide = step(&host, &decide, call("pid", json!({}))).await;
    let second = decide["event"]["value"]["pid"].as_u64().unwrap();
    assert_ne!(first, second);
    #[cfg(target_os = "linux")]
    ends(first, "the worker that wrote the long line").await;
    host.decide(&decide, json!({}), json!({"type": "finish"}))
        .await;
    assert_eq!(host.settle("r1").await["status"], "completed");
    host.close().await;
    host.assert_clean();
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn a_reply_with_an_unpaired_surrogate_fails_its_call_and_the_worker_stays() {
    let (_dir, log) = scratch();
    let host = Host::start();
    hello_as_driver(&host).await;
    host.ok(
        "start",
        driven("r1", worker(&log, false), &["surrogate", "pid"], json!({})),
    )
    .await;
    let decide = host.next_request().await;
    let decide = step(&host, &decide, call("pid", json!({}))).await;
    let first = decide["event"]["value"]["pid"].as_u64().unwrap();
    // {"name": "caf\udce9"}: the call fails at the string, as section 2.6 has it.
    let decide = step(&host, &decide, call("surrogate", json!({}))).await;
    let error = &decide["event"]["error"];
    assert_eq!(error["code"], "tool_failed", "{decide}");
    assert_eq!(
        error["data"]["cause"]["code"], "invalid_message",
        "{decide}"
    );
    assert_eq!(
        error["data"]["cause"]["data"]["path"], "/value/name",
        "{decide}"
    );
    // The worker was neither stopped nor restarted.
    let decide = step(&host, &decide, call("pid", json!({}))).await;
    assert_eq!(
        decide["event"]["value"]["pid"].as_u64(),
        Some(first),
        "{decide}"
    );
    let hellos = worker_log(&log)
        .iter()
        .filter(|(_, message)| message["op"] == "hello")
        .count();
    assert_eq!(hellos, 1);
    host.decide(&decide, json!({}), json!({"type": "finish"}))
        .await;
    assert_eq!(host.settle("r1").await["status"], "completed");
    host.close().await;
    host.assert_clean();
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn a_worker_that_ignores_cancel_and_its_input_ending_is_killed_in_time() {
    let (_dir, log) = scratch();
    let mut settings = Settings::default();
    settings.workers.stop_ms = 300;
    let host = Host::with(RuntimeOptions::new(settings));
    hello_as_driver(&host).await;
    host.ok(
        "start",
        driven(
            "r1",
            worker(&log, true),
            &["stall", "pid"],
            json!({"deadlines": {"tool_ms": 300}}),
        ),
    )
    .await;
    let decide = host.next_request().await;
    let decide = step(&host, &decide, call("pid", json!({}))).await;
    let pid = decide["event"]["value"]["pid"].as_u64().unwrap();
    let decide = step(&host, &decide, call("stall", json!({}))).await;
    assert_eq!(decide["event"]["error"]["code"], "deadline_exceeded");
    // The worker was told to stop; it ignored that, and the connection still works.
    for _ in 0..200 {
        if worker_log(&log)
            .iter()
            .any(|(_, message)| message["op"] == "cancel")
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(worker_log(&log)
        .iter()
        .any(|(_, message)| message["op"] == "cancel"));
    let decide = step(&host, &decide, call("pid", json!({}))).await;
    assert_eq!(decide["event"]["value"]["pid"], pid);
    // The run ends: the worker does not exit when its input ends and is killed after stop_ms.
    let ended = std::time::Instant::now();
    host.decide(&decide, json!({}), json!({"type": "finish"}))
        .await;
    assert_eq!(host.settle("r1").await["status"], "completed");
    #[cfg(target_os = "linux")]
    {
        ends(pid, "the worker that ignores the end of its input").await;
        assert!(ended.elapsed() < Duration::from_secs(10));
    }
    let _ = (pid, ended);
    host.close().await;
    host.assert_clean();
}

/// Six workers that ignore the end of their input, with the default `workers.stop_ms` of 2 s: one
/// after another they would take 12 s. They stop because the runtime's input is closed, or because
/// their runs end. The limit of a shutdown, here 22 s, is not what ends them.
async fn six_workers_that_do_not_stop(runs: usize, workers_of_a_run: usize, runs_end: bool) {
    assert_eq!(runs * workers_of_a_run, 6);
    let (_dir, log) = scratch();
    let mut settings = Settings::default();
    settings.mcp.stop_ms = 10_000;
    let host = Host::with(RuntimeOptions::new(settings));
    hello_as_driver(&host).await;
    let mut decides = Vec::new();
    for run in 0..runs {
        let workers: serde_json::Map<String, Value> = (0..workers_of_a_run)
            .map(|index| (format!("w{index}"), worker(&log, true)))
            .collect();
        let extra = json!({"workers": workers});
        let params = driven(&format!("r{run}"), json!(null), &[], extra);
        host.ok("start", params).await;
        decides.push(host.next_request().await);
    }
    let pids: std::collections::BTreeSet<u64> =
        worker_log(&log).into_iter().map(|(pid, _)| pid).collect();
    assert_eq!(pids.len(), 6);
    let began = std::time::Instant::now();
    if runs_end {
        for (run, decide) in decides.iter().enumerate() {
            host.decide(decide, json!({}), json!({"type": "finish"}))
                .await;
            assert_eq!(host.settle(&format!("r{run}")).await["status"], "completed");
        }
    } else {
        host.close().await;
    }
    #[cfg(target_os = "linux")]
    for pid in pids {
        ends(pid, "a worker that was stopped").await;
    }
    let took = began.elapsed();
    assert!(took < Duration::from_secs(8), "{took:?}");
    host.close().await;
    host.assert_clean();
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn the_workers_of_one_run_are_stopped_at_the_same_time() {
    six_workers_that_do_not_stop(1, 6, false).await;
    six_workers_that_do_not_stop(1, 6, true).await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn the_workers_of_all_runs_are_stopped_at_the_same_time() {
    six_workers_that_do_not_stop(6, 1, false).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_stopped_or_crashed_worker_leaves_no_process_of_its_own_behind() {
    let (_dir, log) = scratch();
    let mut settings = Settings::default();
    settings.workers.stop_ms = 300;
    let host = Host::with(RuntimeOptions::new(settings));
    hello_as_driver(&host).await;
    host.ok(
        "start",
        driven(
            "r1",
            worker(&log, false),
            &["spawn", "exit", "pid"],
            json!({}),
        ),
    )
    .await;
    let decide = host.next_request().await;
    // A crash: the worker exits while a call of a tool that is not idempotent is in flight.
    let decide = step(&host, &decide, call("pid", json!({}))).await;
    let crashed = decide["event"]["value"]["pid"].as_u64().unwrap();
    let decide = step(&host, &decide, call("spawn", json!({}))).await;
    let orphan = decide["event"]["value"]["pid"].as_u64().unwrap();
    let decide = step(&host, &decide, call("exit", json!({}))).await;
    assert_eq!(
        decide["event"]["error"]["code"], "unknown_outcome",
        "{decide}"
    );
    ends(crashed, "the crashed worker").await;
    ends(orphan, "a process the crashed worker started").await;

    // A stop: one child that holds the worker's output open, one that does not.
    let decide = step(&host, &decide, call("spawn", json!({}))).await;
    let quiet = decide["event"]["value"]["pid"].as_u64().unwrap();
    let decide = step(&host, &decide, call("spawn", json!({"inherit": true}))).await;
    let holder = decide["event"]["value"]["pid"].as_u64().unwrap();
    let decide = step(&host, &decide, call("pid", json!({}))).await;
    let restarted = decide["event"]["value"]["pid"].as_u64().unwrap();
    assert_ne!(restarted, crashed);
    host.decide(&decide, json!({}), json!({"type": "finish"}))
        .await;
    assert_eq!(host.settle("r1").await["status"], "completed");
    ends(restarted, "the stopped worker").await;
    ends(quiet, "a process the stopped worker started").await;
    ends(holder, "a process that held the stopped worker's output").await;
    host.close().await;
    host.assert_clean();
}

/// Wait for `pid` to end; if it does not, kill it (so that a failing test leaves nothing
/// running) and fail.
#[cfg(target_os = "linux")]
async fn ends_or_is_killed(pid: u64, what: &str) {
    for _ in 0..200 {
        if gone(pid) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let _ = std::process::Command::new("kill")
        .args(["-KILL", &pid.to_string()])
        .status();
    panic!("{what} ({pid}) was still running");
}

/// A worker started through the resident launcher, which ignores the end of its input and is
/// killed after `workers.stop_ms`, takes along a process it started in a session of its own:
/// that process left the worker's process group, so the group kill alone misses it, and once
/// the launcher is killed it is out of reach. The runtime ends the launcher's descendants first
/// (`reins_tools::launch::end_descendants`).
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_killed_worker_takes_along_what_it_started_in_a_session_of_its_own() {
    let (_dir, log) = scratch();
    let mut settings = Settings::default();
    settings.workers.stop_ms = 300;
    let host = Host::with(
        RuntimeOptions::new(settings).with_worker_launcher(env!("CARGO_BIN_EXE_reins-runtime")),
    );
    hello_as_driver(&host).await;
    host.ok(
        "start",
        driven("r1", worker(&log, true), &["spawn", "pid"], json!({})),
    )
    .await;
    let decide = host.next_request().await;
    let decide = step(&host, &decide, call("pid", json!({}))).await;
    let worker_pid = decide["event"]["value"]["pid"].as_u64().unwrap();
    let decide = step(&host, &decide, call("spawn", json!({"setsid": true}))).await;
    let detached = decide["event"]["value"]["pid"].as_u64().unwrap();
    host.decide(&decide, json!({}), json!({"type": "finish"}))
        .await;
    assert_eq!(host.settle("r1").await["status"], "completed");
    ends_or_is_killed(worker_pid, "the worker that ignores the end of its input").await;
    ends_or_is_killed(detached, "a process the worker started with setsid").await;
    host.close().await;
    host.assert_clean();
}

/// The same when nobody stops the worker: the program that hosts the runtime ends its executor, and
/// the task that owns the worker is dropped where it is.
#[cfg(target_os = "linux")]
#[test]
fn a_dropped_worker_takes_along_what_it_started_in_a_session_of_its_own() {
    let (_dir, log) = scratch();
    let executor = tokio::runtime::Runtime::new().unwrap();
    let (worker_pid, detached) = executor.block_on(async {
        let launcher = env!("CARGO_BIN_EXE_reins-runtime");
        let options = RuntimeOptions::new(Settings::default()).with_worker_launcher(launcher);
        let host = Host::with(options);
        hello_as_driver(&host).await;
        let tools = ["spawn", "pid"];
        host.ok("start", driven("r1", worker(&log, true), &tools, json!({})))
            .await;
        let decide = host.next_request().await;
        let decide = step(&host, &decide, call("pid", json!({}))).await;
        let worker_pid = decide["event"]["value"]["pid"].as_u64().unwrap();
        let decide = step(&host, &decide, call("spawn", json!({"setsid": true}))).await;
        (
            worker_pid,
            decide["event"]["value"]["pid"].as_u64().unwrap(),
        )
    });
    drop(executor);
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        ends_or_is_killed(worker_pid, "the worker whose task was dropped").await;
        ends_or_is_killed(detached, "a process the worker started with setsid").await;
    });
}
