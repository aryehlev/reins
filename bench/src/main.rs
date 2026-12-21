//! `reins-bench`: the Rust side of the Reins benchmarks (see `docs/benchmarks.md`).
//!
//! Every measurement uses deterministic fixtures: scripted and replayed model providers, scripted
//! controllers and tools, and a small corpus of disposable repositories. Nothing calls a live
//! model or the network. The binary writes raw samples as JSON; `bench/summarize.py` computes
//! medians and 95th percentiles for this binary and the binding scripts alike.
//!
//! ```text
//! reins-bench --runtime target/release/reins-runtime --corpus bench/corpus --out rust.json
//! ```

mod host;
mod inprocess;
mod runtime;
mod tasks;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

/// The error type of the bench: any error, with a message for people.
pub type BenchResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Fixed iteration counts. They are part of the method (docs/benchmarks.md) and recorded in the
/// output; change them only together with that document.
pub mod counts {
    /// Decisions per run in the decision-latency runs.
    pub const DECIDE_STEPS: usize = 200;
    /// Measured runs of the decision-latency benchmark, after one warm-up run.
    pub const DECIDE_RUNS: usize = 5;
    /// Measured runs of the time-to-first-output benchmark, after `TTFMO_WARMUP`.
    pub const TTFMO_RUNS: usize = 50;
    /// Warm-up runs of the time-to-first-output benchmark.
    pub const TTFMO_WARMUP: usize = 10;
    /// Measured cancellations of each kind, after `CANCEL_WARMUP`.
    pub const CANCEL_RUNS: usize = 30;
    /// Warm-up cancellations of each kind.
    pub const CANCEL_WARMUP: usize = 5;
    /// Concurrent sessions at which the runtime's resident set size is read.
    pub const MEMORY_SESSIONS: [usize; 2] = [100, 500];
    /// Runs completed before the baseline of the memory benchmark is read.
    pub const MEMORY_WARMUP: usize = 20;
}

/// Microseconds, with nanosecond resolution.
pub fn micros(duration: Duration) -> f64 {
    duration.as_nanos() as f64 / 1000.0
}

/// Microseconds from `from` to `to` (0 when `to` is earlier).
pub fn between(from: Instant, to: Instant) -> f64 {
    micros(to.saturating_duration_since(from))
}

/// A series of latency samples: `runs` holds the measured repetitions (warm-up excluded), each a
/// list of samples in microseconds.
pub struct Series {
    /// Stable identifier, `<metric>/<language>/<transport>[/<variant>]`.
    pub name: String,
    /// `decide_latency`, `ttfmo`, `cancel_delay`.
    pub metric: &'static str,
    /// `in-process` or `pipes` (standard input and output of reins-runtime).
    pub transport: &'static str,
    /// `memory` or `sqlite`.
    pub store: &'static str,
    /// What one sample spans.
    pub span: String,
    /// Warm-up iterations or runs that were measured and discarded.
    pub warmup: usize,
    /// The measured samples, per repetition.
    pub runs: Vec<Vec<f64>>,
}

impl Series {
    fn to_json(&self) -> Value {
        json!({
            "name": self.name,
            "metric": self.metric,
            "language": "rust",
            "transport": self.transport,
            "store": self.store,
            "span": self.span,
            "unit": "us",
            "warmup": self.warmup,
            "runs": self.runs,
        })
    }
}

struct Options {
    runtime: PathBuf,
    corpus: PathBuf,
    out: Option<PathBuf>,
    only: Vec<String>,
}

const USAGE: &str =
    "usage: reins-bench [--runtime PATH] [--corpus DIR] [--out FILE] [--only NAME]...\n\
  --runtime  the reins-runtime binary (default: next to this binary)\n\
  --corpus   the task corpus (default: bench/corpus of the source tree)\n\
  --out      where the JSON goes (default: standard output)\n\
  --only     run one group only: decide, ttfmo, cancel, usage, memory, tasks (repeatable)";

fn options() -> BenchResult<Options> {
    let here = std::env::current_exe()?;
    let mut runtime = here
        .parent()
        .ok_or("the bench binary has no directory")?
        .join(format!("reins-runtime{}", std::env::consts::EXE_SUFFIX));
    let mut corpus = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("corpus");
    let mut out = None;
    let mut only = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || {
            args.next()
                .ok_or_else(|| format!("{arg} needs a value\n{USAGE}"))
        };
        match arg.as_str() {
            "--runtime" => runtime = PathBuf::from(value()?),
            "--corpus" => corpus = PathBuf::from(value()?),
            "--out" => out = Some(PathBuf::from(value()?)),
            "--only" => only.push(value()?),
            "--help" | "-h" => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument {other}\n{USAGE}").into()),
        }
    }
    for group in &only {
        if !["decide", "ttfmo", "cancel", "usage", "memory", "tasks"].contains(&group.as_str()) {
            return Err(format!("unknown group {group}\n{USAGE}").into());
        }
    }
    if !runtime.is_file() {
        return Err(format!(
            "the runtime {} does not exist; build it with `cargo build --release -p reins-runtime`",
            runtime.display()
        )
        .into());
    }
    Ok(Options {
        runtime,
        corpus,
        out,
        only,
    })
}

fn progress(text: &str) {
    eprintln!("reins-bench: {text}");
}

async fn run(options: &Options) -> BenchResult<Value> {
    let wanted = |group: &str| options.only.is_empty() || options.only.iter().any(|g| g == group);
    let runtime = options.runtime.as_path();
    let mut series: Vec<Series> = Vec::new();
    let mut usage = Vec::new();
    let mut memory = Vec::new();
    let mut tasks = Value::Null;
    let started = Instant::now();

    if wanted("decide") {
        progress("decision latency, in-process");
        series.push(inprocess::decide_latency().await?);
        progress("decision latency, pipes (memory store)");
        series.push(runtime::decide_latency(runtime, "memory").await?);
        progress("decision latency, pipes (SQLite store)");
        series.push(runtime::decide_latency(runtime, "sqlite").await?);
    }
    if wanted("ttfmo") {
        progress("time to first model output, in-process");
        series.extend(inprocess::ttfmo().await?);
        progress("time to first model output, pipes");
        series.extend(runtime::ttfmo(runtime).await?);
    }
    if wanted("cancel") {
        progress("cancellation delay, in-process");
        series.extend(inprocess::cancel_delay().await?);
        progress("cancellation delay, pipes");
        series.extend(runtime::cancel_delay(runtime).await?);
    }
    if wanted("usage") {
        progress("usage accounting, in-process");
        usage.push(inprocess::usage_accounting().await?);
        progress("usage accounting, pipes");
        usage.push(runtime::usage_accounting(runtime).await?);
    }
    if wanted("memory") {
        for store in ["memory", "sqlite"] {
            progress(&format!("memory per session, {store} store"));
            memory.extend(runtime::memory_per_session(runtime, store).await?);
        }
    }
    if wanted("tasks") {
        progress("verified task success over the corpus");
        tasks = tasks::run_corpus(&options.corpus).await?;
    }
    Ok(json!({
        "bench": "reins-bench",
        "format": 1,
        "language": "rust",
        "runtime": runtime.display().to_string(),
        "counts": {
            "decide_steps": counts::DECIDE_STEPS,
            "decide_runs": counts::DECIDE_RUNS,
            "ttfmo_runs": counts::TTFMO_RUNS,
            "ttfmo_warmup": counts::TTFMO_WARMUP,
            "cancel_runs": counts::CANCEL_RUNS,
            "cancel_warmup": counts::CANCEL_WARMUP,
            "memory_sessions": counts::MEMORY_SESSIONS,
            "memory_warmup": counts::MEMORY_WARMUP,
        },
        "series": series.iter().map(Series::to_json).collect::<Vec<_>>(),
        "usage": usage,
        "memory": memory,
        "tasks": tasks,
        "wall_ms": started.elapsed().as_millis() as u64,
    }))
}

#[tokio::main(flavor = "multi_thread")]
async fn main() {
    let options = match options() {
        Ok(options) => options,
        Err(error) => {
            eprintln!("reins-bench: {error}");
            std::process::exit(2);
        }
    };
    let result = match run(&options).await {
        Ok(result) => result,
        Err(error) => {
            eprintln!("reins-bench: {error}");
            std::process::exit(1);
        }
    };
    let text = serde_json::to_string_pretty(&result).expect("the results serialize") + "\n";
    match &options.out {
        Some(path) => {
            if let Err(error) = std::fs::write(path, text) {
                eprintln!("reins-bench: cannot write {}: {error}", path.display());
                std::process::exit(1);
            }
        }
        None => print!("{text}"),
    }
}
