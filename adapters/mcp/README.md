# reins-mcp

Use the tools of [MCP](https://modelcontextprotocol.io) servers in a Reins agent. You name the server, start it, and
each of its tools becomes a tool of the agent, called `mcp.<server>.<tool>`.

## Install

Nothing is published to crates.io yet, so install from the repository. You need Rust 1.88+.

```sh
cargo add reins-mcp reins-core reins-protocol --git https://github.com/aryehlev/reins
cargo add serde_json && cargo add tokio --features macros,rt-multi-thread
```

If you use the `reins` crate, turn on its feature `mcp`; this crate is then its module `reins::mcp`.

## Call a tool of a server

This program starts [a small issue tracker](examples/tracker.py) written in Python, and calls its tool `search`. The
path of the server is the one in a clone of this repository:

```rust,no_run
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
```

In a clone of this repository, `cargo run -p reins-mcp --example search` runs it. It needs `python3`.

## Use a server from another language

The Go, Python and TypeScript packages drive a program called the runtime, `reins-runtime`. It starts the servers named
in its settings file. Runs then list the tools they use, such as `mcp.tracker.search`:

```json
{
  "mcp": {
    "servers": {
      "tracker": {
        "command": ["python3", "adapters/mcp/examples/tracker.py"],
        "env": {"TRACKER_TOKEN": {"from": "TRACKER_TOKEN"}},
        "effects": ["net"]
      }
    }
  }
}
```

A server gets only a few variables of your environment, such as `PATH`. Name the others it needs in `env`; they must be
set. How runs use the tools is in the [runtime reference](../../docs/reference/runtime.md#mcp-servers).

## Decide what a tool may do

Reins does not trust what a server says about its tools. You say what they do, in `effects`: any of `fs.read`,
`fs.write`, `exec`, `net` and `model`, or `[]` for nothing outside the server.

- **Without `effects`**, a tool counts as doing all five. The agent needs all five in `grants`, a workspace that allows
  the first three, and a policy that allows the tool.
- **With `effects`**, the agent needs only those grants, and a policy that allows the tool.

You can set this for one tool. `idempotent` says that calling it twice does no more than calling it once, so Reins may
repeat a call whose answer was lost:

```json
{
  "command": ["python3", "adapters/mcp/examples/tracker.py"],
  "effects": ["net"],
  "tools": {"search": {"effects": [], "idempotent": true}}
}
```

`effects` is what you declare, not a sandbox: the server is a program with your permissions.

## Connect to a server over HTTP

Give a `url` instead of a `command`. The token is read from a variable of your environment:

```json
{"url": "https://mcp.example.com/mcp", "token": {"env": "TRACKER_TOKEN"}, "effects": ["net"]}
```

The URL must be `https`, or `http` on this computer. There is no OAuth sign-in: get the token yourself.

## Answer a server's questions

A server may answer a call with a question: a form for a person, or a prompt for a model. Say in its configuration what
you will answer: `"elicitation": true` for people, `"sampling": {"role": "helper"}` for the model with the role
`helper`. Any other question fails the call.

The answers go through one more tool, `server.companion()`, named `mcp.tracker` here. Add it to the agent, allow it in
the policy, and call with `mcp_call`:

```rust
use reins_core::script::{self, ScriptContext, ScriptController};
use serde_json::json;

fn create() -> ScriptController {
    script::controller(|ctx: ScriptContext| async move {
        let args = json!({"title": ctx.task()["task"]});
        let created = ctx.mcp_call("tracker", "create_issue", args).await?;
        ctx.success(created.value["content"][0]["text"].clone())
    })
}
```

The run waits until your program answers the person's form with `resolve`, as for any other input. The model's part
needs no help from you.

## Limits

- The tests use small servers of this repository. No other MCP server is part of them.
- Only tools are supported, not the prompts and resources a server offers.
- The list of tools is read when the server starts. A later change needs a new start.
- An open question is kept in memory. If your process restarts, the call has to be made again.
- The older HTTP transport of MCP, "HTTP+SSE", is not supported.
- If a server dies during a call that is not `idempotent`, the call fails with `unknown_outcome`: it may have happened.

## More

- [MCP reference](../../docs/reference/mcp.md): every setting, bound and error, and how values are converted.
- Tests: `cargo test -p reins-mcp`. They need `python3`; without it, set `REINS_SKIP_PYTHON_TESTS=1` to skip them.
