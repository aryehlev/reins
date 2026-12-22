//! The first example of the crate's `README.md`: a loop, a scripted model, a tool and an approval.
//! Run it with `cargo run -p reins-core --example pull_request`.

use std::sync::Arc;

use reins_core::agent::{Agent, AgentConfig, AgentPolicy, Task};
use reins_core::model::ScriptedProvider;
use reins_core::script::{self, ScriptContext};
use reins_core::tool::{FnTool, ToolOutput};
use reins_protocol::common::EffectClass;
use reins_protocol::host::{ApprovalResponse, PendingRequest, ResolveResponse};
use serde_json::{from_value, json};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // The loop: ask the model for a draft, then call the tool with it.
    let controller = script::controller(|ctx: ScriptContext| async move {
        let draft = ctx.model("writer", ctx.task().clone()).await?;
        let opened = ctx.tool("open_pr", draft).await?;
        ctx.success(opened.value)
    });

    // A tool: what it takes, what it can do to the world, and the function that does it.
    let spec = from_value(json!({
        "name": "open_pr",
        "description": "Open a pull request.",
        "input_schema": {"type": "object", "required": ["title"]},
        "effects": ["net"],
        "idempotent": false
    }))?;
    let open_pr = FnTool::new(spec, |call, _progress, _cancel| async move {
        println!("tool:    open_pr {}", call.args["title"]); // a real one calls your code host
        Ok(ToolOutput::new(json!({"number": 17})))
    });

    // A model with fixed answers, so that this runs offline.
    let answer = json!({"title": "Accept empty files"});
    let model = ScriptedProvider::new().respond_value("writer", answer);

    let agent = Agent::new(AgentConfig {
        controller: Arc::new(controller),
        models: [("writer".to_owned(), Arc::new(model) as _)].into(),
        tools: vec![Arc::new(open_pr)],
        // Tools may use the network, but this program is asked before `open_pr` runs.
        grants: vec![EffectClass::Net],
        policy: AgentPolicy::Rules(from_value(json!({
            "default": "deny",
            "rules": [{"tool": "open_pr", "decision": "defer"}]
        }))?),
        max_steps: Some(10),
        ..AgentConfig::default()
    })?;

    let run = agent.start(Task::new("Propose the parser fix.")).await?;
    // Returns when the run has ended, or when it waits for an answer.
    let mut result = run.result().await?;
    while let Some(PendingRequest::Approval(request)) = result.pending.pop() {
        println!("approve: {} {}", request.tool, json!(request.args));
        let allow = ResolveResponse::Approval(ApprovalResponse::allow());
        run.resolve(&request.id, allow).await?;
        result = run.result().await?;
    }
    println!("result:  {} {}", result.status, json!(result.output));
    Ok(())
}

/// `tests/readme.rs` compares what this prints with the README.
#[cfg(test)]
#[test]
fn prints_what_the_readme_says() {
    main().unwrap();
}
