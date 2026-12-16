//! Verified task success over a fixed corpus (bench/corpus): the default coding loop
//! (`reins-coding`, `CodingAgent`) on disposable copies of small Python repositories whose tests
//! fail, with a scripted model per task. A task succeeds only when the run completes and its
//! verified diff, applied to a fresh copy of the repository, makes the tests pass when they are
//! run again outside the loop. A fixture result: it measures the loop and the tools, not a model.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Instant;

use reins_coding::{require, CodingAgent, Repair};
use reins_core::agent::Task;
use reins_core::model::ScriptedProvider;
use reins_protocol::common::RunStatus;
use reins_tools::{CheckProfile, Counts};
use serde_json::{json, Value};

use crate::BenchResult;

/// The check every task uses: the repository's unittest suite.
fn profile() -> CheckProfile {
    CheckProfile::new("python.test", &["python3", "-m", "unittest", "-q"])
        .counts(Counts::Unittest)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .timeout_ms(60_000)
}

fn copy_tree(from: &Path, to: &Path) -> BenchResult<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

fn tests_pass(dir: &Path) -> BenchResult<bool> {
    Ok(Command::new("python3")
        .args(["-m", "unittest", "-q"])
        .current_dir(dir)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()?
        .status
        .success())
}

/// The tasks of the corpus, in name order.
pub fn tasks(corpus: &Path) -> BenchResult<Vec<PathBuf>> {
    let mut tasks: Vec<PathBuf> = std::fs::read_dir(corpus)
        .map_err(|error| format!("cannot read the corpus {}: {error}", corpus.display()))?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.join("task.json").is_file())
        .collect();
    tasks.sort();
    if tasks.is_empty() {
        return Err(format!("no tasks in {}", corpus.display()).into());
    }
    Ok(tasks)
}

async fn run_task(dir: &Path, scratch: &Path) -> BenchResult<Value> {
    let name = dir
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("a task directory without a name")?
        .to_owned();
    let task: Value = serde_json::from_slice(&std::fs::read(dir.join("task.json"))?)?;
    let original = scratch.join(&name).join("checkout");
    copy_tree(&dir.join("repo"), &original)?;
    if tests_pass(&original)? {
        return Err(format!("the tests of {name} pass before the task: not a task").into());
    }
    let outputs = task["outputs"]
        .as_array()
        .ok_or("task.json has no outputs")?;
    let mut provider = ScriptedProvider::new();
    for output in outputs {
        provider = provider.respond_value("coder", output.clone());
    }
    let provider = Arc::new(provider);
    let repairs = task["max_repairs"].as_u64().unwrap_or(2);
    let agent = CodingAgent::builder(provider.clone(), scratch.join(&name).join("state"))
        .profile(profile())
        .verify(require(["python.test"]))
        .repair(Repair::new().max_repairs(repairs))
        .max_steps(200)
        .build()
        .await?;
    let goal = task["goal"].as_str().ok_or("task.json has no goal")?;
    let begin = Instant::now();
    let run = agent.start(Task::new(goal), &original).await?;
    let result = run.result().await?;
    let wall = begin.elapsed();

    let mut events = Vec::new();
    let mut after = 0;
    loop {
        let page = run.events(after).await?;
        if page.events.is_empty() {
            break;
        }
        after = page.next;
        for event in &page.events {
            events.push(serde_json::to_value(event)?);
        }
    }
    let count = |kind: &str| events.iter().filter(|event| event["type"] == kind).count();
    let checks = events
        .iter()
        .filter(|event| event["type"] == "tool.completed" && event["tool"] == "check")
        .count();

    // Verified independently of the loop: the diff on a fresh copy, then the tests.
    let verified = if result.status == RunStatus::Completed {
        let fresh = scratch.join(&name).join("verify");
        copy_tree(&dir.join("repo"), &fresh)?;
        let diff = agent.diff(&run, &result).await?;
        diff.apply_to(&fresh)?;
        tests_pass(&fresh)?
    } else {
        false
    };
    agent.agent().shutdown().await;
    let status = serde_json::to_value(result.status)?;
    let expect = task["expect"].clone();
    Ok(json!({
        "task": name,
        "status": status,
        "expected_status": expect,
        "as_expected": status == expect,
        "success": result.status == RunStatus::Completed && verified,
        "verified_by_rerun": verified,
        "attempts": result.output.as_ref().and_then(|output| output.get("attempts")).cloned(),
        "error": result.error.as_ref().map(|error| json!({
            "code": error.code,
            "reason": error.data_member("reason"),
        })),
        "steps": result.usage.steps,
        "model_calls": count("model.completed"),
        "tool_calls": count("tool.completed") + count("tool.failed"),
        "check_runs": checks,
        "input_tokens": result.usage.input_tokens,
        "output_tokens": result.usage.output_tokens,
        "scripted_outputs": outputs.len(),
        "unused_outputs": outputs.len().saturating_sub(provider.calls().len()),
        "wall_ms": wall.as_millis() as u64,
    }))
}

/// Run every task of the corpus once.
pub async fn run_corpus(corpus: &Path) -> BenchResult<Value> {
    let scratch = tempfile::tempdir()?;
    let mut results = Vec::new();
    for dir in tasks(corpus)? {
        results.push(run_task(&dir, scratch.path()).await?);
    }
    let total = results.len();
    let succeeded = results
        .iter()
        .filter(|task| task["success"] == true)
        .count();
    let as_expected = results
        .iter()
        .filter(|task| task["as_expected"] == true)
        .count();
    let steps: Vec<u64> = results
        .iter()
        .filter(|task| task["success"] == true)
        .filter_map(|task| task["steps"].as_u64())
        .collect();
    Ok(json!({
        "label": "fixture result (scripted model outputs), not a model evaluation",
        "tasks": total,
        "succeeded": succeeded,
        "success_rate": succeeded as f64 / total as f64,
        "as_expected": as_expected,
        "steps_of_successes": steps,
        "results": results,
    }))
}
