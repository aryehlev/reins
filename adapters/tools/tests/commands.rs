//! What the executor promises on every platform, Windows and macOS included, with a launcher and
//! without one. The commands are this binary itself ([`program`]), so nothing here needs a shell or
//! an interpreter; `tests/exec.rs` and `tests/launch.rs` have the details that only Unix has. It
//! plays `git` too, for a workspace whose copy is given up while git runs.
//!
//! Whether a process ended is seen from the outside without asking the system about it: each
//! process of a command holds a connection to the test, which closes when the process ends.

mod launcher;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{ExitCode, Stdio};
use std::sync::Arc;
use std::time::Duration;

use reins_core::call::CancelToken;
use reins_core::workspace::{OpenWorkspace, Workspace};
use reins_protocol::common::{EffectClass, WorkspaceKind};
use reins_protocol::ident::{RunId, WorkspaceId};
use reins_tools::{Command, DirWorkspaces, ExecConfig, ExecError, Executor};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use launcher::{block_on, eventually, launcher as this_binary, Test};

/// The first argument that makes this binary play a command, or the host of one.
const PROGRAM: &str = "--test-program";

/// What the two processes of a tree say when they connect.
const COMMAND: u8 = b'c';
const CHILD: u8 = b'd';

/// How long a process may take to end or to start before a test gives up on it.
const PATIENCE: Duration = Duration::from_secs(30);

/// The variable that makes this binary play `git`: the port of the test.
const GIT: &str = "REINS_TEST_GIT";

/// What `git clone` says when it connects.
const CLONE: u8 = b'g';

fn main() -> ExitCode {
    reins_tools::launch::dispatch();
    if let Ok(port) = std::env::var(GIT) {
        git(&port);
    }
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
        name: "the_whole_tree_ends_when_the_caller_gives_up",
        run: the_whole_tree_ends_when_the_caller_gives_up,
    },
    Test {
        name: "what_a_command_leaves_behind_ends_with_it",
        run: what_a_command_leaves_behind_ends_with_it,
    },
    Test {
        name: "the_whole_tree_ends_with_its_host",
        run: the_whole_tree_ends_with_its_host,
    },
    Test {
        name: "a_copy_given_up_is_over_when_its_git_command_is",
        run: a_copy_given_up_is_over_when_its_git_command_is,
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

/// `git` as a workspace copy uses it: `clone` waits until the test lets it go on, then writes one
/// more file into the directory of the copy and fails, so that the copy goes on without git data.
fn git(port: &str) -> ! {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|arg| arg == "clone") {
        let target = PathBuf::from(args.last().unwrap());
        std::fs::create_dir_all(&target).unwrap();
        hold(port, CLONE);
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("late.txt"), "late\n").unwrap();
    }
    std::process::exit(1)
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

/// A caller that goes away (its future is dropped) can neither cancel the command nor wait for its
/// end.
fn the_whole_tree_ends_when_the_caller_gives_up() {
    for launched in [true, false] {
        block_on(async {
            let (listener, port) = Tree::listen().await;
            let executor = executor(launched);
            let cancel = CancelToken::new();
            let tree = tokio::select! {
                output = executor.run(tree(port), &cancel) => panic!("{output:?}"),
                tree = Tree::started(&listener) => tree,
            };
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

/// An executor whose `git` is this binary ([`git`]), found in `dir`.
fn executor_with_git(launched: bool, dir: &Path, port: u16) -> Executor {
    let program = dir.join(format!("git{}", std::env::consts::EXE_SUFFIX));
    #[cfg(unix)]
    std::os::unix::fs::symlink(this_binary(), program).unwrap();
    #[cfg(not(unix))]
    std::fs::copy(this_binary(), program).unwrap();
    let mut parent = BTreeMap::from([("PATH".to_owned(), dir.to_str().unwrap().to_owned())]);
    if let Ok(value) = std::env::var("SystemRoot") {
        parent.insert("SystemRoot".to_owned(), value);
    }
    Executor::with_config(ExecConfig {
        launcher: launched.then(this_binary),
        env: BTreeMap::from([(GIT.to_owned(), port.to_string())]),
        parent_env: Some(parent),
        ..ExecConfig::default()
    })
    .unwrap()
}

/// The next `git clone`, waiting for the test.
async fn clone_started(listener: &TcpListener) -> TcpStream {
    let connection = tokio::time::timeout(PATIENCE, listener.accept()).await;
    let mut connection = connection.expect("no `git clone` started").unwrap().0;
    assert_eq!(connection.read_u8().await.unwrap(), CLONE);
    connection
}

/// A fork whose caller goes away while git copies the repository keeps the workspace until git
/// has ended: another fork of the same identifier waits for that, and neither finds what git
/// still wrote. When nobody forks it again, what was copied goes.
fn a_copy_given_up_is_over_when_its_git_command_is() {
    for launched in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let (root, bin) = (dir.path().join("repo"), dir.path().join("bin"));
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&bin).unwrap();
        std::fs::write(root.join("a.txt"), "one\n").unwrap();
        block_on(async {
            let (listener, port) = Tree::listen().await;
            let provider = DirWorkspaces::builder(dir.path().join("state"))
                .executor(Arc::new(executor_with_git(launched, &bin, port)))
                .build()
                .unwrap();
            let grants = vec![EffectClass::FsRead, EffectClass::FsWrite];
            let request = OpenWorkspace::new(
                RunId::new("run_1").unwrap(),
                WorkspaceId::new("ws_1").unwrap(),
                DirWorkspaces::spec(WorkspaceKind::Disposable, &root, grants),
            );
            let first = provider.open_dir(request).await.unwrap();
            // From here on a copy of it copies a repository.
            std::fs::create_dir(first.path().join(".git")).unwrap();
            let fork = |id: &str| {
                let (first, id) = (first.clone(), WorkspaceId::new(id).unwrap());
                tokio::spawn(async move { first.fork(id).await })
            };

            let given_up = fork("ws_2");
            let mut clone = clone_started(&listener).await;
            given_up.abort();
            assert!(given_up.await.is_err_and(|error| error.is_cancelled()));
            let again = fork("ws_2");
            let early = tokio::time::timeout(Duration::from_millis(200), listener.accept());
            assert!(
                early.await.is_err(),
                "two copies of one workspace at once (launched: {launched})"
            );
            clone.write_all(b".").await.unwrap();
            let mut clone = clone_started(&listener).await;
            clone.write_all(b".").await.unwrap();
            let forked = again.await.unwrap().unwrap();
            assert_eq!(
                forked.revision().await.unwrap(),
                first.revision().await.unwrap()
            );

            let given_up = fork("ws_3");
            let mut clone = clone_started(&listener).await;
            given_up.abort();
            assert!(given_up.await.is_err_and(|error| error.is_cancelled()));
            clone.write_all(b".").await.unwrap();
            let left = first.path().parent().unwrap().with_file_name("ws_3");
            let gone = tokio::task::spawn_blocking(move || eventually(PATIENCE, || !left.exists()));
            assert!(gone.await.unwrap(), "the copy stayed");
        });
    }
}
