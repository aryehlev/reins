//! Containment of process workers (protocol sections 4.3, 10.12 and 12 rule 6, revision 1.4):
//! workers start through the runtime's resident launcher with `workers.limits`, and a worker
//! that declares a `sandbox` tool runs in the sandbox, network included, for its whole life. The
//! runtime learns that from the worker's hello: a worker first started outside is stopped and
//! started again inside (and must answer hello the same way there), and the runtime remembers
//! it for the next start.
#![cfg(target_os = "linux")]

mod support;

use std::path::{Path, PathBuf};
use std::time::Duration;

use reins_runtime::{RuntimeOptions, Settings};
use serde_json::{json, Value};
use support::*;

fn tool_worker() -> String {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/workers/tool_worker.py")
        .display()
        .to_string()
}

fn python() -> bool {
    std::process::Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
}

/// Whether this machine lets an unprivileged process create the sandbox's namespaces.
fn sandbox_works() -> bool {
    std::process::Command::new("unshare")
        .args(["--user", "--map-root-user", "--net", "--mount", "true"])
        .output()
        .is_ok_and(|output| output.status.success())
}

/// Whether the tests of the sandbox can run here; says so when they are skipped. With
/// `REINS_REQUIRE_SANDBOX` set they fail instead, which is how the release checklist and CI make
/// sure that they ran.
fn sandbox_available() -> bool {
    let missing = match (python(), sandbox_works()) {
        (true, true) => return true,
        (false, _) => "python3",
        (true, false) => "user namespaces",
    };
    assert!(
        std::env::var_os("REINS_REQUIRE_SANDBOX").is_none(),
        "REINS_REQUIRE_SANDBOX is set, and this machine has no {missing}"
    );
    eprintln!("skipped: {missing} not available");
    false
}

/// A state directory, and the worker's log in the directory every run of a test uses as the
/// root of its `local` workspace, which a sandboxed worker may write.
struct Scratch {
    _dir: tempfile::TempDir,
    state: PathBuf,
    root: PathBuf,
    log: PathBuf,
}

fn scratch() -> Scratch {
    scratch_in(tempfile::tempdir().unwrap())
}

fn scratch_in(dir: tempfile::TempDir) -> Scratch {
    let state = dir.path().join("state");
    let root = dir.path().join("root");
    std::fs::create_dir_all(&root).unwrap();
    Scratch {
        log: root.join("worker.log"),
        root,
        state,
        _dir: dir,
    }
}

/// A runtime with the binary's launcher, its state in `scratch`, and `extra` settings.
fn runtime(scratch: &Scratch, extra: Value) -> std::sync::Arc<Host> {
    let mut settings = json!({"state_dir": scratch.state});
    for (key, value) in extra.as_object().cloned().unwrap_or_default() {
        settings[key] = value;
    }
    let settings = Settings::from_json(&settings.to_string()).expect("valid settings");
    Host::with(
        RuntimeOptions::new(settings).with_worker_launcher(env!("CARGO_BIN_EXE_reins-runtime")),
    )
}

/// The test worker in sandbox mode `mode` (`no`, `declare` or `differ`).
fn worker(scratch: &Scratch, mode: &str) -> Value {
    let outside = std::fs::read_link("/proc/self/ns/net").unwrap();
    json!({
        "command": ["python3", "-I", tool_worker()],
        "env": {
            "WORKER_LOG": scratch.log,
            "WORKER_SANDBOX": mode,
            "WORKER_OUTSIDE_NET": outside.to_str().unwrap(),
        },
    })
}

fn driven(scratch: &Scratch, run: &str, worker: Value, tools: &[&str]) -> Value {
    start_params(
        run,
        json!({}),
        json!({
            "version": 1,
            "controller": {"kind": "host", "name": "driver"},
            "workers": {"tw": worker},
            "tools": tools,
            "policy": {"default": "allow"},
        }),
        Some(json!({"kind": "local", "root": scratch.root})),
    )
}

/// Every start the worker logged: whether it was in the sandbox.
fn starts(log: &Path) -> Vec<bool> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|entry| entry["message"]["started"] == true)
        .map(|entry| entry["message"]["sandboxed"] == true)
        .collect()
}

/// Call `tool` and return the next decide request's event.
async fn call(host: &Host, decide: &Value, tool: &str) -> Value {
    call_with(host, decide, tool, json!({})).await
}

/// Call `tool` with `args` and return the next decide request's event.
async fn call_with(host: &Host, decide: &Value, tool: &str, args: Value) -> Value {
    host.decide(
        decide,
        json!({}),
        json!({"type": "tool", "name": tool, "args": args}),
    )
    .await;
    let next = host.next_request().await;
    assert_eq!(next["op"], "decide", "{next}");
    next
}

async fn finish(host: &Host, decide: &Value, run: &str) {
    host.decide(
        decide,
        json!({}),
        json!({"type": "finish", "output": "done"}),
    )
    .await;
    let result = host.settle(run).await;
    assert_eq!(result["status"], "completed", "{result}");
}

/// The soft limit of open files of `pid`.
fn open_files(pid: u64) -> u64 {
    std::fs::read_to_string(format!("/proc/{pid}/limits"))
        .unwrap()
        .lines()
        .find(|line| line.starts_with("Max open files"))
        .and_then(|line| line.split_whitespace().nth(3))
        .and_then(|soft| soft.parse().ok())
        .expect("the limit of open files")
}

#[tokio::test]
async fn a_worker_is_restarted_into_the_sandbox_after_hello_and_remembered() {
    if !sandbox_available() {
        return;
    }
    let scratch = scratch();
    let host = runtime(&scratch, json!({}));
    host.hello(json!({"controllers": [{"name": "driver"}]}))
        .await;
    host.ok(
        "start",
        driven(
            &scratch,
            "r1",
            worker(&scratch, "declare"),
            &["boxed", "where"],
        ),
    )
    .await;
    // Started outside, the worker declared a sandbox tool in its hello: it was started again
    // inside, and serves every tool there.
    assert_eq!(starts(&scratch.log), [false, true]);
    let decide = host.next_request().await;
    let decide = call(&host, &decide, "boxed").await;
    assert_eq!(decide["event"]["value"]["sandboxed"], true, "{decide}");
    let decide = call(&host, &decide, "where").await;
    assert_eq!(decide["event"]["value"]["sandboxed"], true, "{decide}");
    finish(&host, &decide, "r1").await;

    // The next run with the same worker starts it in the sandbox at once.
    host.ok(
        "start",
        driven(&scratch, "r2", worker(&scratch, "declare"), &["where"]),
    )
    .await;
    assert_eq!(starts(&scratch.log), [false, true, true]);
    let decide = host.next_request().await;
    let decide = call(&host, &decide, "where").await;
    assert_eq!(decide["event"]["value"]["sandboxed"], true, "{decide}");
    finish(&host, &decide, "r2").await;

    // A worker that declares no sandbox tool runs outside, once.
    std::fs::remove_file(&scratch.log).unwrap();
    host.ok(
        "start",
        driven(&scratch, "r3", worker(&scratch, "no"), &["where"]),
    )
    .await;
    assert_eq!(starts(&scratch.log), [false]);
    let decide = host.next_request().await;
    let decide = call(&host, &decide, "where").await;
    assert_eq!(decide["event"]["value"]["sandboxed"], false, "{decide}");
    finish(&host, &decide, "r3").await;
    host.close().await;
    host.assert_clean();
}

/// A sandboxed worker may write its own run's directory of workspace copies and the run's
/// local root, and nothing of another run (section 10.12): before review finding
/// S8P3-ROBUST-03, every run's copies (`<state>/workspaces/runs`) were writable.
#[tokio::test]
async fn a_sandboxed_worker_writes_only_its_own_runs_workspaces() {
    if !sandbox_available() {
        return;
    }
    // Outside the temporary directory, which the sandbox replaces: the worker sees the real
    // state directory, read-only.
    let scratch = scratch_in(tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap());
    let runs = scratch.state.join("workspaces").join("runs");
    // Another run's copy, laid out as the provider lays it out.
    let theirs = runs.join("other").join("workspaces").join("w").join("tree");
    std::fs::create_dir_all(&theirs).unwrap();
    let host = runtime(&scratch, json!({}));
    host.hello(json!({"controllers": [{"name": "driver"}]}))
        .await;
    host.ok(
        "start",
        driven(&scratch, "r1", worker(&scratch, "declare"), &["boxed"]),
    )
    .await;
    let own = runs.join("r1").join("probe.txt");
    let local = scratch.root.join("probe.txt");
    let other = theirs.join("lib.rs");
    let beside = runs.join("beside.txt");
    let paths = [&own, &local, &other, &beside].map(|path| path.to_str().unwrap().to_owned());
    let decide = host.next_request().await;
    let decide = call_with(&host, &decide, "boxed", json!({"write": paths})).await;
    let value = &decide["event"]["value"];
    assert_eq!(value["sandboxed"], true, "{decide}");
    let written = &value["written"];
    assert_eq!(written[&paths[0]], true, "{decide}");
    assert_eq!(written[&paths[1]], true, "{decide}");
    assert_ne!(written[&paths[2]], true, "{decide}");
    assert_ne!(written[&paths[3]], true, "{decide}");
    assert!(own.is_file() && local.is_file());
    assert!(!other.exists() && !beside.exists());
    finish(&host, &decide, "r1").await;
    host.close().await;
    host.assert_clean();
}

/// A sandboxed worker reaches none of the machine's or the session's sockets: a listener in
/// the directory its `XDG_RUNTIME_DIR` names and, when this process may create one, a listener
/// under `/run` (review finding S8P3-ROBUST-01).
#[tokio::test]
async fn a_sandboxed_worker_reaches_no_runtime_socket() {
    if !sandbox_available() {
        return;
    }
    let scratch = scratch_in(tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap());
    let session = scratch.state.parent().unwrap().join("xdg");
    std::fs::create_dir_all(&session).unwrap();
    let bus = session.join("bus");
    let mut listeners = vec![std::os::unix::net::UnixListener::bind(&bus).unwrap()];
    let mut sockets = vec![bus.to_str().unwrap().to_owned()];
    let machine = PathBuf::from(format!(
        "/run/reins-containment-test-{}",
        std::process::id()
    ));
    if std::fs::create_dir(&machine).is_ok() {
        let socket = machine.join("daemon.sock");
        listeners.push(std::os::unix::net::UnixListener::bind(&socket).unwrap());
        sockets.push(socket.to_str().unwrap().to_owned());
    }
    let mut boxed = worker(&scratch, "declare");
    boxed["env"]["XDG_RUNTIME_DIR"] = json!(session);
    let host = runtime(&scratch, json!({}));
    host.hello(json!({"controllers": [{"name": "driver"}]}))
        .await;
    host.ok("start", driven(&scratch, "r1", boxed, &["boxed"]))
        .await;
    let decide = host.next_request().await;
    let decide = call_with(&host, &decide, "boxed", json!({"connect": sockets})).await;
    let _ = std::fs::remove_dir_all(&machine);
    drop(listeners);
    let value = &decide["event"]["value"];
    assert_eq!(value["sandboxed"], true, "{decide}");
    for socket in &sockets {
        assert_ne!(value["connected"][socket], true, "{decide}");
    }
    finish(&host, &decide, "r1").await;
    host.close().await;
    host.assert_clean();
}

#[tokio::test]
async fn a_changed_hello_fails_the_worker_start() {
    if !sandbox_available() {
        return;
    }
    let scratch = scratch();
    let host = runtime(&scratch, json!({}));
    host.hello(json!({"controllers": [{"name": "driver"}]}))
        .await;
    let error = host
        .err(
            "start",
            driven(&scratch, "r1", worker(&scratch, "differ"), &["boxed"]),
        )
        .await;
    assert_eq!(error["code"], "validation_failed", "{error}");
    assert_eq!(error["data"]["path"], "/config/workers/tw", "{error}");
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("answered hello differently in the sandbox than outside it"),
        "{error}"
    );
    assert_eq!(starts(&scratch.log), [false, true]);
    // The run did not start: the directory of its workspace copies, created for the sandbox,
    // is gone again.
    let runs = scratch.state.join("workspaces").join("runs");
    assert!(!runs.join("r1").exists(), "{}", runs.display());
    host.close().await;
    host.assert_clean();
}

/// Wait until `path` no longer exists.
async fn gone_eventually(path: &Path) {
    for _ in 0..200 {
        if !path.exists() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("{} is still there", path.display());
}

/// A run whose start fails after its workers started (here: the engine refuses a tool no source
/// offers, after `open`) leaves no empty directory of workspace copies behind; a run that starts
/// keeps its own, with its copies.
#[tokio::test]
async fn a_run_whose_start_fails_after_its_workers_started_leaves_no_directory() {
    if !sandbox_available() {
        return;
    }
    let scratch = scratch();
    let host = runtime(&scratch, json!({}));
    host.hello(json!({"controllers": [{"name": "driver"}]}))
        .await;
    let runs = scratch.state.join("workspaces").join("runs");
    let error = host
        .err(
            "start",
            driven(
                &scratch,
                "r1",
                worker(&scratch, "declare"),
                &["where", "nobody.offers"],
            ),
        )
        .await;
    assert_eq!(error["code"], "validation_failed", "{error}");
    assert!(
        !starts(&scratch.log).is_empty(),
        "the worker started before the start failed"
    );
    // The engine gives the run back in a task of its own.
    gone_eventually(&runs.join("r1")).await;
    host.ok(
        "start",
        driven(&scratch, "r2", worker(&scratch, "declare"), &["where"]),
    )
    .await;
    assert!(
        runs.join("r2").is_dir(),
        "the started run binds its directory"
    );
    let decide = host.next_request().await;
    finish(&host, &decide, "r2").await;
    host.close().await;
    host.assert_clean();
    assert!(runs.join("r2").is_dir(), "the run's copies stay");
}

#[tokio::test]
async fn workers_and_mcp_servers_get_the_limits() {
    if !python() {
        return;
    }
    let scratch = scratch();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("adapters/mcp/tests/fixtures/mcp_server.py");
    let host = runtime(
        &scratch,
        json!({
            "workers": {"limits": {"open_files": 64}},
            "mcp": {"servers": {"fx": {"command": ["python3", "-I", fixture], "effects": []}}}
        }),
    );
    host.hello(json!({"controllers": [{"name": "driver"}]}))
        .await;
    host.ok(
        "start",
        driven(
            &scratch,
            "r1",
            worker(&scratch, "no"),
            &["where", "mcp.fx.pid"],
        ),
    )
    .await;
    let decide = host.next_request().await;
    let decide = call(&host, &decide, "where").await;
    let worker = decide["event"]["value"]["pid"].as_u64().unwrap();
    assert_eq!(open_files(worker), 64);
    let decide = call(&host, &decide, "mcp.fx.pid").await;
    let text = decide["event"]["value"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("{decide}"));
    let server = serde_json::from_str::<Value>(text).unwrap()["pid"]
        .as_u64()
        .unwrap();
    assert_eq!(open_files(server), 64);
    finish(&host, &decide, "r1").await;
    host.close().await;
    host.assert_clean();
}

/// `workers.limits` need the launcher: without one, the runtime does not start.
#[tokio::test]
async fn limits_without_the_launcher_are_refused() {
    let settings =
        Settings::from_json(r#"{"workers": {"limits": {"open_files": 64}}}"#).expect("valid");
    let (host_side, runtime_side) = tokio::io::duplex(1 << 16);
    let (reader, writer) = tokio::io::split(runtime_side);
    let started = tokio::time::timeout(
        Duration::from_secs(20),
        reins_runtime::serve(reader, writer, RuntimeOptions::new(settings)),
    )
    .await
    .expect("the runtime answers");
    drop(host_side);
    let error = started.expect_err("limits without a launcher are refused");
    assert!(error.to_string().contains("workers.limits"), "{error}");
}
