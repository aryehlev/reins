//! `events` on a run in a final state is answered at once, whatever its `wait_ms` (protocol
//! section 8.4: no event can follow the last one), for every final state and every cursor; a
//! run that is not final still waits.

mod support;

use std::time::{Duration, Instant};

use serde_json::{json, Value};
use support::*;

fn params(run: &str) -> Value {
    start_params(
        run,
        json!({"goal": "test"}),
        json!({"version": 1, "controller": {"kind": "host", "name": "ctl"}, "policy": {"default": "allow"}}),
        None,
    )
}

/// `events` of `run` after `after` with a wait of 30 seconds: the reply and how long it took.
async fn read(host: &Host, run: &str, after: u64) -> (Value, Duration) {
    let began = Instant::now();
    let page = host
        .ok(
            "events",
            json!({"run": run, "after": after, "wait_ms": 30000}),
        )
        .await;
    (page, began.elapsed())
}

#[tokio::test]
async fn reads_of_a_final_run_never_wait() {
    let host = Host::start();
    host.hello(json!({"controllers": [{"name": "ctl"}]})).await;
    let endings = [
        ("completed", json!({"type": "finish", "output": "done"})),
        (
            "failed",
            json!({"type": "fail", "error": {"code": "tool_failed", "message": "given up"}}),
        ),
    ];
    let mut runs = Vec::new();
    for (status, action) in endings {
        host.ok("start", params(status)).await;
        let decide = host.next_request().await;
        host.decide(&decide, json!({}), action).await;
        assert_eq!(host.settle(status).await["status"], status);
        runs.push(status.to_owned());
    }
    host.ok("start", params("cancelled")).await;
    let _ = host.next_request().await;
    host.ok("cancel", json!({"run": "cancelled"})).await;
    assert_eq!(host.settle("cancelled").await["status"], "cancelled");
    runs.push("cancelled".to_owned());

    for run in &runs {
        let last = host.events(run).await.len() as u64;
        // At the end, beyond it, and before it.
        for after in [last, last + 1000, 0] {
            let (page, took) = read(&host, run, after).await;
            assert!(
                took < Duration::from_secs(5),
                "{run} after {after}: {took:?}"
            );
            assert_eq!(page["status"], run.as_str(), "{page}");
            if after < last {
                assert!(!page["events"].as_array().unwrap().is_empty(), "{page}");
            } else {
                assert!(page["events"].as_array().unwrap().is_empty(), "{page}");
                assert_eq!(page["done"], true, "{page}");
                assert_eq!(page["next"], after, "{page}");
            }
        }
    }

    // A run that is not final waits for its next event.
    host.ok("start", params("running")).await;
    let decide = host.next_request().await;
    let last = host.events("running").await.len() as u64;
    let began = Instant::now();
    let page = host
        .ok(
            "events",
            json!({"run": "running", "after": last, "wait_ms": 400}),
        )
        .await;
    assert!(began.elapsed() >= Duration::from_millis(350), "{page}");
    assert_eq!(page["done"], false, "{page}");
    host.decide(
        &decide,
        json!({}),
        json!({"type": "finish", "output": "done"}),
    )
    .await;
    host.settle("running").await;
    host.close().await;
    host.assert_clean();
}
