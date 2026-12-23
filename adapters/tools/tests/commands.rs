//! What the executor promises on every platform, Windows and macOS included, with a launcher and
//! without one. The commands are this binary itself ([`program`]), so nothing here needs a shell or
//! an interpreter; `tests/exec.rs` and `tests/launch.rs` have the details that only Unix has. It
//! plays `git` too, for a workspace whose copy is given up while git runs.
//!
//! Whether a process ended is seen from the outside without asking the system about it: each
//! process of a command holds a connection to the test, which closes when the process ends.

mod launcher;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{ExitCode, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use reins_core::call::CancelToken;
use reins_core::workspace::{OpenWorkspace, Workspace};
use reins_protocol::common::{EffectClass, WorkspaceKind};
use reins_protocol::ident::{RunId, WorkspaceId};
use reins_tools::{Command, DirWorkspaces, ExecConfig, ExecError, Executor};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

use launcher::{block_on, eventually, launcher as this_binary, Test};

/// The first argument that makes this binary play a command, or the host of one.
const PROGRAM: &str = "--test-program";

/// What the two processes of a tree say when they connect.
const COMMAND: u8 = b'c';
const CHILD: u8 = b'd';

/// What a [`server`] says when it ends because its input did, or because of `SIGTERM`.
const INPUT: u8 = b'i';
#[cfg(unix)]
const SIGNAL: u8 = b's';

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
        name: "a_started_program_is_spoken_to_over_its_standard_streams",
        run: a_started_program_is_spoken_to_over_its_standard_streams,
    },
    Test {
        name: "a_program_that_run_refuses_is_not_started_either",
        run: a_program_that_run_refuses_is_not_started_either,
    },
    Test {
        name: "what_a_started_program_leaves_behind_ends_with_it",
        run: what_a_started_program_leaves_behind_ends_with_it,
    },
    Test {
        name: "a_stopped_program_ends_when_its_input_does",
        run: a_stopped_program_ends_when_its_input_does,
    },
    #[cfg(unix)]
    Test {
        name: "a_stopped_program_that_ignores_its_input_gets_a_signal",
        run: a_stopped_program_that_ignores_its_input_gets_a_signal,
    },
    Test {
        name: "a_stopped_program_that_ignores_everything_is_killed",
        run: a_stopped_program_that_ignores_everything_is_killed,
    },
    Test {
        name: "the_whole_tree_ends_when_a_started_program_is_dropped",
        run: the_whole_tree_ends_when_a_started_program_is_dropped,
    },
    Test {
        name: "a_copy_given_up_is_over_when_its_git_command_is",
        run: a_copy_given_up_is_over_when_its_git_command_is,
    },
    // Which file a program name leads to.
    Test {
        name: "a_program_is_looked_up_where_its_command_looks",
        run: a_program_is_looked_up_where_its_command_looks,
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
            start_child(&args[1]);
            hold(&args[1], COMMAND);
            std::process::exit(0)
        }
        Some("hold") => {
            hold(&args[1], CHILD);
            std::process::exit(0)
        }
        // Repeats each line it is given, and exits with 4 when there are no more.
        Some("echo") => {
            eprint!("on standard error");
            for line in std::io::stdin().lock().lines() {
                println!("echo {}", line.unwrap());
            }
            std::process::exit(4)
        }
        Some("server") => server(&args[1], args[2].as_bytes()),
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

/// A server with a child. It ends by what it heeds, the end of its input ([`INPUT`]) or `SIGTERM`
/// ([`SIGNAL`]), and says so to the test first, after a while: it is not to be killed before that.
/// The other one it ignores.
fn server(port: &str, heeds: &[u8]) -> ! {
    let (sender, heard) = std::sync::mpsc::channel();
    #[cfg(unix)]
    {
        let sender = sender.clone();
        let (ready, handled) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            block_on(async {
                use tokio::signal::unix::{signal, SignalKind};
                let mut signals = signal(SignalKind::terminate()).unwrap();
                ready.send(()).unwrap();
                while signals.recv().await.is_some() {
                    sender.send(SIGNAL).unwrap();
                }
            })
        });
        handled.recv().unwrap();
    }
    std::thread::spawn(move || {
        std::io::stdin().read_to_end(&mut Vec::new()).unwrap();
        sender.send(INPUT).unwrap();
    });
    start_child(port);
    let mut test = connect(port, COMMAND);
    if let Some(end) = heard.iter().find(|end| heeds.contains(end)) {
        std::thread::sleep(Duration::from_millis(300));
        test.write_all(&[end]).unwrap();
        drop(test);
        std::process::exit(0)
    }
    loop {
        std::thread::park();
    }
}

/// Start a child that holds a connection to the test. It is never waited for: it outlives this
/// process.
fn start_child(port: &str) {
    // A job object made after the command started does not hold what it started before that
    // (Windows without a launcher), so the child waits until it certainly exists.
    std::thread::sleep(Duration::from_millis(500));
    let child = std::process::Command::new(this_binary())
        .args([PROGRAM, "hold", port])
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    drop(child);
}

/// Connect to the test and say which process this is.
fn connect(port: &str, who: u8) -> std::net::TcpStream {
    let port: u16 = port.parse().unwrap();
    let mut test = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    test.write_all(&[who]).unwrap();
    test
}

/// Connect to the test, say which process this is, and wait until the test sends something or is
/// gone.
fn hold(port: &str, who: u8) {
    let _ = connect(port, who).read(&mut [0]);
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
        assert_eq!(self.last_words().await, b"");
    }

    /// Both processes have ended. What the command said before it did.
    async fn last_words(self) -> Vec<u8> {
        let mut words = Vec::new();
        for (who, mut connection) in [("its child", self.child), ("the command", self.command)] {
            // The end of the stream, or a reset: either way the process is gone.
            let gone = tokio::time::timeout(PATIENCE, connection.read_to_end(&mut words)).await;
            assert!(gone.is_ok(), "{who} still runs");
        }
        words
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
        let output = block_on(executor.run(command.clone(), &CancelToken::new())).unwrap();
        assert_eq!(output.code, Some(3), "{output:?}");
        assert!(!output.success() && !output.timed_out);
        assert_eq!(output.stderr.text(), "on standard error");
        let started = block_on(async {
            let mut process = executor.start(command).await.unwrap();
            let mut stdin = process.take_stdin().unwrap();
            stdin.write_all(b"over a pipe").await.unwrap();
            drop(stdin);
            let mut stdout = String::new();
            let mut pipe = process.take_stdout().unwrap();
            pipe.read_to_string(&mut stdout).await.unwrap();
            assert_eq!(process.exited().await.unwrap().code(), Some(3));
            stdout
        });
        for (stdout, input) in [(output.stdout.text(), ""), (started, "over a pipe")] {
            let report: serde_json::Value = serde_json::from_str(&stdout).unwrap();
            assert_eq!(report["args"], serde_json::json!(args[1..]));
            assert_eq!(report["input"], input);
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
            assert_eq!(seen, expected, "launched: {launched}, input: {input:?}");
        }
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

fn a_started_program_is_spoken_to_over_its_standard_streams() {
    for launched in [true, false] {
        block_on(async {
            let mut process = executor(launched).start(command(&["echo"])).await.unwrap();
            assert!(process.id().is_some());
            // It waits for its input, which waiting for its end does not close.
            let early = tokio::time::timeout(Duration::from_millis(100), process.exited()).await;
            assert!(early.is_err(), "{early:?}");
            let mut stdin = process.take_stdin().unwrap();
            let mut stdout = BufReader::new(process.take_stdout().unwrap()).lines();
            assert!(process.take_stdin().is_none() && process.take_stdout().is_none());
            for word in ["one", "two"] {
                stdin
                    .write_all(format!("{word}\n").as_bytes())
                    .await
                    .unwrap();
                let answer = tokio::time::timeout(PATIENCE, stdout.next_line()).await;
                assert_eq!(answer.unwrap().unwrap(), Some(format!("echo {word}")));
            }
            stdin.write_all(b"last").await.unwrap();
            drop(stdin);
            for _ in 0..2 {
                let status = tokio::time::timeout(PATIENCE, process.exited()).await;
                assert_eq!(status.unwrap().unwrap().code(), Some(4));
            }
            assert_eq!(process.id(), None);
            // What it wrote is still there when it is gone.
            assert_eq!(stdout.next_line().await.unwrap().unwrap(), "echo last");
            assert_eq!(stdout.next_line().await.unwrap(), None);
            let mut stderr = String::new();
            let mut pipe = process.take_stderr().unwrap();
            pipe.read_to_string(&mut stderr).await.unwrap();
            assert_eq!(stderr, "on standard error");
        });
    }
}

fn a_program_that_run_refuses_is_not_started_either() {
    let missing = Command::new(
        vec!["reins-no-such-program".to_owned()],
        std::env::temp_dir(),
    );
    let mut nowhere = command(&["echo"]);
    nowhere.cwd = std::env::temp_dir().join("reins-no-such-directory");
    let mut relative = command(&["echo"]);
    relative.cwd = PathBuf::from("src");
    let secret = command(&["echo"]).env("SERVER_API_KEY", "not-a-real-key");
    for launched in [true, false] {
        let executor = executor(launched);
        for (command, problem) in [
            (&missing, "reins-no-such-program"),
            (&nowhere, "reins-no-such-directory does not exist"),
            (&relative, "src does not exist"),
            (&secret, "SERVER_API_KEY looks like a credential"),
        ] {
            let error = block_on(executor.start(command.clone())).unwrap_err();
            let message = error.to_string();
            assert!(message.contains(problem), "{message}");
            assert!(!message.contains("not-a-real-key"), "{message}");
            assert_eq!(
                error,
                block_on(executor.run(command.clone(), &CancelToken::new())).unwrap_err()
            );
        }
        assert_eq!(
            block_on(executor.start(missing.clone())).unwrap_err(),
            ExecError::NotFound("reins-no-such-program".to_owned())
        );
    }
}

/// The program exits by itself: its end is seen, and the child it leaves behind ends while the
/// caller still holds the process.
fn what_a_started_program_leaves_behind_ends_with_it() {
    for launched in [true, false] {
        block_on(async {
            let (listener, port) = Tree::listen().await;
            let mut process = executor(launched).start(tree(port)).await.unwrap();
            let mut tree = Tree::started(&listener).await;
            tree.command.write_all(b".").await.unwrap();
            let status = tokio::time::timeout(PATIENCE, process.exited()).await;
            assert_eq!(status.unwrap().unwrap().code(), Some(0));
            tree.ended().await;
        });
    }
}

/// Stop a [`server`] that ends by what it `heeds`; what it said at the end.
async fn stopped(launched: bool, heeds: &str, grace: Duration) -> Vec<u8> {
    let (listener, port) = Tree::listen().await;
    let command = command(&["server", &port.to_string(), heeds]);
    let process = executor(launched).start(command).await.unwrap();
    let tree = Tree::started(&listener).await;
    process.stop(grace).await;
    tree.last_words().await
}

fn a_stopped_program_ends_when_its_input_does() {
    let started = Instant::now();
    let both = async { tokio::join!(stopped(true, "i", PATIENCE), stopped(false, "i", PATIENCE)) };
    assert_eq!(block_on(both), (vec![INPUT], vec![INPUT]));
    assert!(started.elapsed() < PATIENCE, "it was waited for in vain");
}

/// Revert check: when the launcher gets the signal too, it ends at once and the program is killed
/// before it can say anything.
#[cfg(unix)]
fn a_stopped_program_that_ignores_its_input_gets_a_signal() {
    let grace = Duration::from_secs(3);
    let both = async { tokio::join!(stopped(true, "s", grace), stopped(false, "s", grace)) };
    let (launched, direct) = block_on(both);
    assert_eq!(direct, [SIGNAL]);
    // Elsewhere the launcher cannot be left out.
    if cfg!(target_os = "linux") {
        assert_eq!(launched, [SIGNAL]);
    }
}

fn a_stopped_program_that_ignores_everything_is_killed() {
    let grace = Duration::from_millis(300);
    let both = async { tokio::join!(stopped(true, "", grace), stopped(false, "", grace)) };
    assert_eq!(block_on(both), (vec![], vec![]));
}

/// Also when it is dropped while it is being stopped.
fn the_whole_tree_ends_when_a_started_program_is_dropped() {
    for (launched, stopping) in [(true, false), (false, false), (true, true), (false, true)] {
        block_on(async {
            let (listener, port) = Tree::listen().await;
            let process = executor(launched).start(tree(port)).await.unwrap();
            let tree = Tree::started(&listener).await;
            if stopping {
                let stop = process.stop(PATIENCE);
                let given_up = tokio::time::timeout(Duration::from_millis(50), stop).await;
                assert!(given_up.is_err(), "it does not read its input");
            } else {
                drop(process);
            }
            tree.ended().await;
        });
    }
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

/// The `PATH` of the command counts, else the one of the configuration, else the one of the parent.
fn a_program_is_looked_up_where_its_command_looks() {
    let dir = tempfile::tempdir().unwrap();
    // This binary under another name in several directories.
    let places = ["command", "config", "parent", "bin"].map(|place| {
        let bin = dir.path().join(place);
        std::fs::create_dir(&bin).unwrap();
        let file = bin.join(format!("reins-tool{}", std::env::consts::EXE_SUFFIX));
        std::fs::copy(this_binary(), &file).unwrap();
        file
    });
    let [of_command, of_config, of_parent, of_dir] = &places;
    let path = |file: &Path| {
        let bin = file.parent().unwrap().to_str().unwrap().to_owned();
        BTreeMap::from([("PATH".to_owned(), bin)])
    };
    let executor = |launched: bool, env: BTreeMap<String, String>, parent: &Path| {
        let mut parent = path(parent);
        if let Ok(value) = std::env::var("SystemRoot") {
            parent.insert("SystemRoot".to_owned(), value);
        }
        Executor::with_config(ExecConfig {
            launcher: launched.then(this_binary),
            env,
            parent_env: Some(parent),
            ..ExecConfig::default()
        })
        .unwrap()
    };
    let command = |program: &str| {
        let argv = [program, PROGRAM, "report"].map(str::to_owned);
        Command::new(argv.to_vec(), dir.path())
    };
    for launched in [true, false] {
        let plain = executor(launched, BTreeMap::new(), of_parent);
        let configured = executor(launched, path(of_config), of_parent);
        let mut own = command("reins-tool");
        own.env = path(of_command);
        let found = |executor: &Executor, command: &Command| {
            let found = executor.find_program(command)?;
            // The file that was found is there to be started.
            let output = block_on(executor.run(command.clone(), &CancelToken::new())).unwrap();
            assert_eq!(output.code, Some(3), "{}", output.stderr.text());
            Ok(found.canonicalize().unwrap())
        };
        let file = |path: &Path| Ok::<_, ExecError>(path.canonicalize().unwrap());
        assert_eq!(found(&configured, &own), file(of_command));
        assert_eq!(found(&configured, &command("reins-tool")), file(of_config));
        assert_eq!(found(&plain, &own), file(of_command));
        assert_eq!(found(&plain, &command("reins-tool")), file(of_parent));
        // A name with a `/` is not looked up: it is relative to the working directory.
        assert_eq!(found(&plain, &command("bin/reins-tool")), file(of_dir));
        // A relative directory of the `PATH` counts from there too, and an empty one is it.
        if cfg!(unix) {
            own.env = BTreeMap::from([("PATH".to_owned(), "command".to_owned())]);
            assert_eq!(found(&plain, &own), file(of_command));
            own.env = BTreeMap::from([("PATH".to_owned(), String::new())]);
            own.cwd = of_dir.parent().unwrap().to_owned();
            assert_eq!(found(&plain, &own), file(of_dir));
        }

        let nowhere = executor(launched, BTreeMap::new(), dir.path());
        let missing = nowhere.find_program(&command("reins-tool")).unwrap_err();
        assert_eq!(missing, ExecError::NotFound("reins-tool".to_owned()));
        let empty = Command::new(Vec::new(), dir.path());
        let empty = nowhere.find_program(&empty).unwrap_err();
        assert!(matches!(empty, ExecError::Invalid(_)), "{empty:?}");
    }
}
