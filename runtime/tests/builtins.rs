//! What the runtime registers itself: the reference controllers, providers that replay
//! recordings (settings `models.replay`), the tools of reins-tools over the state directory's
//! workspaces, and the controllers of reins-coding.

mod support;

use reins_runtime::{RuntimeOptions, Settings};
use serde_json::{json, Value};
use support::*;

#[tokio::test]
async fn a_builtin_controller_and_a_replay_provider_need_nothing_from_the_host() {
    let dir = tempfile::tempdir().unwrap();
    let recording = dir.path().join("coder.jsonl");
    let line = json!({
        "v": 1, "key": "sha256:recorded", "role": "coder", "provider": "recorded",
        "args": {"task": TASK}, "value": {"patch": SECOND_PATCH}
    });
    std::fs::write(&recording, format!("{line}\n")).unwrap();
    let settings: Settings = Settings::from_json(
        &json!({"models": {"replay": {"recorded": {"file": recording, "sequential": true}}}})
            .to_string(),
    )
    .unwrap();
    let host = Host::with(RuntimeOptions::new(settings));
    host.hello(Value::Null).await;
    let config = json!({
        "version": 1,
        "controller": {"kind": "builtin", "name": "one-pass"},
        "models": {"coder": {"provider": "recorded"}},
    });
    host.ok(
        "start",
        start_params("r1", json!({"task": TASK}), config, None),
    )
    .await;
    let result = host.settle("r1").await;
    assert_eq!(result["status"], "completed", "{result}");
    assert_eq!(result["output"], json!({"patch": SECOND_PATCH}));

    // A built-in name the host or a worker also provides refuses the run.
    let host_too = Host::with(RuntimeOptions::new(
        Settings::from_json(
            &json!({"models": {"replay": {"recorded": {"file": recording}}}}).to_string(),
        )
        .unwrap(),
    ));
    host_too
        .hello(json!({"models": [{"name": "recorded"}]}))
        .await;
    let config = json!({
        "version": 1,
        "controller": {"kind": "builtin", "name": "one-pass"},
        "models": {"coder": {"provider": "recorded"}},
    });
    let error = host_too
        .err(
            "start",
            start_params("r1", json!({"task": TASK}), config, None),
        )
        .await;
    assert_eq!(error["code"], "validation_failed", "{error}");
    assert_eq!(error["data"]["path"], "/config/models/coder/provider");
    for host in [host, host_too] {
        host.close().await;
        host.assert_clean();
    }
}

#[tokio::test]
async fn builtin_tools_work_in_a_disposable_workspace_of_the_state_directory() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("shout.py"), SHOUT).unwrap();
    let state = tempfile::tempdir().unwrap();
    let settings = Settings {
        state_dir: Some(state.path().to_path_buf()),
        ..Settings::default()
    };
    let host = Host::with(RuntimeOptions::new(settings));
    host.hello(json!({"controllers": [{"name": "ctl"}]})).await;
    let config = json!({
        "version": 1,
        "controller": {"kind": "host", "name": "ctl"},
        "tools": ["workspace.read", "workspace.write", "check.list"],
        "grants": ["fs.read", "fs.write"],
        "policy": {"default": "allow"},
    });
    let workspace = json!({
        "kind": "disposable",
        "root": root.path().to_str().unwrap(),
        "grants": ["fs.read", "fs.write"],
    });
    host.ok(
        "start",
        start_params("r1", json!({}), config, Some(workspace)),
    )
    .await;
    let decide = host.next_request().await;
    host.decide(
        &decide,
        json!({}),
        json!({"type": "tool", "name": "workspace.read", "args": {"path": "shout.py"}}),
    )
    .await;
    let decide = host.next_request().await;
    assert_eq!(decide["event"]["value"]["content"], SHOUT, "{decide}");
    host.decide(
        &decide,
        json!({}),
        json!({"type": "tool", "name": "workspace.write", "args": {"path": "notes.txt", "content": "note\n", "base_hash": null}}),
    )
    .await;
    let decide = host.next_request().await;
    assert!(decide["event"].get("error").is_none(), "{decide}");
    host.decide(&decide, json!({}), json!({"type": "finish"}))
        .await;
    let result = host.settle("r1").await;
    assert_eq!(result["status"], "completed", "{result}");
    assert_eq!(
        result["diffs"][0]["files"],
        json!([{"change": "added", "path": "notes.txt"}]),
        "{result}"
    );
    // The original is never written; the copy lives in the state directory.
    assert!(!root.path().join("notes.txt").exists());
    assert!(std::fs::read_dir(state.path()).unwrap().next().is_some());
    host.close().await;
    host.assert_clean();
    // A configured state directory stays after the runtime stopped.
    assert!(state.path().is_dir());
}

#[tokio::test]
async fn the_coding_controllers_are_built_in() {
    let host = Host::start();
    host.hello(json!({"models": [{"name": "scripted"}]})).await;
    // coding.review refuses options it does not know, with the path of the member.
    let config = json!({
        "version": 1,
        "controller": {"kind": "builtin", "name": "coding.review", "options": {"no_such_option": 1}},
        "models": {"reviewer": {"provider": "scripted"}},
        "tools": ["workspace.read"],
    });
    let error = host
        .err(
            "start",
            start_params("r1", json!({"task": TASK}), config, None),
        )
        .await;
    assert_eq!(error["code"], "validation_failed", "{error}");
    assert_eq!(error["data"]["stage"], "config");

    // An unknown built-in controller.
    let config = json!({
        "version": 1,
        "controller": {"kind": "builtin", "name": "coding.nothing"},
    });
    let error = host
        .err("start", start_params("r2", json!({}), config, None))
        .await;
    assert_eq!(error["code"], "validation_failed", "{error}");
    assert_eq!(error["data"]["stage"], "config");
    host.close().await;
    host.assert_clean();
}

/// The built-in tools' executor runs commands through the binary's launcher with
/// `tools.limits` (revision 1.4): `exec.run` sees the limit of open files it sets.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn exec_run_gets_the_tool_limits_through_the_launcher() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("shout.py"), SHOUT).unwrap();
    let state = tempfile::tempdir().unwrap();
    let settings = Settings::from_json(
        &json!({
            "state_dir": state.path(),
            "tools": {"exec": [{"argv": ["sh", "-c", "ulimit -n"]}], "limits": {"open_files": 48}}
        })
        .to_string(),
    )
    .unwrap();
    let host = Host::with(
        RuntimeOptions::new(settings).with_worker_launcher(env!("CARGO_BIN_EXE_reins-runtime")),
    );
    host.hello(json!({"controllers": [{"name": "ctl"}]})).await;
    let config = json!({
        "version": 1,
        "controller": {"kind": "host", "name": "ctl"},
        "tools": ["exec.run"],
        "grants": ["fs.read", "fs.write", "exec"],
        "policy": {"default": "allow"},
    });
    let workspace = json!({
        "kind": "disposable",
        "root": root.path().to_str().unwrap(),
        "grants": ["fs.read", "fs.write", "exec"],
    });
    host.ok(
        "start",
        start_params("r1", json!({}), config, Some(workspace)),
    )
    .await;
    let decide = host.next_request().await;
    host.decide(
        &decide,
        json!({}),
        json!({"type": "tool", "name": "exec.run", "args": {"argv": ["sh", "-c", "ulimit -n"]}}),
    )
    .await;
    let decide = host.next_request().await;
    assert_eq!(decide["event"]["value"]["exit_code"], 0, "{decide}");
    assert_eq!(decide["event"]["value"]["stdout"], "48\n", "{decide}");
    host.decide(&decide, json!({}), json!({"type": "finish"}))
        .await;
    let result = host.settle("r1").await;
    assert_eq!(result["status"], "completed", "{result}");
    host.close().await;
    host.assert_clean();
}
