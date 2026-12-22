//! Repair a failing test with the built-in coding loop, approving every write in code.
//!
//!     cargo run --example quickstart                              # offline, with a scripted model
//!     ANTHROPIC_API_KEY=... cargo run --example quickstart MODEL  # with a live Anthropic model
//!
//! The project is a small Rust crate in a temporary directory: add() subtracts, so its test fails.

use std::error::Error;
use std::path::Path;
use std::sync::Arc;

use reins::coding::{require, CodingAgent, Repair};
use reins::core::agent::{AgentPolicy, Task};
use reins::core::engine::Notification;
use reins::core::model::ModelProvider;
use reins::protocol::common::RunStatus;
use reins::protocol::events::Event;
use reins::protocol::host::ApprovalResponse;
use serde_json::json;

async fn fix_tests(project: &Path, model: Arc<dyn ModelProvider>) -> Result<(), Box<dyn Error>> {
    // Allow everything, but ask this program before a write.
    let policy = serde_json::from_value(json!({
        "default": "allow",
        "rules": [{"effect": "fs.write", "decision": "defer"}],
    }))?;
    let copies = tempfile::tempdir()?; // the agent works on a copy of the project, in here
    let agent = CodingAgent::builder(model, copies.path())
        .repair(Repair::new().max_repairs(2)) // the built-in loop
        .verify(require(["cargo.test"])) // the run cannot complete unless this passes
        .policy(AgentPolicy::Rules(policy))
        .max_steps(24)
        .build()
        .await?;

    let task = Task::new("Make the tests pass.");
    let run = agent.start(task, project).await?;
    let mut events = run.subscribe().await?;
    while let Some(Notification::Event(event)) = events.next().await {
        match event.into_known() {
            Some(Event::EvidenceRecorded(event)) => {
                println!("check:   {}", event.evidence.summary.unwrap_or_default());
            }
            Some(Event::ApprovalRequested(event)) => {
                let paths = event.paths.unwrap_or_default().join("', '");
                println!("approve: {} ['{paths}']", event.tool);
                let answer = ApprovalResponse::allow();
                run.resolve(&event.id, answer.into()).await?;
            }
            _ => {}
        }
    }

    let result = run.result().await?;
    println!("result:  {}", result.status);
    if result.status == RunStatus::Completed {
        // There is no diff when nothing had to change.
        if !result.diffs.is_empty() {
            let diff = agent.diff(&run, &result).await?;
            diff.apply_to(project)?; // only now does your project change
        }
    } else if let Some(error) = result.error {
        println!("reason:  {error}");
    }
    Ok(())
}

const CARGO_TOML: &str = r#"[package]
name = "calc"
version = "0.1.0"
edition = "2021"
"#;
const CARGO_LOCK: &str = r#"version = 3

[[package]]
name = "calc"
version = "0.1.0"
"#;
const LIB_RS: &str = "pub fn add(a: i32, b: i32) -> i32 {
    a - b
}

#[test]
fn adds() {
    assert_eq!(add(2, 3), 5);
}
";
const PATCH: &str = "--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,3 +1,3 @@
 pub fn add(a: i32, b: i32) -> i32 {
-    a - b
+    a + b
 }
";

/// Stands in for a real model: it proposes one patch, then says that it is done.
fn scripted_model() -> Arc<dyn ModelProvider> {
    let patch = json!({
        "text": "",
        "tool_calls": [{"id": "patch_1", "name": "workspace.apply_patch", "args": {"patch": PATCH}}],
        "stop": "tool_calls",
        "usage": {"input_tokens": 0, "output_tokens": 0},
    });
    let done = json!({
        "text": "add() now adds.",
        "tool_calls": [],
        "stop": "end",
        "usage": {"input_tokens": 0, "output_tokens": 0},
    });
    let model = reins::core::model::ScriptedProvider::new()
        .respond_value("coder", patch)
        .respond_value("coder", done);
    Arc::new(model)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let model = match std::env::args().nth(1) {
        Some(name) => Arc::new(reins::models::AnthropicProvider::new().model(name)),
        None => scripted_model(),
    };
    let directory = tempfile::tempdir()?;
    let project = directory.path();
    std::fs::create_dir(project.join("src"))?;
    std::fs::write(project.join("Cargo.toml"), CARGO_TOML)?;
    std::fs::write(project.join("Cargo.lock"), CARGO_LOCK)?;
    std::fs::write(project.join(".gitignore"), "/target\n")?;
    std::fs::write(project.join("src/lib.rs"), LIB_RS)?;
    fix_tests(project, model).await?;
    println!();
    println!("{}", std::fs::read_to_string(project.join("src/lib.rs"))?);
    Ok(())
}
