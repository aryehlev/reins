//! What a test needs that is its own launcher: `main` calls `reins_tools::launch::dispatch()` first
//! (the standard harness does not allow that, hence `harness = false`), then [`run`], a small
//! sequential harness that accepts the arguments `cargo test` passes (a name filter, `--exact`,
//! `--skip`, `--list`; other options are ignored).

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

/// One test.
pub struct Test {
    /// Its name, for filters and the report.
    pub name: &'static str,
    /// The test; it fails by panicking.
    pub run: fn(),
}

/// Run the selected tests one after another. Call after `dispatch`.
pub fn run(tests: &[Test]) -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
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
