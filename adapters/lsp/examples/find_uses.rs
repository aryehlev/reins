//! The example of `README.md`: an agent that finds every use of a method. Run it from the root of
//! the repository with `cargo run -p reins-lsp --example find_uses`; it needs `rust-analyzer`.
//! `tests/real.rs` runs it, and `tests/readme.rs` checks that the README shows this code.

use std::{error::Error, path::Path, sync::Arc};

use reins_core::agent::{Agent, AgentConfig, AgentPolicy, Task};
use reins_core::script::{self, ScriptContext};
use reins_lsp::{LanguageServers, Options};
use reins_protocol::common::{EffectClass, WorkspaceKind};
use reins_protocol::host::ResultResult;
use reins_tools::{DirWorkspaces, Executor};
use serde_json::{from_value, json};

/// `project` is an absolute path. `state` is a directory in which the engine keeps its files.
pub async fn find_uses(project: &Path, state: &Path) -> Result<ResultResult, Box<dyn Error>> {
    let options: Options = from_value(json!({"servers": {"rust": {"preset": "rust-analyzer"}}}))?;
    let executor = Arc::new(Executor::new());
    let servers = LanguageServers::new(options, executor.clone())?;
    // The loop. A real agent lets a model ask. This one asks a single question.
    let ask = script::controller(|ctx: ScriptContext| async move {
        let area = json!({"path": "src/lib.rs", "line": 11, "symbol": "area"});
        let uses = ctx.tool("code.references", area).await?;
        ctx.success(uses.value)
    });
    let grants = vec![EffectClass::FsRead, EffectClass::Exec];
    let agent = Agent::new(AgentConfig {
        controller: Arc::new(ask),
        tools: servers.tools(),
        grants: grants.clone(),
        policy: AgentPolicy::Rules(from_value(json!({"default": "allow"}))?),
        isolation: executor.available().await,
        // The guard ends the server of a working copy before the copy is deleted.
        workspaces: Some(servers.guard(Arc::new(DirWorkspaces::new(state)?))),
        ..AgentConfig::default()
    })?;
    let mut task = Task::new("Where is the area of a square used?");
    task.workspace = Some(DirWorkspaces::spec(WorkspaceKind::Local, project, grants));
    let result = agent.start(task).await?.result().await?;
    agent.shutdown().await;
    servers.stop().await;
    Ok(result)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let shapes = std::path::absolute("adapters/lsp/examples/shapes")?;
    let result = find_uses(&shapes, &std::env::temp_dir().join("find-uses")).await?;
    match result.error {
        Some(error) => println!("{}: {}", result.status, error.message),
        None => println!("{:#}", json!(result.output)),
    }
    Ok(())
}
