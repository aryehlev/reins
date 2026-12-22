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

use reins_core::workspace::{OpenWorkspace, WorkspaceProvider};
use reins_protocol::common::{EffectClass, WorkspaceKind};
use reins_protocol::ident::{RunId, WorkspaceId};
use reins_runtime::{RuntimeOptions, Settings};
use reins_tools::objects::FailAfter;
use reins_tools::DirWorkspaces;
use serde_json::{json, Value};
use support::*;

const WORKER: &str = include_str!("workers/tool_worker.py");

fn python() -> bool {
    std::process::Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
}

/// Whether `python3` is installed where the sandbox does not hide it: outside the home directory.
fn python_in_the_sandbox() -> bool {
    let Some(home) = std::env::var_os("HOME")
        .and_then(|home| std::fs::canonicalize(home).ok())
        .filter(|home| home.parent().is_some())
    else {
        return true;
    };
    let output = std::process::Command::new("python3")
        .args(["-I", "-c"])
        .arg("import os, sys; print(*map(os.path.realpath, (sys.executable, sys.base_prefix)), sep='\\n')")
        .output()
        .unwrap();
    let paths = String::from_utf8(output.stdout).unwrap();
    paths
        .lines()
        .all(|path| !Path::new(path).starts_with(&home))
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
    let missing = if !python() {
        "python3"
    } else if !sandbox_works() {
        "user namespaces"
    } else if !python_in_the_sandbox() {
        "python3 outside the home directory"
    } else {
        return true;
    };
    assert!(
        std::env::var_os("REINS_REQUIRE_SANDBOX").is_none(),
        "REINS_REQUIRE_SANDBOX is set, and this machine has no {missing}"
    );
    eprintln!("skipped: {missing} not available");
    false
}

/// A state directory, and the worker's log and program in the directory every run of a test uses
/// as the root of its `local` workspace. The sandbox shows that directory, and lets the worker
/// write it, wherever it is; it may hide the repository, which is often below the home directory.
struct Scratch {
    _dir: tempfile::TempDir,
    state: PathBuf,
    root: PathBuf,
    log: PathBuf,
    program: PathBuf,
}

fn scratch() -> Scratch {
    scratch_in(tempfile::tempdir().unwrap())
}

/// A scratch directory the sandbox shows, read-only: neither the temporary directory nor below
/// the home directory, which it replaces.
fn scratch_in_sight() -> Scratch {
    scratch_in(tempfile::tempdir_in("/var/tmp").unwrap())
}

fn scratch_in(dir: tempfile::TempDir) -> Scratch {
    let state = dir.path().join("state");
    let root = dir.path().join("root");
    std::fs::create_dir_all(&root).unwrap();
    let program = root.join("tool_worker.py");
    std::fs::write(&program, WORKER).unwrap();
    Scratch {
        log: root.join("worker.log"),
        program,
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
        "command": ["python3", "-I", scratch.program],
        "env": {
            "WORKER_LOG": scratch.log,
            "WORKER_SANDBOX": mode,
            "WORKER_OUTSIDE_NET": outside.to_str().unwrap(),
        },
    })
}

/// Change what the test worker declares without changing its command or environment.
fn redeclare(program: &Path, sandbox: &str) {
    let line = "SANDBOX = os.environ.get(\"WORKER_SANDBOX\")\n";
    assert_eq!(WORKER.matches(line).count(), 1);
    std::fs::write(program, WORKER.replace(line, sandbox)).unwrap();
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
    let scratch = scratch_in_sight();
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
    // The rest of the state directory is there, read-only.
    assert_eq!(written[&paths[2]], "Read-only file system", "{decide}");
    assert_eq!(written[&paths[3]], "Read-only file system", "{decide}");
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
    let scratch = scratch_in_sight();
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

/// A worker whose program the sandbox hides cannot start there: the error says so, instead of
/// only that it exited. The runtime does not remember it as a sandbox worker, so it starts once
/// it no longer declares a sandbox tool.
#[tokio::test]
async fn a_worker_the_sandbox_hides_fails_with_the_reason_and_is_not_remembered() {
    if !sandbox_available() {
        return;
    }
    let mut scratch = scratch();
    scratch.program = scratch.root.with_file_name("hidden_worker.py");
    std::fs::write(&scratch.program, WORKER).unwrap();
    let host = runtime(&scratch, json!({}));
    host.hello(json!({"controllers": [{"name": "driver"}]}))
        .await;
    let command = worker(&scratch, "declare");
    let error = host
        .err("start", driven(&scratch, "r1", command.clone(), &["boxed"]))
        .await;
    assert_eq!(error["code"], "validation_failed", "{error}");
    let message = error["message"].as_str().unwrap();
    assert!(
        message.contains("it ran in the sandbox")
            && message.contains("the home and temporary directories are empty"),
        "{error}"
    );
    assert_eq!(starts(&scratch.log), [false]);

    redeclare(&scratch.program, "SANDBOX = \"no\"\n");
    host.ok("start", driven(&scratch, "r2", command, &["where"]))
        .await;
    assert_eq!(starts(&scratch.log), [false, false]);
    let decide = host.next_request().await;
    let decide = call(&host, &decide, "where").await;
    assert_eq!(decide["event"]["value"]["sandboxed"], false, "{decide}");
    finish(&host, &decide, "r2").await;
    host.close().await;
    host.assert_clean();
}

/// A runtime started in a project below the home directory, as most are, runs a worker with a
/// sandbox tool although the sandbox hides the directory the worker would inherit: here the
/// binary, with a home directory of its own, its state and the run's workspace in it. The
/// directory it is started in is beside theirs: the sandbox makes the directories above a
/// workspace again, so one of those would be there. Revert check: with `any_directory` false in
/// `worker_sandbox`, the start fails.
#[tokio::test]
async fn a_worker_starts_in_the_sandbox_from_a_project_below_the_home_directory() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    if !sandbox_available() {
        return;
    }
    let mut scratch = scratch_in_sight();
    let home = scratch.root.parent().unwrap().join("home");
    let project = home.join("project");
    let started_in = home.join("elsewhere");
    std::fs::create_dir_all(&started_in).unwrap();
    scratch.state = project.join("state");
    scratch.root = project.join("workspace");
    std::fs::create_dir_all(&scratch.root).unwrap();
    scratch.program = scratch.root.join("tool_worker.py");
    scratch.log = scratch.root.join("worker.log");
    std::fs::write(&scratch.program, WORKER).unwrap();
    let settings = project.join("settings.json");
    std::fs::write(&settings, json!({"state_dir": scratch.state}).to_string()).unwrap();
    let mut runtime = tokio::process::Command::new(env!("CARGO_BIN_EXE_reins-runtime"))
        .arg("--settings")
        .arg(&settings)
        .current_dir(&started_in)
        .env("HOME", &home)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut input = runtime.stdin.take().unwrap();
    let mut output = BufReader::new(runtime.stdout.take().unwrap()).lines();
    let start = driven(&scratch, "r1", worker(&scratch, "declare"), &["boxed"]);
    let hello = json!({
        "protocol": {"min": 1, "max": 1},
        "host": {"name": "test", "version": "0"},
        "capabilities": ["model", "tool", "finish", "fail"],
        "provides": {"controllers": [{"name": "driver"}]},
    });
    for (id, op, params) in [("h1", "hello", hello), ("h2", "start", start)] {
        let request = json!({"v": 1, "id": id, "op": op, "params": params});
        input
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        loop {
            let line = tokio::time::timeout(Duration::from_secs(30), output.next_line())
                .await
                .expect("the runtime answers")
                .unwrap()
                .expect("the output is open");
            let message: Value = serde_json::from_str(&line).unwrap();
            if message["id"] == id && message.get("op").is_none() {
                assert!(message.get("result").is_some(), "{message}");
                break;
            }
        }
    }
    assert_eq!(starts(&scratch.log), [false, true]);
    drop(input);
    let status = tokio::time::timeout(Duration::from_secs(30), runtime.wait())
        .await
        .expect("the runtime ends with its input")
        .unwrap();
    assert!(status.success(), "{status}");
}

/// What the runtime remembers never makes a start fail: a worker that ran in the sandbox and
/// then changed so that it cannot is asked again outside.
#[tokio::test]
async fn a_remembered_worker_that_no_longer_starts_in_the_sandbox_is_asked_again() {
    if !sandbox_available() {
        return;
    }
    let scratch = scratch();
    let host = runtime(&scratch, json!({}));
    host.hello(json!({"controllers": [{"name": "driver"}]}))
        .await;
    let command = worker(&scratch, "declare");
    host.ok("start", driven(&scratch, "r1", command.clone(), &["where"]))
        .await;
    let decide = host.next_request().await;
    finish(&host, &decide, "r1").await;
    assert_eq!(starts(&scratch.log), [false, true]);

    redeclare(
        &scratch.program,
        "SANDBOX = \"no\"\n\
         if os.readlink(\"/proc/self/ns/net\") != os.environ[\"WORKER_OUTSIDE_NET\"]:\n    \
         sys.exit(\"this worker needs the network\")\n",
    );
    host.ok("start", driven(&scratch, "r2", command, &["where"]))
        .await;
    assert_eq!(starts(&scratch.log), [false, true, false]);
    let decide = host.next_request().await;
    let decide = call(&host, &decide, "where").await;
    assert_eq!(decide["event"]["value"]["sandboxed"], false, "{decide}");
    finish(&host, &decide, "r2").await;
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

/// The start of a run whose sandboxed worker does not answer `hello`, given up because the host
/// ended its input, leaves no directory of the run behind either.
#[tokio::test]
async fn a_start_that_is_given_up_while_its_worker_starts_leaves_no_directory() {
    if !sandbox_available() {
        return;
    }
    let scratch = scratch();
    let hello = "        if op == \"hello\":\n";
    assert_eq!(WORKER.matches(hello).count(), 1);
    let silent =
        format!("        if op == \"hello\" and sandboxed():\n            continue\n{hello}");
    std::fs::write(&scratch.program, WORKER.replace(hello, &silent)).unwrap();
    let host = runtime(&scratch, json!({}));
    host.hello(json!({"controllers": [{"name": "driver"}]}))
        .await;
    let params = driven(&scratch, "r1", worker(&scratch, "declare"), &["where"]);
    let start = json!({"v": 1, "id": "s1", "op": "start", "params": params});
    host.send(&start).await;
    started_in_the_sandbox(&scratch).await;
    let run_dir = scratch.state.join("workspaces").join("runs").join("r1");
    assert!(run_dir.is_dir(), "the sandbox binds it");
    host.close().await;
    gone_eventually(&run_dir).await;
    host.assert_clean();
}

/// Wait until the worker runs in the sandbox, after its first start outside of it.
async fn started_in_the_sandbox(scratch: &Scratch) {
    for _ in 0..400 {
        if starts(&scratch.log) == [false, true] {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the worker started: {:?}", starts(&scratch.log));
}

/// Two processes that share a state directory start the same run at the same time, each with a
/// sandboxed worker of its own that sees the run's directory. The first one fails and takes the
/// directory away. The worker of the second one, whose start goes on, is started again and
/// writes the new one, also when it may not be restarted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sandboxed_worker_sees_the_directory_of_its_run_after_another_start_failed() {
    if !sandbox_available() {
        return;
    }
    let scratch = scratch_in_sight();
    let state = scratch.state.join("workspaces");
    let run_dir = state.join("runs").join("r1");
    let failing = DirWorkspaces::builder(&state).fail_after(FailAfter::once(0));
    let other = failing.build().unwrap();
    let run = RunId::new("r1").unwrap();
    let claim = other.claim(&run).await.unwrap();

    let host = runtime(&scratch, json!({"workers": {"max_restarts": 0}}));
    host.hello(json!({"controllers": [{"name": "driver"}]}))
        .await;
    let params = driven(&scratch, "r1", worker(&scratch, "declare"), &["boxed"]);
    let start = tokio::spawn({
        let host = host.clone();
        async move { host.ok("start", params).await }
    });
    started_in_the_sandbox(&scratch).await;
    let grants = vec![EffectClass::FsRead, EffectClass::FsWrite];
    let spec = DirWorkspaces::spec(WorkspaceKind::Local, &scratch.root, grants);
    let request = OpenWorkspace::new(run, WorkspaceId::new("ws_1").unwrap(), spec);
    assert!(other.open(request).await.is_err());
    assert!(!run_dir.exists(), "the failed start takes it away");
    drop(claim);
    start.await.unwrap();

    let own = run_dir.join("probe.txt").to_str().unwrap().to_owned();
    let decide = host.next_request().await;
    let decide = call_with(&host, &decide, "boxed", json!({"write": [own]})).await;
    let value = &decide["event"]["value"];
    assert_eq!(value["written"][&own], true, "{decide}");
    assert_eq!(value["sandboxed"], true, "{decide}");
    assert_eq!(starts(&scratch.log), [false, true, true]);
    // It is not started again as long as the directory is the same.
    let decide = call_with(&host, &decide, "boxed", json!({"write": [own]})).await;
    assert_eq!(decide["event"]["value"]["written"][&own], true, "{decide}");
    assert_eq!(starts(&scratch.log), [false, true, true]);
    finish(&host, &decide, "r1").await;
    host.close().await;
    host.assert_clean();
}

/// Another process that shares the state directory gave a start of the same run up and removed the
/// empty directory of the run, before the worker of this start is in its sandbox, or before it is
/// started again. The worker gets the directory all the same.
#[tokio::test]
async fn a_sandboxed_worker_starts_although_the_directory_of_its_run_was_removed() {
    if !sandbox_available() {
        return;
    }
    let scratch = scratch_in_sight();
    let run_dir = |run: &str| scratch.state.join("workspaces/runs").join(run);
    // The first hello, outside of the sandbox, is answered once the test says so.
    let hello = "        if op == \"hello\":\n";
    assert_eq!(WORKER.matches(hello).count(), 1);
    let go = scratch.root.join("go");
    let waiting = format!(
        "        if op == \"hello\" and not sandboxed():\n            import time\n            \
         while not os.path.exists({go:?}): time.sleep(0.01)\n{hello}"
    );
    std::fs::write(&scratch.program, WORKER.replace(hello, &waiting)).unwrap();
    let host = runtime(&scratch, json!({}));
    host.hello(json!({"controllers": [{"name": "driver"}]}))
        .await;

    let params = driven(&scratch, "r1", worker(&scratch, "declare"), &["boxed"]);
    let start = tokio::spawn({
        let host = host.clone();
        async move { host.ok("start", params).await }
    });
    for _ in 0..400 {
        if starts(&scratch.log) == [false] {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    std::fs::remove_dir(run_dir("r1")).unwrap();
    std::fs::write(&go, "").unwrap();
    start.await.unwrap();
    let decide = host.next_request().await;
    let decide = call(&host, &decide, "boxed").await;
    assert_eq!(decide["event"]["value"]["sandboxed"], true, "{decide}");
    finish(&host, &decide, "r1").await;

    // Nothing else makes the directory of a run that has no workspace. (The worker keeps no log
    // here: the directory of the program is read-only.)
    let mut quiet = worker(&scratch, "declare");
    quiet["env"]["WORKER_LOG"] = json!("/dev/null");
    let mut params = driven(&scratch, "r2", quiet, &["boxed", "crash"]);
    params["task"].as_object_mut().unwrap().remove("workspace");
    host.ok("start", params).await;
    let decide = host.next_request().await;
    std::fs::remove_dir(run_dir("r2")).unwrap();
    let decide = call(&host, &decide, "crash").await;
    let decide = call(&host, &decide, "boxed").await;
    assert_eq!(decide["event"]["value"]["sandboxed"], true, "{decide}");
    finish(&host, &decide, "r2").await;
    host.close().await;
    host.assert_clean();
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
