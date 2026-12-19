//! Worker processes (protocol sections 7 and 9): the controller workers of the example in
//! Python, TypeScript, Perl and jq as peers, and a tool worker of these tests for the
//! environment rules, restarts, resends, deadlines, malformed output and stopping.

mod support;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use reins_protocol::codec::{self, Receiver};
use reins_runtime::{RuntimeOptions, Settings};
use serde_json::{json, Value};
use support::*;

fn examples() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../examples/harness_demo/workers")
}

fn tool_worker() -> String {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/workers/tool_worker.py")
        .to_str()
        .unwrap()
        .to_owned()
}

fn on_path(program: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(program).is_file()))
}

/// The command of the example's controller worker in `language`, serving `controller`.
fn controller_command(language: &str, controller: &str) -> Vec<String> {
    let dir = examples();
    let file = |name: &str| dir.join(name).to_str().unwrap().to_owned();
    let words: Vec<String> = match language {
        "python" => vec!["python3".into(), "-I".into(), file("controller.py")],
        "typescript" => vec![
            "node".into(),
            "--experimental-strip-types".into(),
            "--no-warnings".into(),
            file("controller.ts"),
        ],
        "perl" => vec!["perl".into(), file("controller.pl")],
        "jq" => vec![
            "jq".into(),
            "--unbuffered".into(),
            "-c".into(),
            "-R".into(),
            "--arg".into(),
            "controller".into(),
            controller.into(),
            "-f".into(),
            file("controller.jq"),
        ],
        other => panic!("no worker in {other}"),
    };
    let mut words = words;
    if language != "jq" {
        words.push(controller.into());
    }
    words
}

/// The configuration of a run whose controller is the worker `ctl`, with the host's model
/// `scripted` as `coder` and the host's tool `check_patch`.
fn worker_controlled(run: &str, language: &str, controller: &str, max_attempts: u64) -> Value {
    let config = json!({
        "version": 1,
        "controller": {"kind": "worker", "name": controller, "worker": "ctl"},
        "workers": {"ctl": {"command": controller_command(language, controller)}},
        "models": {"coder": {"provider": "scripted"}},
        "tools": ["check_patch"],
        "grants": ["fs.read", "exec"],
        "policy": {"default": "allow"},
    });
    start_params(
        run,
        json!({"task": TASK, "max_attempts": max_attempts}),
        config,
        Some(shout_workspace(&["fs.read", "exec"])),
    )
}

async fn hello_serving_model_and_check(host: &Host) {
    host.hello(json!({"models": [{"name": "scripted"}], "tools": [check_patch_spec()]}))
        .await;
}

/// The model call the host serves: returns `patch`.
async fn answer_model(host: &Host, run: &str, patch: &str) -> Value {
    let invoke = host.next_request().await;
    assert_eq!(invoke["op"], "invoke", "{invoke}");
    assert_eq!(invoke["capability"], "model:scripted");
    assert_eq!(invoke["run"], run);
    host.reply_value(&invoke, json!({"patch": patch})).await;
    invoke
}

/// The tool call the host serves: `check_patch` with `report`.
async fn answer_check(host: &Host, patch: &str, report: Value) {
    let invoke = host.next_request().await;
    assert_eq!(invoke["capability"], "tool:check_patch", "{invoke}");
    assert_eq!(invoke["args"], json!({"patch": patch}));
    host.reply_value(&invoke, report).await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn the_example_controller_workers_drive_runs_in_every_language() {
    let mut languages = vec!["python"];
    for (language, program) in [("typescript", "node"), ("perl", "perl"), ("jq", "jq")] {
        if on_path(program) {
            languages.push(language);
        } else {
            eprintln!("skipping the {language} worker: {program} is not on PATH");
        }
    }
    for language in languages {
        let host = Host::start();
        hello_serving_model_and_check(&host).await;

        // repair: two attempts.
        host.ok("start", worker_controlled("r1", language, "repair", 2))
            .await;
        answer_model(&host, "r1", FIRST_PATCH).await;
        answer_check(
            &host,
            FIRST_PATCH,
            json!({"passed": false, "failure": "shout('') returned '!'"}),
        )
        .await;
        answer_model(&host, "r1", SECOND_PATCH).await;
        answer_check(&host, SECOND_PATCH, json!({"passed": true})).await;
        let result = host.settle("r1").await;
        assert_eq!(result["status"], "completed", "{language}: {result}");
        assert_eq!(
            result["output"],
            json!({"patch": SECOND_PATCH, "attempts": 2}),
            "{language}"
        );

        // one-pass: the model's value is the output.
        host.ok("start", worker_controlled("r2", language, "one-pass", 1))
            .await;
        answer_model(&host, "r2", FIRST_PATCH).await;
        let result = host.settle("r2").await;
        assert_eq!(result["status"], "completed", "{language}: {result}");
        assert_eq!(
            result["output"],
            json!({"patch": FIRST_PATCH}),
            "{language}"
        );

        // repair, blocked: the controller's own failure.
        host.ok("start", worker_controlled("r3", language, "repair", 1))
            .await;
        answer_model(&host, "r3", FIRST_PATCH).await;
        answer_check(
            &host,
            FIRST_PATCH,
            json!({"passed": false, "failure": "still wrong"}),
        )
        .await;
        let result = host.settle("r3").await;
        assert_eq!(result["status"], "failed", "{language}: {result}");
        assert_eq!(result["error"]["code"], "blocked", "{language}");
        assert_eq!(result["error"]["data"]["failure"], "still wrong");
        host.close().await;
        host.assert_clean();
    }
}

/// A run driven by the host's controller `driver`, with the test worker `tw`.
fn driven(run: &str, worker: Value, tools: &[&str], extra: Value) -> Value {
    let mut config = json!({
        "version": 1,
        "controller": {"kind": "host", "name": "driver"},
        "workers": {"tw": worker},
        "tools": tools,
        "policy": {"default": "allow"},
    });
    for (key, value) in extra.as_object().unwrap() {
        config[key] = value.clone();
    }
    start_params(run, json!({}), config, None)
}

/// The test worker, logging to `log`.
fn test_worker(log: &Path) -> Value {
    json!({
        "command": ["python3", "-I", tool_worker()],
        "env": {"WORKER_LOG": log.to_str().unwrap()},
    })
}

/// Fail unless every message the test worker read is one a worker can decode and validates
/// against its schema.
fn assert_valid_for_workers(log: &Path) {
    let entries = worker_log(log);
    assert!(!entries.is_empty());
    for (_, message) in entries {
        let line = message.to_string();
        let frame = codec::decode(line.as_bytes(), Receiver::Worker)
            .unwrap_or_else(|rejection| panic!("{line}: {}", rejection.error))
            .expect("a message");
        let definition = frame.definition().expect("a known message");
        if let Err(rejection) = frame.validate(definition) {
            panic!("{line}: {}", rejection.error);
        }
    }
}

/// Every message the test worker read: `(pid, message)`.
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

/// Wait until the test worker logged a message that satisfies `condition`.
async fn logged(log: &Path, condition: impl Fn(&Value) -> bool) -> (u64, Value) {
    for _ in 0..400 {
        if let Some(entry) = worker_log(log)
            .into_iter()
            .find(|(_, message)| condition(message))
        {
            return entry;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!(
        "the worker never logged the message: {:#?}",
        worker_log(log)
    );
}

/// Decide `action` and return the next decide request.
async fn step(host: &Host, decide: &Value, action: Value) -> Value {
    host.decide(decide, json!({}), action).await;
    let next = host.next_request().await;
    assert_eq!(next["op"], "decide", "{next}");
    next
}

fn call(tool: &str) -> Value {
    json!({"type": "tool", "name": tool, "args": {}})
}

async fn hello_as_driver(host: &Host) {
    host.hello(json!({"controllers": [{"name": "driver"}]}))
        .await;
}

#[cfg(target_os = "linux")]
async fn exits(pid: u64) {
    for _ in 0..400 {
        if !Path::new(&format!("/proc/{pid}")).exists() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the worker process {pid} is still running");
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn a_worker_gets_the_baseline_environment_and_its_env_only() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("worker.log");
    let mut settings = Settings::default();
    settings.workers.allow_env_from = vec!["PATH".to_owned()];
    let host = Host::with(RuntimeOptions::new(settings));
    hello_as_driver(&host).await;
    let mut worker = test_worker(&log);
    worker["env"]["COPIED"] = json!({"from": "PATH"});
    host.ok(
        "start",
        driven("r1", worker, &["environment", "pid"], json!({})),
    )
    .await;
    let decide = host.next_request().await;
    let decide = step(&host, &decide, call("environment")).await;
    let seen = decide["event"]["value"].as_object().unwrap().clone();
    let names: BTreeSet<&str> = seen.keys().map(String::as_str).collect();
    // Python sets LC_CTYPE itself when the locale is not a UTF-8 one (PEP 538).
    let allowed: BTreeSet<&str> = [
        "PATH",
        "HOME",
        "LANG",
        "LC_ALL",
        "TZ",
        "TMPDIR",
        "WORKER_LOG",
        "COPIED",
        "LC_CTYPE",
    ]
    .into_iter()
    .collect();
    assert!(
        names.is_subset(&allowed),
        "the worker saw more than the baseline and env: {names:?}"
    );
    let path = std::env::var("PATH").unwrap();
    assert_eq!(seen["PATH"], json!(path));
    assert_eq!(seen["COPIED"], json!(path));
    assert_eq!(seen["WORKER_LOG"], json!(log.to_str().unwrap()));
    for name in ["HOME", "LANG", "TZ"] {
        match std::env::var(name) {
            Ok(value) => assert_eq!(seen[name], json!(value), "{name}"),
            Err(_) => assert!(!seen.contains_key(name), "{name}"),
        }
    }

    // The worker is stopped when the run ends.
    let decide = step(&host, &decide, call("pid")).await;
    let pid = decide["event"]["value"]["pid"].as_u64().unwrap();
    host.decide(&decide, json!({}), json!({"type": "finish"}))
        .await;
    assert_eq!(host.settle("r1").await["status"], "completed");
    #[cfg(target_os = "linux")]
    exits(pid).await;
    let _ = pid;
    assert_valid_for_workers(&log);
    host.close().await;
    host.assert_clean();
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn workers_that_cannot_be_started_refuse_start() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("worker.log");
    let mut settings = Settings::default();
    settings.workers.allow_env_from =
        vec!["REINS_RUNTIME_TEST_VARIABLE_THAT_IS_NEVER_SET".to_owned()];
    let host = Host::with(RuntimeOptions::new(settings));
    hello_as_driver(&host).await;

    let mut worker = test_worker(&log);
    worker["env"]["TOKEN"] = json!({"from": "REINS_RUNTIME_TEST_VARIABLE_THAT_IS_NEVER_SET"});
    let error = host
        .err("start", driven("r1", worker, &["pid"], json!({})))
        .await;
    assert_eq!(error["code"], "validation_failed", "{error}");
    assert_eq!(error["data"]["path"], "/config/workers/tw/env/TOKEN");
    assert_eq!(error["data"]["stage"], "config");

    // A variable the settings do not list is not copied, whether it is set or not.
    let mut worker = test_worker(&log);
    worker["env"]["COPIED"] = json!({"from": "PATH"});
    let error = host
        .err("start", driven("r0", worker, &["pid"], json!({})))
        .await;
    assert_eq!(error["code"], "denied", "{error}");
    assert_eq!(error["data"]["path"], "/config/workers/tw/env/COPIED");
    assert_eq!(error["data"]["reason"], "env_not_allowed");

    let error = host
        .err(
            "start",
            driven(
                "r2",
                json!({"command": ["reins-runtime-test-no-such-program"]}),
                &[],
                json!({}),
            ),
        )
        .await;
    assert_eq!(error["code"], "validation_failed", "{error}");
    assert_eq!(error["data"]["path"], "/config/workers/tw/command/0");

    // A worker that exits before it answers hello.
    let error = host
        .err(
            "start",
            driven(
                "r3",
                json!({"command": ["python3", "-I", "-c", "import sys; sys.exit(1)"]}),
                &[],
                json!({}),
            ),
        )
        .await;
    assert_eq!(error["code"], "validation_failed", "{error}");
    assert_eq!(error["data"]["path"], "/config/workers/tw");

    // A tool that no source provides.
    let error = host
        .err(
            "start",
            driven("r4", test_worker(&log), &["nothing"], json!({})),
        )
        .await;
    assert_eq!(error["code"], "validation_failed", "{error}");
    assert!(worker_log(&log)
        .iter()
        .all(|(_, message)| message["op"] == "hello"));
    host.close().await;
    host.assert_clean();
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn without_a_handshake_the_configuration_says_what_a_worker_serves() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("worker.log");
    let host = Host::start();
    hello_as_driver(&host).await;
    let mut worker = test_worker(&log);
    worker["handshake"] = json!(false);
    worker["provides"] = json!({"tools": [plain_tool("pid", true)], "models": [{"name": "echo"}]});
    host.ok(
        "start",
        driven(
            "r1",
            worker,
            &["pid"],
            json!({"models": {"coder": {"provider": "echo", "model": "m-1", "options": {"temperature": 0}}}}),
        ),
    )
    .await;
    let decide = host.next_request().await;
    let decide = step(&host, &decide, call("pid")).await;
    assert!(decide["event"]["value"]["pid"].is_u64(), "{decide}");
    let decide = step(
        &host,
        &decide,
        json!({"type": "model", "name": "coder", "args": {"q": "hi"}}),
    )
    .await;
    assert_eq!(
        decide["event"]["value"],
        json!({"args": {"q": "hi"}, "options": {"role": "coder", "model": "m-1", "options": {"temperature": 0}}})
    );
    host.decide(&decide, json!({}), json!({"type": "finish"}))
        .await;
    assert_eq!(host.settle("r1").await["status"], "completed");
    let entries = worker_log(&log);
    assert!(
        entries.iter().all(|(_, message)| message["op"] == "invoke"),
        "{entries:?}"
    );
    assert_eq!(entries.len(), 2);
    // The worker connection serves one run: the request id is the call ID.
    assert_eq!(entries[0].1["run"], "r1");
    assert!(!entries[0].1["id"].as_str().unwrap().contains('/'));
    assert_eq!(entries[0].1["effect"], "r1/0");
    assert_valid_for_workers(&log);
    host.close().await;
    host.assert_clean();
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn an_exited_worker_is_restarted_and_calls_that_may_be_repeated_are_sent_again() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("worker.log");
    let mut settings = Settings::default();
    settings.workers.max_restarts = 2;
    let host = Host::with(RuntimeOptions::new(settings));
    hello_as_driver(&host).await;
    host.ok(
        "start",
        driven(
            "r1",
            test_worker(&log),
            &["flaky", "crash", "die", "pid"],
            json!({}),
        ),
    )
    .await;
    let decide = host.next_request().await;

    // Idempotent: the call is sent again to the restarted worker, as a new attempt of the same
    // effect: with an id of its own and what is left of the deadline (section 7.3). The first
    // attempt took at least 50 ms before the worker exited.
    let decide = step(&host, &decide, call("flaky")).await;
    assert_eq!(decide["event"]["value"], json!({"attempt": 2}), "{decide}");
    let invokes: Vec<(u64, Value)> = worker_log(&log)
        .into_iter()
        .filter(|(_, message)| message["capability"] == "tool:flaky")
        .collect();
    assert_eq!(invokes.len(), 2);
    assert_ne!(invokes[0].0, invokes[1].0, "a new process");
    let (first, second) = (&invokes[0].1, &invokes[1].1);
    assert_ne!(first["id"], second["id"], "every attempt has its own id");
    assert_eq!(
        second["id"],
        format!("{}~2", first["id"].as_str().unwrap()),
        "{second}"
    );
    assert_eq!(first["effect"], second["effect"]);
    let (first_ms, second_ms) = (
        first["deadline_ms"].as_u64().unwrap(),
        second["deadline_ms"].as_u64().unwrap(),
    );
    assert!(
        second_ms >= 1 && second_ms + 50 <= first_ms,
        "deadline_ms {first_ms}, then {second_ms}"
    );

    // Not idempotent: whether it took effect is unknown (section 10.3).
    let decide = step(&host, &decide, call("crash")).await;
    // The runtime knows this, not the tool: the controller gets `unknown_outcome` itself
    // (section 10.3), not wrapped as an error of the tool.
    let error = &decide["event"]["error"];
    assert_eq!(error["code"], "unknown_outcome", "{decide}");
    let crashes = worker_log(&log)
        .into_iter()
        .filter(|(_, message)| message["capability"] == "tool:crash")
        .count();
    assert_eq!(
        crashes, 1,
        "a call that is not idempotent is not sent again"
    );

    // Without a restart left the call fails with internal.
    let decide = step(&host, &decide, call("die")).await;
    assert_eq!(decide["event"]["error"]["code"], "internal", "{decide}");
    let hellos = worker_log(&log)
        .into_iter()
        .filter(|(_, message)| message["op"] == "hello")
        .count();
    assert_eq!(hellos, 3, "the first process and two restarts");
    let decide = step(&host, &decide, call("pid")).await;
    assert_eq!(decide["event"]["error"]["code"], "internal", "{decide}");
    host.decide(&decide, json!({}), json!({"type": "finish"}))
        .await;
    assert_eq!(host.settle("r1").await["status"], "completed");
    assert_valid_for_workers(&log);
    host.close().await;
    host.assert_clean();
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn deadlines_cancel_malformed_output_and_deltas_on_a_worker_connection() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("worker.log");
    let host = Host::start();
    hello_as_driver(&host).await;
    host.ok(
        "start",
        driven(
            "r1",
            test_worker(&log),
            &["hang", "garbage", "progress", "pid"],
            json!({"deadlines": {"tool_ms": 400}}),
        ),
    )
    .await;
    let decide = host.next_request().await;

    // The deadline closes the call and tells the worker to stop.
    let decide = step(&host, &decide, call("hang")).await;
    assert_eq!(
        decide["event"]["error"]["code"], "deadline_exceeded",
        "{decide}"
    );
    let (_, hang) = logged(&log, |message| message["capability"] == "tool:hang").await;
    let (_, cancel) = logged(&log, |message| message["op"] == "cancel").await;
    assert_eq!(cancel["id"], hang["id"]);
    let (first_pid, _) = logged(&log, |message| message["op"] == "hello").await;

    // A line that is not JSON fails the call and ends the connection; the worker is restarted
    // for the next call.
    let decide = step(&host, &decide, call("garbage")).await;
    let error = &decide["event"]["error"];
    assert_eq!(error["code"], "tool_failed", "{decide}");
    assert_eq!(error["data"]["cause"]["code"], "invalid_message");
    #[cfg(target_os = "linux")]
    exits(first_pid).await;

    // Deltas reach subscribers as tool.progress.
    let sub = host.ok("subscribe", json!({"run": "r1", "after": 0})).await["sub"].clone();
    let decide = step(&host, &decide, call("progress")).await;
    assert_eq!(decide["event"]["value"], json!({"steps": 2}), "{decide}");
    // A subscriber that falls behind may see the two deltas merged into one (`coalesced`).
    let mut deltas = 0;
    while deltas < 2 {
        let progress = host
            .notification_where(|message| {
                message["sub"] == sub && message["event"]["type"] == "tool.progress"
            })
            .await;
        deltas += progress["event"]["coalesced"].as_u64().unwrap_or(1);
        assert_eq!(progress["event"]["delta"], json!({"step": deltas}));
    }
    let decide = step(&host, &decide, call("pid")).await;
    let pid = decide["event"]["value"]["pid"].as_u64().unwrap();
    assert_ne!(pid, first_pid);

    // Cancelling the run stops its worker.
    host.ok("cancel", json!({"run": "r1"})).await;
    assert_eq!(host.settle("r1").await["status"], "cancelled");
    #[cfg(target_os = "linux")]
    exits(pid).await;
    assert_valid_for_workers(&log);
    host.close().await;
    host.assert_clean();
}

fn misbehaving(run: &str, mode: &str, extra: Value) -> Value {
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../examples/harness_demo/tests/workers/misbehave.py");
    let mut config = json!({
        "version": 1,
        "controller": {"kind": "worker", "name": "repair", "worker": "ctl"},
        "workers": {"ctl": {
            "command": ["python3", "-I", script.to_str().unwrap(), mode],
            "handshake": false,
            "provides": {"controllers": [{"name": "repair"}]},
        }},
        "models": {"coder": {"provider": "scripted"}},
    });
    for (key, value) in extra.as_object().unwrap() {
        config[key] = value.clone();
    }
    start_params(run, json!({"task": TASK, "max_attempts": 2}), config, None)
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn a_controller_worker_that_breaks_the_contract_fails_its_run() {
    let mut settings = Settings::default();
    settings.workers.max_restarts = 1;
    let host = Host::with(RuntimeOptions::new(settings));
    host.hello(json!({"models": [{"name": "scripted"}]})).await;
    let cases = [
        ("garbage", json!({}), "invalid_message"),
        ("wrong_id", json!({}), "mismatched_reply"),
        ("input_action", json!({}), "unsupported_action"),
        ("emit", json!({}), "unsupported_capability"),
        ("error_reply", json!({}), "internal"),
        (
            "silent",
            json!({"deadlines": {"decide_ms": 400}}),
            "deadline_exceeded",
        ),
        ("exit", json!({}), "internal"),
    ];
    for (index, (mode, extra, cause)) in cases.into_iter().enumerate() {
        let run = format!("r{index}");
        host.ok("start", misbehaving(&run, mode, extra)).await;
        let result = host.settle(&run).await;
        assert_eq!(result["status"], "failed", "{mode}: {result}");
        assert_eq!(
            result["error"]["code"], "controller_failed",
            "{mode}: {result}"
        );
        assert_eq!(
            result["error"]["data"]["cause"]["code"], cause,
            "{mode}: {result}"
        );
    }

    host.close().await;
    host.assert_clean();
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn a_decide_resent_to_a_restarted_worker_carries_less_time() {
    // With `deadline` negotiated, a decide request carries the time the engine waits for it.
    // Sent again to a restarted worker it keeps its `id` and is identical apart from
    // `deadline_ms`, which is what is left (sections 6.1 and 6.5, revision 1.4). Without the
    // capability neither request carries it.
    for (capabilities, negotiated) in [("finish,deadline", true), ("finish", false)] {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("worker.log");
        let mut settings = Settings::default();
        settings.workers.max_restarts = 1;
        let host = Host::with(RuntimeOptions::new(settings));
        host.hello(json!({})).await;
        let mut worker = test_worker(&log);
        worker["env"]["WORKER_CAPABILITIES"] = json!(capabilities);
        let config = json!({
            "version": 1,
            "controller": {"kind": "worker", "worker": "tw", "name": "flaky"},
            "workers": {"tw": worker},
            "deadlines": {"decide_ms": 20_000},
        });
        host.ok("start", start_params("r1", json!({}), config, None))
            .await;
        let result = host.settle("r1").await;
        assert_eq!(result["status"], "completed", "{capabilities}: {result}");
        let decides: Vec<(u64, Value)> = worker_log(&log)
            .into_iter()
            .filter(|(_, message)| message["op"] == "decide")
            .collect();
        assert_eq!(decides.len(), 2, "{capabilities}");
        assert_ne!(decides[0].0, decides[1].0, "a new process");
        let (mut first, mut second) = (decides[0].1.clone(), decides[1].1.clone());
        let first_ms = first.as_object_mut().unwrap().remove("deadline_ms");
        let second_ms = second.as_object_mut().unwrap().remove("deadline_ms");
        assert_eq!(first, second, "the same request, with the same id");
        if negotiated {
            let (first_ms, second_ms) = (
                first_ms.and_then(|ms| ms.as_u64()).expect("deadline_ms"),
                second_ms.and_then(|ms| ms.as_u64()).expect("deadline_ms"),
            );
            assert!(first_ms <= 20_000, "{first_ms}");
            assert!(
                second_ms >= 1 && second_ms + 50 <= first_ms,
                "deadline_ms {first_ms}, then {second_ms}"
            );
            assert_eq!(result["output"]["deadline_ms"], second_ms);
        } else {
            assert_eq!((first_ms, second_ms), (None, None));
            assert_eq!(result["output"]["deadline_ms"], Value::Null);
        }
        assert_valid_for_workers(&log);
        host.close().await;
        host.assert_clean();
    }
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn a_worker_that_exits_mid_call_reconciles_unknown_in_call() {
    // A call of a tool that is not idempotent is in flight when its worker exits: the runtime
    // reconciles it at once (section 10.3, revision 1.4). A worker tool has no reconcile, so the
    // outcome is `unknown`: `effect.reconciled` reports it, then `tool.failed` with
    // `unknown_outcome`, which names the effect and the cause, and the call is never sent again.
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("worker.log");
    let host = Host::start();
    hello_as_driver(&host).await;
    host.ok(
        "start",
        driven("r1", test_worker(&log), &["crash"], json!({})),
    )
    .await;
    let decide = host.next_request().await;
    let decide = step(&host, &decide, call("crash")).await;
    let error = &decide["event"]["error"];
    assert_eq!(error["code"], "unknown_outcome", "{decide}");
    assert_eq!(error["data"]["effect"], "r1/0", "{decide}");
    assert!(error["data"]["cause"]["code"].is_string(), "{decide}");
    host.decide(&decide, json!({}), json!({"type": "finish"}))
        .await;
    assert_eq!(host.settle("r1").await["status"], "completed");
    let events = host.events("r1").await;
    let of_effect: Vec<&Value> = events
        .iter()
        .filter(|event| event["effect"] == "r1/0" && event["type"] != "step.decided")
        .collect();
    let types: Vec<&str> = of_effect
        .iter()
        .map(|event| event["type"].as_str().unwrap())
        .collect();
    assert_eq!(
        types,
        [
            "policy.decided",
            "tool.started",
            "effect.reconciled",
            "tool.failed"
        ],
        "{of_effect:?}"
    );
    assert_eq!(of_effect[2]["outcome"], "unknown", "{}", of_effect[2]);
    assert_eq!(of_effect[2]["tool"], "crash", "{}", of_effect[2]);
    assert_eq!(
        of_effect[3]["error"]["code"], "unknown_outcome",
        "{}",
        of_effect[3]
    );
    let crashes = worker_log(&log)
        .into_iter()
        .filter(|(_, message)| message["capability"] == "tool:crash")
        .count();
    assert_eq!(
        crashes, 1,
        "a call that is not idempotent is not sent again"
    );
    host.close().await;
    host.assert_clean();
}
