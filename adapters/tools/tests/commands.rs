//! What the executor promises on every platform, Windows and macOS included, with a launcher and
//! without one. The commands are this binary itself ([`program`]), so nothing here needs a shell or
//! an interpreter; `tests/exec.rs` and `tests/launch.rs` have the details that only Unix has.
//!
//! Whether a process ended is seen from the outside without asking the system about it: each
//! process of a command holds a connection to the test, which closes when the process ends.

mod launcher;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::process::{ExitCode, Stdio};
use std::time::Duration;

use reins_core::call::CancelToken;
use reins_tools::{Command, ExecConfig, ExecError, Executor};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use launcher::{block_on, launcher as this_binary, Test};

/// The first argument that makes this binary play a command, or the host of one.
const PROGRAM: &str = "--test-program";

/// What the two processes of a tree say when they connect.
const COMMAND: u8 = b'c';
const CHILD: u8 = b'd';

/// How long a process may take to end or to start before a test gives up on it.
const PATIENCE: Duration = Duration::from_secs(30);

fn main() -> ExitCode {
    reins_tools::launch::dispatch();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some(PROGRAM) {
        program(&args[1..]);
    }
    launcher::run(TESTS)
}

const TESTS: &[Test] = &[
    Test {
        name: "a_command_gets_its_arguments_directory_and_environment",
        run: a_command_gets_its_arguments_directory_and_environment,
    },
    Test {
        name: "a_missing_program_is_not_found",
        run: a_missing_program_is_not_found,
    },
    Test {
        name: "the_whole_tree_ends_at_the_deadline",
        run: the_whole_tree_ends_at_the_deadline,
    },
    Test {
        name: "the_whole_tree_ends_on_cancellation",
        run: the_whole_tree_ends_on_cancellation,
    },
    Test {
        name: "what_a_command_leaves_behind_ends_with_it",
        run: what_a_command_leaves_behind_ends_with_it,
    },
    Test {
        name: "the_whole_tree_ends_with_its_host",
        run: the_whole_tree_ends_with_its_host,
    },
];

/// What this binary does as a command.
fn program(args: &[String]) -> ! {
    match args.first().map(String::as_str) {
        // Says what it was given and exits with 3.
        Some("report") => {
            let mut input = String::new();
            std::io::stdin().read_to_string(&mut input).unwrap();
            let env: Vec<String> = std::env::vars_os()
                .map(|(name, _)| name.to_string_lossy().into_owned())
                .collect();
            let report = serde_json::json!({
                "args": args[1..],
                "cwd": std::env::current_dir().unwrap(),
                "env": env,
                "input": input,
            });
            print!("{report}");
            eprint!("on standard error");
            std::process::exit(3)
        }
        // Starts a child that keeps its standard output, says so, and ends when it is told to.
        Some("tree") => {
            // A job object made after the command started does not hold what it started before that
            // (Windows without a launcher), so the child waits until it certainly exists.
            std::thread::sleep(Duration::from_millis(500));
            let child = std::process::Command::new(this_binary())
                .args([PROGRAM, "hold", &args[1]])
                .stdin(Stdio::null())
                .spawn()
                .unwrap();
            hold(&args[1], COMMAND);
            // Never waited for: it outlives this process.
            drop(child);
            std::process::exit(0)
        }
        Some("hold") => {
            hold(&args[1], CHILD);
            std::process::exit(0)
        }
        // Runs the tree as the host of an executor, until the test kills it.
        Some("host") => {
            #[cfg(windows)]
            reins_sys::job::contain_current_process().unwrap();
            let command = tree(args[1].parse().unwrap());
            let _ = block_on(executor(true).run(command, &CancelToken::new()));
            std::process::exit(0)
        }
        other => panic!("unknown program {other:?}"),
    }
}

/// Connect to the test, say which process this is, and wait until the test sends something or is
/// gone.
fn hold(port: &str, who: u8) {
    let port: u16 = port.parse().unwrap();
    let mut test = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    test.write_all(&[who]).unwrap();
    let _ = test.read(&mut [0]);
}

fn command(args: &[&str]) -> Command {
    let mut argv = vec![
        this_binary().to_str().unwrap().to_owned(),
        PROGRAM.to_owned(),
    ];
    argv.extend(args.iter().map(|arg| (*arg).to_owned()));
    Command::new(argv, std::env::temp_dir()).timeout(Duration::from_secs(600))
}

fn tree(port: u16) -> Command {
    command(&["tree", &port.to_string()])
}

fn executor(launched: bool) -> Executor {
    Executor::with_config(ExecConfig {
        launcher: launched.then(this_binary),
        ..ExecConfig::default()
    })
    .unwrap()
}

/// The connections of the two processes of a tree.
struct Tree {
    command: TcpStream,
    child: TcpStream,
}

impl Tree {
    async fn listen() -> (TcpListener, u16) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        (listener, port)
    }

    /// Both processes run and have said so.
    async fn started(listener: &TcpListener) -> Tree {
        let (mut command, mut child) = (None, None);
        while command.is_none() || child.is_none() {
            let mut connection = tokio::time::timeout(PATIENCE, listener.accept())
                .await
                .expect("a process of the command did not start")
                .unwrap()
                .0;
            match connection.read_u8().await.unwrap() {
                COMMAND => command = Some(connection),
                CHILD => child = Some(connection),
                other => panic!("an unknown process: {other}"),
            }
        }
        Tree {
            command: command.unwrap(),
            child: child.unwrap(),
        }
    }

    async fn ended(self) {
        for (who, mut connection) in [("the command", self.command), ("its child", self.child)] {
            // The end of the stream, or a reset: either way the process is gone.
            let gone = tokio::time::timeout(PATIENCE, connection.read(&mut [0])).await;
            assert!(gone.is_ok(), "{who} still runs");
        }
    }
}

fn a_command_gets_its_arguments_directory_and_environment() {
    let dir = tempfile::tempdir().unwrap();
    let args = [
        "report",
        "a b",
        "",
        "\"quoted\"",
        "back\\slash\\",
        "with space\\",
        "\\\"",
        "$HOME",
        "%PATH%",
        "&& exit",
        "*",
        "é🦀",
    ];
    let mut parent: BTreeMap<String, String> = [
        ("HOME", "/home/someone"),
        ("GITHUB_TOKEN", "ghp_not_a_real_token"),
        ("ANTHROPIC_API_KEY", "not-a-real-key"),
        ("MY_SETTING", "visible only if inherited"),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_owned(), value.to_owned()))
    .collect();
    for name in ["PATH", "SystemRoot"] {
        if let Ok(value) = std::env::var(name) {
            parent.insert(name.to_owned(), value);
        }
    }
    for launched in [true, false] {
        let executor = Executor::with_config(ExecConfig {
            launcher: launched.then(this_binary),
            env: [("CI".to_owned(), "true".to_owned())].into_iter().collect(),
            parent_env: Some(parent.clone()),
            ..ExecConfig::default()
        })
        .unwrap();
        let mut command = command(&args).env("EXTRA", "1");
        command.cwd = std::fs::canonicalize(dir.path()).unwrap();
        let output = block_on(executor.run(command, &CancelToken::new())).unwrap();
        assert_eq!(output.code, Some(3), "{output:?}");
        assert!(!output.success() && !output.timed_out);
        assert_eq!(output.stderr.text(), "on standard error");
        let report: serde_json::Value = serde_json::from_str(&output.stdout.text()).unwrap();
        assert_eq!(report["args"], serde_json::json!(args[1..]));
        assert_eq!(report["input"], "");
        let cwd = std::fs::canonicalize(report["cwd"].as_str().unwrap()).unwrap();
        assert_eq!(cwd, std::fs::canonicalize(dir.path()).unwrap());
        // Nothing but the baseline and what was asked for; names have no case on Windows.
        let seen: BTreeSet<String> = report["env"]
            .as_array()
            .unwrap()
            .iter()
            .map(|name| name.as_str().unwrap().to_uppercase())
            .collect();
        let mut expected: BTreeSet<String> = ["CI", "EXTRA", "HOME", "PATH"]
            .map(str::to_owned)
            .into_iter()
            .collect();
        if cfg!(windows) {
            expected.insert("SYSTEMROOT".to_owned());
        }
        assert_eq!(seen, expected, "launched: {launched}");
    }
}

fn a_missing_program_is_not_found() {
    for launched in [true, false] {
        let command = Command::new(
            vec!["reins-no-such-program".to_owned()],
            std::env::temp_dir(),
        );
        assert_eq!(
            block_on(executor(launched).run(command, &CancelToken::new())).unwrap_err(),
            ExecError::NotFound("reins-no-such-program".to_owned())
        );
    }
}

fn the_whole_tree_ends_at_the_deadline() {
    async fn deadline(launched: bool) {
        let (listener, port) = Tree::listen().await;
        let executor = executor(launched);
        let cancel = CancelToken::new();
        let command = tree(port).timeout(Duration::from_secs(5));
        let (output, tree) = tokio::join!(executor.run(command, &cancel), Tree::started(&listener));
        let output = output.unwrap();
        assert!(output.timed_out && !output.success(), "{output:?}");
        assert_eq!(output.code, None);
        assert!(output.duration < PATIENCE, "{:?}", output.duration);
        tree.ended().await;
    }
    block_on(async { tokio::join!(deadline(true), deadline(false)) });
}

fn the_whole_tree_ends_on_cancellation() {
    for launched in [true, false] {
        block_on(async {
            let (listener, port) = Tree::listen().await;
            let executor = executor(launched);
            let cancel = CancelToken::new();
            let (result, tree) = tokio::join!(executor.run(tree(port), &cancel), async {
                let tree = Tree::started(&listener).await;
                cancel.cancel();
                tree
            });
            assert_eq!(result.unwrap_err(), ExecError::Cancelled);
            tree.ended().await;
        });
    }
}

/// The command exits by itself; the child it leaves behind holds its standard output, which
/// must not hold the call either.
fn what_a_command_leaves_behind_ends_with_it() {
    for launched in [true, false] {
        block_on(async {
            let (listener, port) = Tree::listen().await;
            let executor = executor(launched);
            let cancel = CancelToken::new();
            let (output, tree) = tokio::join!(executor.run(tree(port), &cancel), async {
                let mut tree = Tree::started(&listener).await;
                tree.command.write_all(b".").await.unwrap();
                tree
            });
            assert!(output.as_ref().unwrap().success(), "{output:?}");
            tree.ended().await;
        });
    }
}

fn the_whole_tree_ends_with_its_host() {
    block_on(async {
        let (listener, port) = Tree::listen().await;
        let mut host = tokio::process::Command::new(this_binary())
            .args([PROGRAM, "host", &port.to_string()])
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let tree = Tree::started(&listener).await;
        host.kill().await.unwrap();
        tree.ended().await;
    });
}
