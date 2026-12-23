//! The example of `README.md`: an agent that finds every use of a method. Run it from the root of
//! the repository with `cargo run -p reins-lsp --example find_uses`; it needs `rust-analyzer`.
//! `tests/real.rs` runs it, and `tests/readme.rs` checks that the README shows this code.

use std::path::{self, Path};
use std::{env, error::Error, sync::Arc};

use reins_core::agent::{Agent, AgentConfig, AgentPolicy, Task};
use reins_core::script::{self, ScriptContext};
use reins_lsp::{LanguageServers, Options};
use reins_protocol::common::{EffectClass, WorkspaceKind};
use reins_protocol::host::ResultResult;
use reins_tools::{DirWorkspaces, Executor};
use serde_json::{from_value, json};

/// Finds every use of the method `area` of `Square` in the project `shapes`. `state` is a
/// directory for what the engine keeps.
pub async fn find_uses(shapes: &Path, state: &Path) -> Result<ResultResult, Box<dyn Error>> {
    // The server for Rust. It starts with the first question.
    let options: Options = from_value(json!({
        "servers": {"rust": {"preset": "rust-analyzer"}}
    }))?;
    let executor = Arc::new(Executor::new());
    let servers = LanguageServers::new(options, executor.clone())?;

    // The loop. A real agent lets a model ask; this one asks a single question.
    let ask = script::controller(|ctx: ScriptContext| async move {
        let area = json!({"path": "src/lib.rs", "line": 11, "symbol": "area"});
        let uses = ctx.tool("code.references", area).await?;
        ctx.success(uses.value)
    });
    // A server can run code of the project, such as build scripts: that needs `exec`.
    let grants = vec![EffectClass::FsRead, EffectClass::Exec];
    let agent = Agent::new(AgentConfig {
        controller: Arc::new(ask),
        tools: servers.tools(),
        grants: grants.clone(),
        policy: AgentPolicy::Rules(from_value(json!({"default": "allow"}))?),
        isolation: executor.available().await,
        // Through the guard, a working copy is deleted only after its server has ended.
        workspaces: Some(servers.guard(Arc::new(DirWorkspaces::new(state)?))),
        ..AgentConfig::default()
    })?;

    let mut task = Task::new("Where is the area of a square used?");
    task.workspace = Some(DirWorkspaces::spec(WorkspaceKind::Local, shapes, grants));
    let result = agent.start(task).await?.result().await?;
    agent.shutdown().await;
    servers.stop().await;
    Ok(result)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let shapes = path::absolute("adapters/lsp/examples/shapes")?;
    let result = find_uses(&shapes, &env::temp_dir().join("find-uses")).await?;
    println!("{}", result.status);
    match result.error {
        Some(error) => println!("{}", error.message),
        None => println!("{:#}", json!(result.output)),
    }
    Ok(())
}
