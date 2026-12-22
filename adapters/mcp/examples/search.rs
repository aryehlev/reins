//! The first example of the crate's `README.md`: call a tool of an MCP server. Run it from the root
//! of the repository with `cargo run -p reins-mcp --example search`; it needs `python3`.

use std::{error::Error, sync::Arc};

use reins_core::agent::{Agent, AgentConfig, AgentPolicy, Task};
use reins_core::script::{self, ScriptContext};
use reins_mcp::{McpOptions, McpServer, ServerConfig};
use reins_protocol::common::EffectClass;
use serde_json::{from_value, json};

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    // How to start the server, and what its tools do: they use the network, nothing else.
    let config: ServerConfig = from_value(json!({
        "command": ["python3", "adapters/mcp/examples/tracker.py"],
        "effects": ["net"]
    }))?;
    let server = McpServer::new("tracker", config, McpOptions::default())?;
    server.start().await?;

    // The loop: call one tool of the server and return what it answers.
    let search = script::controller(|ctx: ScriptContext| async move {
        let args = json!({"query": ctx.task()["task"]});
        let found = ctx.tool("mcp.tracker.search", args).await?;
        ctx.success(found.value["content"][0]["text"].clone())
    });
    let mut config = AgentConfig {
        controller: Arc::new(search),
        grants: vec![EffectClass::Net],
        policy: AgentPolicy::Rules(from_value(json!({
            "default": "deny",
            "rules": [{"tool": "mcp.tracker.*", "decision": "allow"}]
        }))?),
        max_steps: Some(4),
        ..AgentConfig::default()
    };
    for tool in server.tools() {
        config.tools.push(tool); // mcp.tracker.search, mcp.tracker.create_issue
    }

    let result = Agent::new(config)?
        .start(Task::new("parser"))
        .await?
        .result()
        .await?;
    println!("{}: {:?} {:?}", result.status, result.output, result.error);
    server.stop().await;
    Ok(())
}
