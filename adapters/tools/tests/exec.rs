//! The executor: environment scrubbing, timeouts, process-group kill, caps, cancellation and
//! isolation levels.

#![cfg(unix)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use reins_core::call::CancelToken;
use reins_protocol::common::IsolationLevel;
use reins_protocol::ErrorCode;
use reins_tools::{Command, ExecConfig, ExecError, Executor};

fn argv(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|part| (*part).to_owned()).collect()
}

fn sh(script: &str, cwd: &Path) -> Command {
    Command::new(argv(&["sh", "-c", script]), cwd)
}

fn path_env() -> String {
    std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".to_owned())
}

/// Whether process `pid` is gone (or a zombie nobody reaped yet: it no longer runs).
fn dead(pid: &str) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Err(_) => true,
        Ok(stat) => stat
            .rsplit_once(')')
            .is_some_and(|(_, rest)| rest.trim_start().starts_with(['Z', 'X'])),
    }
}

async fn eventually_dead(pid: &str) -> bool {
    for _ in 0..50 {
        if dead(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

#[tokio::test]
async fn runs_argv_and_reports_how_it_ended() {
    let dir = tempfile::tempdir().unwrap();
    let executor = Executor::new();
    let output = executor
        .run(
            sh("echo out; echo err >&2; pwd; exit 3", dir.path()),
            &CancelToken::new(),
        )
        .await
        .unwrap();
    let cwd = std::fs::canonicalize(dir.path()).unwrap();
    assert_eq!(output.code, Some(3));
    assert!(!output.success());
    assert!(!output.timed_out);
    assert_eq!(output.stdout.text(), format!("out\n{}\n", cwd.display()));
    assert_eq!(output.stderr.text(), "err\n");
    assert_eq!(output.status_json()["exit_code"], 3);

    // Arguments are never interpreted by a shell.
    let output = executor
        .run(
            Command::new(argv(&["echo", "$HOME", "a b", ";", "rm -rf /"]), dir.path()),
            &CancelToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(output.stdout.text(), "$HOME a b ; rm -rf /\n");

    // No standard input: `cat` sees end of file at once.
    let output = executor
        .run(
            Command::new(argv(&["cat"]), dir.path()).timeout(Duration::from_secs(10)),
            &CancelToken::new(),
        )
        .await
        .unwrap();
    assert!(output.success());
    assert_eq!(output.stdout.total, 0);
}

#[tokio::test]
async fn malformed_commands_and_missing_programs() {
    let dir = tempfile::tempdir().unwrap();
    let executor = Executor::new();
    let cancel = CancelToken::new();
    let missing = executor
        .run(
            Command::new(argv(&["reins-no-such-program"]), dir.path()),
            &cancel,
        )
        .await
        .unwrap_err();
    assert_eq!(
        missing,
        ExecError::NotFound("reins-no-such-program".to_owned())
    );
    let error = missing.into_error();
    assert_eq!(error.code, ErrorCode::ToolFailed);
    assert_eq!(error.data.unwrap()["program"], "reins-no-such-program");

    assert!(matches!(
        executor
            .run(Command::new(Vec::new(), dir.path()), &cancel)
            .await,
        Err(ExecError::Invalid(_))
    ));
    assert!(matches!(
        executor
            .run(Command::new(argv(&["true"]), "relative/dir"), &cancel)
            .await,
        Err(ExecError::Invalid(_))
    ));
    assert!(matches!(
        executor
            .run(sh("true", dir.path()).env("GITHUB_TOKEN", "x"), &cancel)
            .await,
        Err(ExecError::Invalid(_))
    ));
}

#[tokio::test]
async fn the_environment_is_scrubbed() {
    let dir = tempfile::tempdir().unwrap();
    let parent: BTreeMap<String, String> = [
        ("PATH", path_env().as_str()),
        ("HOME", "/home/someone"),
        ("GITHUB_TOKEN", "ghp_not_a_real_token"),
        ("AWS_SECRET_ACCESS_KEY", "not-a-real-secret"),
        ("ANTHROPIC_API_KEY", "not-a-real-key"),
        ("MY_SETTING", "visible-only-if-inherited"),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_owned(), value.to_owned()))
    .collect();
    let executor = Executor::with_config(ExecConfig {
        env: [("CI".to_owned(), "true".to_owned())].into_iter().collect(),
        parent_env: Some(parent.clone()),
        ..ExecConfig::default()
    })
    .unwrap();
    let output = executor
        .run(
            Command::new(argv(&["env"]), dir.path()).env("EXTRA", "1"),
            &CancelToken::new(),
        )
        .await
        .unwrap();
    let mut seen: Vec<String> = output
        .stdout
        .text()
        .lines()
        .filter_map(|line| line.split_once('=').map(|(name, _)| name.to_owned()))
        .collect();
    seen.sort();
    seen.retain(|name| name != "PWD" && name != "SHLVL" && name != "_");
    assert_eq!(seen, vec!["CI", "EXTRA", "HOME", "PATH"]);
    assert!(!output.stdout.text().contains("not-a-real"));

    // Inheriting more is explicit, and credentials cannot be inherited at all.
    let more = Executor::with_config(ExecConfig {
        inherit: vec!["PATH".to_owned(), "MY_SETTING".to_owned()],
        parent_env: Some(parent),
        ..ExecConfig::default()
    })
    .unwrap();
    let output = more
        .run(
            Command::new(argv(&["env"]), dir.path()),
            &CancelToken::new(),
        )
        .await
        .unwrap();
    assert!(output
        .stdout
        .text()
        .contains("MY_SETTING=visible-only-if-inherited"));
    assert!(!output.stdout.text().contains("HOME="));
    for refused in [
        "GITHUB_TOKEN",
        "AWS_SECRET_ACCESS_KEY",
        "NPM_AUTH",
        "SSH_AUTH_SOCK",
    ] {
        let error = Executor::with_config(ExecConfig {
            inherit: vec![refused.to_owned()],
            ..ExecConfig::default()
        })
        .unwrap_err();
        assert_eq!(error.code, ErrorCode::ValidationFailed, "{refused}");
    }
}

#[tokio::test]
async fn timeouts_kill_the_whole_process_group() {
    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("pid");
    let script = format!(
        "sleep 30 & echo $! > {}; echo started; sleep 30",
        pidfile.display()
    );
    let output = Executor::new()
        .run(
            sh(&script, dir.path()).timeout(Duration::from_millis(500)),
            &CancelToken::new(),
        )
        .await
        .unwrap();
    assert!(output.timed_out);
    assert!(!output.success());
    assert_eq!(output.code, None);
    assert_eq!(output.signal, Some(9));
    assert_eq!(output.stdout.text(), "started\n");
    assert!(
        output.duration < Duration::from_secs(10),
        "{:?}",
        output.duration
    );
    let grandchild = std::fs::read_to_string(&pidfile).unwrap();
    assert!(
        eventually_dead(grandchild.trim()).await,
        "the background sleep survived"
    );
}

#[tokio::test]
async fn background_children_die_with_the_command() {
    let dir = tempfile::tempdir().unwrap();
    // The background child keeps stdout open; without the group kill the call would wait for
    // it.
    let output = Executor::new()
        .run(
            sh("sleep 30 & echo $!", dir.path()).timeout(Duration::from_secs(20)),
            &CancelToken::new(),
        )
        .await
        .unwrap();
    assert!(output.success());
    assert!(
        output.duration < Duration::from_secs(10),
        "{:?}",
        output.duration
    );
    let grandchild = output.stdout.text();
    assert!(
        eventually_dead(grandchild.trim()).await,
        "the background sleep survived"
    );
}

#[tokio::test]
async fn output_is_capped_with_a_marker() {
    let dir = tempfile::tempdir().unwrap();
    let executor = Executor::with_config(ExecConfig {
        max_output_bytes: 1000,
        ..ExecConfig::default()
    })
    .unwrap();
    let output = executor
        .run(
            sh(
                "i=0; while [ $i -lt 2000 ]; do echo \"line $i\"; i=$((i+1)); done; echo done >&2",
                dir.path(),
            ),
            &CancelToken::new(),
        )
        .await
        .unwrap();
    assert!(output.success());
    assert!(output.stdout.truncated());
    assert_eq!(output.stdout.head.len(), 500);
    assert_eq!(output.stdout.tail.len(), 500);
    let total: usize = (0..2000).map(|i| format!("line {i}\n").len()).sum();
    assert_eq!(output.stdout.total, total as u64);
    let text = output.stdout.text();
    assert!(text.starts_with("line 0\nline 1\n"));
    assert!(text.ends_with("line 1998\nline 1999\n"));
    assert!(text.contains(&format!("[... {} bytes truncated ...]", total - 1000)));
    assert!(!output.stderr.truncated());
    assert_eq!(output.stderr.text(), "done\n");
    assert!(output.stdout.tail_text(30).ends_with("line 1999\n"));
}

#[tokio::test]
async fn cancellation_kills_the_command() {
    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("pid");
    let cancel = CancelToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        trigger.cancel();
    });
    let started = std::time::Instant::now();
    let script = format!("sleep 30 & echo $! > {}; sleep 30", pidfile.display());
    let result = Executor::new()
        .run(
            sh(&script, dir.path()).timeout(Duration::from_secs(60)),
            &cancel,
        )
        .await;
    assert_eq!(result.unwrap_err(), ExecError::Cancelled);
    assert!(started.elapsed() < Duration::from_secs(10));
    let grandchild = std::fs::read_to_string(&pidfile).unwrap();
    assert!(eventually_dead(grandchild.trim()).await);
    // An already cancelled token runs nothing.
    let marker = dir.path().join("ran");
    let result = Executor::new()
        .run(
            sh(&format!("touch {}", marker.display()), dir.path()),
            &cancel,
        )
        .await;
    assert_eq!(result.unwrap_err(), ExecError::Cancelled);
    assert!(!marker.exists());
}

/// Without a launcher there is no sandbox (it needs the launcher's `--sandbox-exec`): a
/// command that requires it fails with `isolation_unavailable` (`reason` `machine`) and nothing
/// runs; the other levels still run. The sandbox itself is tested in `tests/sandbox.rs`, whose
/// binary is its own launcher.
#[tokio::test]
async fn without_a_launcher_the_sandbox_is_unavailable() {
    let dir = tempfile::tempdir().unwrap();
    let executor = Executor::new();
    assert!(!executor.sandbox_available().await);
    assert!(executor
        .sandbox_problem()
        .await
        .unwrap()
        .contains(if cfg!(target_os = "linux") {
            "launcher"
        } else {
            "Linux"
        }));
    assert_eq!(
        executor.available().await,
        vec![IsolationLevel::None, IsolationLevel::Process]
    );
    assert_eq!(
        executor.contained(),
        Some(vec![IsolationLevel::None, IsolationLevel::Process])
    );
    let marker = dir.path().join("ran");
    let error = executor
        .run(
            sh(&format!("touch {}", marker.display()), dir.path())
                .isolation(IsolationLevel::Sandbox),
            &CancelToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(
        error,
        ExecError::IsolationUnavailable(IsolationLevel::Sandbox)
    );
    let object = error.clone().into_error();
    assert_eq!(object.code, ErrorCode::IsolationUnavailable);
    let data = object.data.unwrap();
    assert_eq!(data["isolation"], "sandbox");
    assert_eq!(data["reason"], "machine");
    let data = error.into_tool_error("exec.run").data.unwrap();
    assert_eq!(data["tool"], "exec.run");
    assert_eq!(data["reason"], "machine");
    assert!(!marker.exists());
    // The other levels still run.
    for level in [IsolationLevel::None, IsolationLevel::Process] {
        let output = executor
            .run(
                sh("echo ok", dir.path()).isolation(level),
                &CancelToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(output.stdout.text(), "ok\n");
    }
    // A writable directory must be absolute.
    let error = executor
        .run(
            sh("true", dir.path()).writable(vec![PathBuf::from("relative")]),
            &CancelToken::new(),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, ExecError::Invalid(_)), "{error:?}");
}

/// A child that starts a new session leaves the command's process group, so the group kill
/// does not reach it. Without a launcher (and on macOS, which has no subreaper) that is a
/// documented limit. On Linux with a launcher such children die: the launcher is a child
/// subreaper (`tests/launch.rs`, `children_in_a_new_session_die_*`); in the sandbox they die
/// with the command's PID namespace (`tests/sandbox.rs`).
#[tokio::test]
async fn children_in_a_new_session_outlive_a_command_without_a_launcher() {
    let has_setsid = std::process::Command::new("setsid")
        .arg("true")
        .status()
        .is_ok_and(|status| status.success());
    if !has_setsid {
        eprintln!("setsid is not installed; skipping");
        return;
    }
    let executor = Executor::new();
    let process = tempfile::tempdir().unwrap();
    let output = executor
        .run(
            // The pause lets the child leave the group before the command ends.
            sh(
                "setsid sh -c 'sleep 1; touch survived' >/dev/null 2>&1 & sleep 0.3",
                process.path(),
            )
            .timeout(Duration::from_secs(20)),
            &CancelToken::new(),
        )
        .await
        .unwrap();
    assert!(output.success());
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert!(
        process.path().join("survived").exists(),
        "the documented limit of the process level changed"
    );
}
