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

#[tokio::test]
async fn an_unavailable_sandbox_runs_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let executor = Executor::with_config(ExecConfig {
        unshare: PathBuf::from("/nonexistent/reins/unshare"),
        ..ExecConfig::default()
    })
    .unwrap();
    assert!(!executor.sandbox_available().await);
    assert_eq!(
        executor.available().await,
        vec![IsolationLevel::None, IsolationLevel::Process]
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
    let error = error.into_error();
    assert_eq!(error.code, ErrorCode::IsolationUnavailable);
    assert_eq!(error.data.unwrap()["isolation"], "sandbox");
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

    // A program that exists but cannot create namespaces counts as unavailable too.
    let fake = dir.path().join("fake-unshare");
    std::fs::write(&fake, "#!/bin/sh\nexit 1\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let failing = Executor::with_config(ExecConfig {
        unshare: fake,
        ..ExecConfig::default()
    })
    .unwrap();
    assert!(!failing.sandbox_available().await);
}

/// Connect to a listener of this process from a command: succeeds outside the sandbox, fails
/// inside (new network namespace).
fn connect_command(port: u16, cwd: &Path) -> Option<Command> {
    let has = |program: &str| {
        std::process::Command::new(program)
            .arg("--version")
            .output()
            .is_ok_and(|output| output.status.success())
    };
    if has("python3") {
        let script = format!(
            "import socket,sys\ntry:\n    socket.create_connection(('127.0.0.1', {port}), timeout=3)\nexcept OSError as error:\n    print('refused', error)\n    sys.exit(7)\nprint('connected')\n"
        );
        return Some(Command::new(argv(&["python3", "-c", &script]), cwd));
    }
    if has("bash") {
        return Some(Command::new(
            argv(&[
                "bash",
                "-c",
                &format!("exec 3<>/dev/tcp/127.0.0.1/{port} && echo connected || exit 7"),
            ]),
            cwd,
        ));
    }
    None
}

#[tokio::test]
async fn the_sandbox_has_no_network_when_this_machine_supports_it() {
    let dir = tempfile::tempdir().unwrap();
    let executor = Executor::new();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let Some(connect) = connect_command(port, dir.path()) else {
        eprintln!("neither python3 nor bash is installed; skipping the network check");
        return;
    };
    let outside = executor
        .run(
            connect.clone().timeout(Duration::from_secs(20)),
            &CancelToken::new(),
        )
        .await
        .unwrap();
    assert!(outside.success(), "{}", outside.stdout.text());
    assert_eq!(outside.stdout.text(), "connected\n");

    let sandboxed = executor
        .run(
            connect
                .timeout(Duration::from_secs(20))
                .isolation(IsolationLevel::Sandbox),
            &CancelToken::new(),
        )
        .await;
    if executor.sandbox_available().await {
        assert!(executor
            .available()
            .await
            .contains(&IsolationLevel::Sandbox));
        let output = sandboxed.unwrap();
        assert_eq!(
            output.code,
            Some(7),
            "{} {}",
            output.stdout.text(),
            output.stderr.text()
        );
        // The sandbox still has the working directory and the scrubbed environment.
        let output = executor
            .run(
                sh("pwd; echo $HOME > here.txt", dir.path()).isolation(IsolationLevel::Sandbox),
                &CancelToken::new(),
            )
            .await
            .unwrap();
        assert!(output.success(), "{}", output.stderr.text());
        assert_eq!(
            output.stdout.text().trim(),
            std::fs::canonicalize(dir.path()).unwrap().to_string_lossy()
        );
        assert!(dir.path().join("here.txt").exists());
    } else {
        eprintln!("unshare does not work here; checking the refusal instead");
        assert_eq!(
            sandboxed.unwrap_err(),
            ExecError::IsolationUnavailable(IsolationLevel::Sandbox)
        );
    }
}

/// Review finding: a child that starts a new session leaves the command's process group, so
/// the group kill does not reach it. At the `process` level that is a documented limit; at
/// the `sandbox` level the command is PID 1 of its own PID namespace and such children die
/// with it.
#[tokio::test]
async fn children_in_a_new_session_outlive_process_but_not_sandbox() {
    let has_setsid = std::process::Command::new("setsid")
        .arg("true")
        .status()
        .is_ok_and(|status| status.success());
    if !has_setsid {
        eprintln!("setsid is not installed; skipping");
        return;
    }
    let executor = Executor::new();
    let run = |dir: &Path, isolation: IsolationLevel| {
        // The pause lets the child leave the group before the command ends.
        sh(
            "setsid sh -c 'sleep 1; touch survived' >/dev/null 2>&1 & sleep 0.3",
            dir,
        )
        .timeout(Duration::from_secs(20))
        .isolation(isolation)
    };
    let process = tempfile::tempdir().unwrap();
    let output = executor
        .run(
            run(process.path(), IsolationLevel::Process),
            &CancelToken::new(),
        )
        .await
        .unwrap();
    assert!(output.success());
    let sandbox = tempfile::tempdir().unwrap();
    let sandboxed = executor
        .run(
            run(sandbox.path(), IsolationLevel::Sandbox),
            &CancelToken::new(),
        )
        .await;
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert!(
        process.path().join("survived").exists(),
        "the documented limit of the process level changed"
    );
    if executor.sandbox_available().await {
        assert!(sandboxed.unwrap().success());
        assert!(!sandbox.path().join("survived").exists());
    } else {
        eprintln!("unshare does not work here; the sandbox half is not checked");
    }
}
