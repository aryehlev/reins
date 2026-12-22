//! A run that outlives its process, the first example of the crate's `README.md`. Run it twice:
//! `cargo run -p reins-sqlite --example two_processes`. The first process starts a run that asks a
//! question, and ends. The second one finds the run in the file `runs.db` and answers it.

use std::error::Error;
use std::sync::Arc;

use reins_core::agent::{Agent, AgentConfig, Task};
use reins_core::script::{self, ScriptContext};
use reins_core::store::Store;
use reins_protocol::host::InputResponse;
use reins_sqlite::SqliteStore;
use serde_json::json;

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let store = Arc::new(SqliteStore::open("runs.db").await?); // created when it is missing

    // What a run does: ask a question, then finish with the answer.
    let controller = script::controller(|ctx: ScriptContext| async move {
        let version = ctx.input("Which version do we release?").await?;
        ctx.success(version)
    });
    let agent = Agent::new(AgentConfig {
        controller: Arc::new(controller),
        store: Some(store.clone()),
        ..AgentConfig::default()
    })?;

    match store.active_runs().await?.pop() {
        // The first process.
        None => {
            let run = agent.start(Task::new("Release the project.")).await?;
            println!("started:  {}", run.result().await?.status);
        }
        // The second process: the run waits where the first one left it.
        Some(id) => {
            let run = agent.run(id);
            let question = run.pending().await?.remove(0);
            let answer = InputResponse::new(json!("2.0"));
            run.resolve(question.id(), answer.into()).await?;
            let result = run.result().await?;
            println!("answered: {} {}", result.status, json!(result.output));
        }
    }
    Ok(())
}
