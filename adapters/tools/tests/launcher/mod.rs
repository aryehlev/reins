//! What the launcher tests share. Their binaries are their own launcher: `main` calls
//! `reins_tools::launch::dispatch()` first (the standard harness does not allow that, hence
//! `harness = false`), then [`run`], a small sequential harness that accepts the arguments
//! `cargo test` passes (a name filter, `--exact`, `--skip`, `--list`; other options are
//! ignored).
//!
//! The binary also plays the parent of a launcher ([`PARENT`]) so that a test can kill that
//! parent with `SIGKILL` and watch what survives it.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

/// One test.
pub struct Test {
    /// Its name, for filters and the report.
    pub name: &'static str,
    /// The test; it fails by panicking.
    pub run: fn(),
}

/// The first argument of the parent mode: `<binary> --test-parent launch <argv>...` starts
/// `argv` through the launcher (this binary), prints the launcher's process ID and waits until
/// it is killed; `<binary> --test-parent executor <dir> <script>` runs `sh -c <script>` in
/// `dir` through an executor whose launcher is this binary, and waits likewise;
/// `<binary> --test-parent leave <argv>...` starts `argv` and ends once that is stopped.
pub const PARENT: &str = "--test-parent";

/// Run the selected tests one after another. Call after `dispatch`.
pub fn run(tests: &[Test]) -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some(PARENT) {
        parent(&args[1..]);
    }
    let mut filters = Vec::new();
    let mut skips = Vec::new();
    let mut exact = false;
    let mut list = false;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--exact" => exact = true,
            "--list" => list = true,
            "--skip" => skips.extend(rest.next().cloned()),
            "--test-threads" | "--color" | "--format" | "--logfile" | "-Z" | "--shuffle-seed" => {
                rest.next();
            }
            option if option.starts_with('-') => {}
            filter => filters.push(filter.to_owned()),
        }
    }
    let selected: Vec<&Test> = tests
        .iter()
        .filter(|test| {
            let matches = |filter: &String| {
                if exact {
                    test.name == filter
                } else {
                    test.name.contains(filter.as_str())
                }
            };
            (filters.is_empty() || filters.iter().any(matches))
                && !skips.iter().any(|skip| test.name.contains(skip.as_str()))
        })
        .collect();
    if list {
        for test in &selected {
            println!("{}: test", test.name);
        }
        return ExitCode::SUCCESS;
    }
    println!("\nrunning {} tests", selected.len());
    let mut failed = Vec::new();
    for test in &selected {
        let started = Instant::now();
        let outcome = std::panic::catch_unwind(test.run);
        let verdict = if outcome.is_ok() { "ok" } else { "FAILED" };
        println!(
            "test {} ... {verdict} ({} ms)",
            test.name,
            started.elapsed().as_millis()
        );
        if outcome.is_err() {
            failed.push(test.name);
        }
    }
    println!(
        "\ntest result: {}. {} passed; {} failed; {} filtered out\n",
        if failed.is_empty() { "ok" } else { "FAILED" },
        selected.len() - failed.len(),
        failed.len(),
        tests.len() - selected.len()
    );
    if failed.is_empty() {
        ExitCode::SUCCESS
    } else {
        println!("failures:\n    {}\n", failed.join("\n    "));
        ExitCode::from(101)
    }
}

/// This binary: the launcher of every test.
pub fn launcher() -> PathBuf {
    std::env::current_exe().expect("the test binary's path")
}

/// Run `future` on a fresh current-thread runtime.
pub fn block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a tokio runtime")
        .block_on(future)
}

/// Whether `condition` became true within `limit`, asked every 20 ms.
pub fn eventually(limit: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        if condition() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The process ID written to `path`, once it is there.
pub fn read_pid(path: &Path) -> Option<i32> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// Whether the process `pid` has ended: gone, or a zombie nobody reaped yet (the container's
/// first process may not reap orphans).
#[cfg(target_os = "linux")]
pub fn ended(pid: i32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Err(_) => true,
        Ok(stat) => {
            let state = stat
                .rfind(')')
                .and_then(|at| stat[at + 1..].split_whitespace().next())
                .unwrap_or("");
            matches!(state, "Z" | "X" | "x")
        }
    }
}

/// `SIGKILL` to `pid`, for cleaning up after a failed assertion.
#[cfg(unix)]
pub fn kill(pid: i32) {
    if let Some(pid) = rustix::process::Pid::from_raw(pid).filter(|pid| pid.as_raw_pid() > 1) {
        let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
    }
}

#[cfg(unix)]
#[allow(clippy::zombie_processes)]
fn parent(args: &[String]) -> ! {
    use std::os::unix::process::CommandExt;

    match args.first().map(String::as_str) {
        Some("launch") => {
            let launch = reins_tools::launch::Launch::new(Default::default());
            // Never waited for: this process waits until the test kills it.
            let child = std::process::Command::new(launcher())
                .args(launch.args())
                .args(&args[1..])
                .stdin(std::process::Stdio::null())
                .process_group(0)
                .spawn()
                .expect("the launcher starts");
            println!("{}", child.id());
            loop {
                std::thread::sleep(Duration::from_secs(3600));
            }
        }
        Some("executor") => {
            let (dir, script) = (&args[1], &args[2]);
            let executor = reins_tools::Executor::with_config(reins_tools::ExecConfig {
                launcher: Some(launcher()),
                ..reins_tools::ExecConfig::default()
            })
            .expect("an executor");
            let command = reins_tools::Command::new(
                vec!["sh".to_owned(), "-c".to_owned(), script.clone()],
                dir,
            )
            .timeout(Duration::from_secs(600));
            let _ = block_on(executor.run(command, &reins_core::call::CancelToken::new()));
            std::process::exit(0)
        }
        Some("leave") => {
            use rustix::process::{waitpid, Pid, WaitOptions};
            let mut command = std::process::Command::new(&args[1]);
            let child = command.args(&args[2..]).spawn().expect("the child starts");
            let _ = waitpid(Some(Pid::from_child(&child)), WaitOptions::UNTRACED);
            std::process::exit(0)
        }
        other => panic!("unknown parent mode {other:?}"),
    }
}

#[cfg(not(unix))]
fn parent(_args: &[String]) -> ! {
    panic!("the parent mode is for Unix")
}
