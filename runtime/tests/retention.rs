//! Retention (protocol section 10.3, revision 1.4) in a runtime process: with `retention.*` set,
//! the sweeper reclaims the workspaces of final runs, then removes the runs from the store, then
//! gives the store file's free pages back. A removed run is `not_found` for every operation, on
//! both transports. The clock is a manual one, so the periods pass when the test says so.

mod support;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use reins_core::store::Store;
use reins_core::time::{Clock, ManualClock, SystemClock};
use reins_runtime::{RuntimeOptions, Settings};
use serde_json::{json, Value};
use support::*;

/// How long a test waits for the sweeper, in real time, after it moved the clock.
const SWEPT: Duration = Duration::from_secs(10);

fn settings(state: Option<&Path>, retention: Value) -> Settings {
    let mut settings = json!({"retention": retention});
    if let Some(state) = state {
        settings["state_dir"] = json!(state);
    }
    Settings::from_json(&settings.to_string()).expect("valid settings")
}

/// Wait (real time, at most [`SWEPT`]) until `condition` holds.
async fn eventually<F, Fut>(what: &str, mut condition: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + SWEPT;
    while !condition().await {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the sweeper did not get there: {what}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Every regular file under `dir`, except the partitions' lock files.
fn files(dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| {
            let path = entry.path();
            if path.is_dir() {
                files(&path)
            } else {
                usize::from(entry.file_name() != "lock")
            }
        })
        .sum()
}

/// A run of the host controller `ctl` in a disposable workspace over `root`, with the
/// built-in workspace tools.
fn workspace_run(run: &str, root: &Path) -> Value {
    let config = json!({
        "version": 1,
        "controller": {"kind": "host", "name": "ctl"},
        "tools": ["workspace.read", "workspace.write"],
        "grants": ["fs.read", "fs.write"],
        "policy": {"default": "allow"},
    });
    let workspace = json!({
        "kind": "disposable",
        "root": root.to_str().unwrap(),
        "grants": ["fs.read", "fs.write"],
    });
    start_params(run, json!({}), config, Some(workspace))
}

/// Start `run`, write a file in its workspace, and finish it unless `finish` is false (then its
/// next decide is left unanswered).
async fn write_and_finish(host: &Host, run: &str, root: &Path, finish: bool) {
    host.ok("start", workspace_run(run, root)).await;
    let decide = host.next_request().await;
    assert_eq!(decide["run"], run);
    host.decide(
        &decide,
        json!({}),
        json!({"type": "tool", "name": "workspace.write", "args": {"path": "notes.txt", "content": format!("{run}\n"), "base_hash": null}}),
    )
    .await;
    let decide = host.next_request().await;
    assert!(decide["event"].get("error").is_none(), "{decide}");
    if finish {
        host.decide(&decide, json!({}), json!({"type": "finish", "output": run}))
            .await;
        assert_eq!(host.settle(run).await["status"], "completed");
    }
}

#[tokio::test]
async fn the_runtime_reclaims_workspaces_then_deletes_runs() {
    let state = tempfile::tempdir().unwrap();
    let (old_root, live_root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    for root in [&old_root, &live_root] {
        std::fs::write(root.path().join("shout.py"), SHOUT).unwrap();
    }
    let start = SystemClock.now_ms();
    let clock = Arc::new(ManualClock::new(start));
    let settings = settings(
        Some(state.path()),
        json!({"workspaces_after_ms": 1_000, "runs_after_ms": 5_000, "sweep_interval_ms": 1_000}),
    );
    let host = Host::with(RuntimeOptions::new(settings).with_clock(clock.clone()));
    host.hello(json!({"controllers": [{"name": "ctl"}]})).await;
    write_and_finish(&host, "old", old_root.path(), true).await;
    write_and_finish(&host, "live", live_root.path(), false).await;
    let workspaces = state.path().join("workspaces");
    let runs = workspaces.join("runs");
    let roots = workspaces.join("roots");
    assert!(runs.join("old").is_dir() && runs.join("live").is_dir());
    let objects = files(&roots);
    let result = host.ok("result", json!({"run": "old"})).await;
    let events = host.events("old").await;

    // A period not over yet changes nothing.
    clock.advance(999);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(runs.join("old").is_dir());

    // The workspaces of the ended run go, and the objects only it used; the run stays, with its
    // result, events and artifacts as they were.
    clock.advance(1_000);
    eventually("the workspaces of old released", || async {
        !runs.join("old").exists()
    })
    .await;
    eventually("unused objects collected", || async {
        files(&roots) < objects
    })
    .await;
    assert!(files(&roots) > 0, "the live run's objects stay");
    assert_eq!(host.ok("result", json!({"run": "old"})).await, result);
    assert_eq!(host.events("old").await, events);
    let diff = result["diffs"][0]["ref"].as_str().unwrap().to_owned();
    host.ok("artifact", json!({"run": "old", "ref": diff}))
        .await;

    // Then the run itself.
    clock.advance(4_500);
    eventually("old deleted", || async {
        host.request("result", json!({"run": "old"})).await["error"]["code"] == "not_found"
    })
    .await;

    // A run that has not ended is never touched (it waits for a decision, whose deadline of
    // 30 s is not reached).
    clock.advance(20_000);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(runs.join("live").is_dir());
    let live = host.ok("result", json!({"run": "live"})).await;
    assert_eq!(live["status"], "running", "{live}");
    host.close().await;
    host.assert_clean();
}

/// Every host operation on a run that was removed fails as for a run that never existed, over
/// the pipe and over HTTP.
#[tokio::test]
async fn a_deleted_run_is_not_found_on_both_transports() {
    use support::http::*;

    let dir = tempfile::tempdir().unwrap();
    let (host_token, worker_token) = (fake_token("host"), fake_token("worker"));
    let settings = settings_json(
        dir.path(),
        &host_token,
        &worker_token,
        json!({"stdio": true}),
        json!({"retention": {"runs_after_ms": 0, "sweep_interval_ms": 1_000}}),
    );
    let settings = Settings::from_json(&settings.to_string()).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let start = SystemClock.now_ms();
    let clock = Arc::new(ManualClock::new(start));
    let host = Host::with(
        RuntimeOptions::new(settings)
            .with_http_listener(listener)
            .with_clock(clock.clone()),
    );
    host.hello(json!({"controllers": [{"name": "ctl"}]})).await;
    let config = json!({"version": 1, "controller": {"kind": "host", "name": "ctl"}});
    host.ok("start", start_params("gone", json!({}), config, None))
        .await;
    let decide = host.next_request().await;
    host.decide(
        &decide,
        json!({}),
        json!({"type": "finish", "output": "done"}),
    )
    .await;
    assert_eq!(host.settle("gone").await["status"], "completed");
    clock.advance(1_000);
    eventually("gone deleted", || async {
        host.request("result", json!({"run": "gone"})).await["error"]["code"] == "not_found"
    })
    .await;

    // The pipe: the same error as for a run that never existed, with the run's ID.
    for run in ["gone", "never"] {
        let operations = [
            ("result", json!({"run": run})),
            ("events", json!({"run": run, "after": 0})),
            ("artifact", json!({"run": run, "ref": "x-origin"})),
            ("signal", json!({"run": run, "input": {}})),
            ("cancel", json!({"run": run})),
            ("resume", json!({"run": run})),
            (
                "resolve",
                json!({"run": run, "request": "req_1", "response": {"decision": "allow"}}),
            ),
        ];
        for (op, params) in operations {
            let error = host.err(op, params).await;
            assert_eq!(error["code"], "not_found", "{op} {run}: {error}");
            assert_eq!(error["data"]["run"], run, "{op} {run}: {error}");
        }
    }

    // HTTP: 404 not_found on every route that names the run, an event stream included.
    let auth = format!("Bearer {host_token}");
    let routes = [
        ("GET", "/v1/runs/gone/result", None, false),
        ("GET", "/v1/runs/gone/events?after=0", None, false),
        ("GET", "/v1/runs/gone/events?after=0", None, true),
        ("GET", "/v1/runs/gone/artifacts/x-origin", None, false),
        (
            "POST",
            "/v1/runs/gone/signal",
            Some(json!({"input": {}})),
            false,
        ),
        ("POST", "/v1/runs/gone/cancel", Some(json!({})), false),
        ("POST", "/v1/runs/gone/resume", Some(json!({})), false),
    ];
    for (method, target, body, stream) in routes {
        let body = body.map(|body: Value| body.to_string());
        let mut headers = vec![("Authorization", auth.as_str())];
        if stream {
            headers.push(("Accept", "text/event-stream"));
        }
        if body.is_some() {
            headers.push(("Content-Type", "application/json"));
        }
        let reply = send(
            address,
            method,
            target,
            &headers,
            body.as_deref().map(str::as_bytes),
        )
        .await;
        reply.assert_protocol();
        assert_eq!(reply.status, 404, "{method} {target}: {:?}", reply.json());
        assert_eq!(reply.code(), "not_found", "{method} {target}");
        assert_eq!(reply.data()["run"], "gone", "{method} {target}");
    }
    host.close().await;
    host.assert_clean();
}

/// On SQLite, a sweep that removed runs gives the pages they used back to the file system
/// (`retention.reclaim_pages`).
#[tokio::test]
async fn sweeper_reclaims_space_after_deleting_runs() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runs.db");
    let store = reins_sqlite::SqliteStore::open(&path).await.unwrap();
    let start = SystemClock.now_ms();
    let clock = Arc::new(ManualClock::new(start));
    let settings = settings(
        None,
        json!({"runs_after_ms": 0, "sweep_interval_ms": 1_000}),
    );
    let host = Host::with(
        RuntimeOptions::new(settings)
            .with_store(Arc::new(store.clone()) as Arc<dyn Store>)
            .with_clock(clock.clone()),
    );
    host.hello(json!({"controllers": [{"name": "ctl"}]})).await;
    let config = json!({"version": 1, "controller": {"kind": "host", "name": "ctl"}});
    let output = "x".repeat(32 * 1024);
    for index in 0..40 {
        let run = format!("big{index}");
        host.ok("start", start_params(&run, json!({}), config.clone(), None))
            .await;
        let decide = host.next_request().await;
        host.decide(
            &decide,
            json!({}),
            json!({"type": "finish", "output": output}),
        )
        .await;
        assert_eq!(host.settle(&run).await["status"], "completed");
    }
    let size = |path: &Path| std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0);
    let wal = dir.path().join("runs.db-wal");
    let before = size(&path) + size(&wal);
    assert!(before > 2 * 1024 * 1024, "{before}");
    assert_eq!(
        store.vacuum_state().await.unwrap().0,
        2,
        "incremental auto-vacuum"
    );

    clock.advance(1_000);
    eventually("every run deleted", || async {
        store.runs().await.unwrap().is_empty()
    })
    .await;
    eventually("the free pages given back", || async {
        store.vacuum_state().await.unwrap().1 == 0 && size(&path) < before / 3
    })
    .await;
    host.close().await;
    host.assert_clean();
}
