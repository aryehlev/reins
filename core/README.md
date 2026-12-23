# reins-core

A Rust library that runs the loop of a coding agent. You write the code that decides each next step, and its tools. The
engine carries the steps out, asks your policy before each tool call, enforces budgets and records everything, so that
another process can continue after a crash.

For a ready-made agent on top of it, see [`reins-coding`](../coding/README.md).

## A first agent

You need Rust 1.85 or newer. Nothing is on crates.io yet, so take the crates from this repository:

```sh
cargo add reins-core reins-protocol --git https://github.com/aryehlev/reins
cargo add async-trait serde_json
cargo add tokio --features macros,rt-multi-thread
```

This agent asks a model for a title and opens a pull request with it, once your program agrees. It runs offline,
because the model gives fixed answers:

```rust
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
```

```text
approve: open_pr {"title":"Accept empty files"}
tool:    open_pr "Accept empty files"
result:  completed {"number":17}
```

In a clone of this repository, run it with `cargo run -p reins-core --example pull_request`.

## What the engine does

- **Runs tasks.** `start` returns at once. The *run* goes on until the loop ends it, a limit stops it or you cancel it.
- **Asks first.** `grants` lists the kinds of effect tools may have at all. The policy allows or denies each call, or
  defers it to your program. By default it denies all of them.
- **Enforces limits:** steps, tokens, cost and time of a run, and a deadline for each call.
- **Holds a run to its checks.** Name them in `verify`: the run completes only when a tool has reported each one as
  passed for the exact files the run ends with.
- **Keeps a log.** `run.subscribe()` gives every event so far, then follows the run live.

## Write the loop

### As straight-line code

Pass an async function to `script::controller`:

```rust
use reins_core::script::{self, ScriptContext, ScriptController};
use serde_json::{json, Value};

/// Ask the model for a patch and try it. If it fails, say why and ask again.
fn fix() -> ScriptController {
    script::controller(|ctx: ScriptContext| async move {
        let mut failure = Value::Null;
        for _ in 0..3 {
            let request = json!({"task": ctx.task()["task"], "failure": failure});
            let patch = ctx.model("coder", request).await?;
            let tried = ctx.tool("try_patch", patch).await?.value;
            if tried["passed"] == true {
                return ctx.success(tried);
            }
            failure = tried["failure"].clone();
        }
        ctx.blocked("no patch passed", failure)
    })
}
```

After each step the engine calls the function again from the top, and answers the finished steps from a journal. So the
function must do the same thing every time: leave files, the network, the clock and random numbers to tools.

### One decision at a time

Implement `Controller`. Each call gets the task, the state you kept last time and the outcome of the last action. It
returns the new state and the next action:

```rust
use async_trait::async_trait;
use reins_core::controller::{Controller, DecideCall, Decision};
use reins_protocol::controller::ControllerEvent;
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::{from_value, json, Value};

/// The same loop, one decision at a time.
struct Fix;

#[async_trait]
impl Controller for Fix {
    async fn decide(&self, call: DecideCall) -> Result<Decision, ErrorObject> {
        let internal = |message: String| ErrorObject::new(ErrorCode::Internal, message);
        let mut state = call.state; // what the last decision kept: empty at first
        let tries = state.get("tries").and_then(Value::as_u64).unwrap_or(0);
        let ask = |failure: &Value| {
            let request = json!({"task": call.input["task"], "failure": failure});
            json!({"type": "model", "name": "coder", "args": request})
        };
        let action = match call.event {
            ControllerEvent::Start => ask(&Value::Null),
            ControllerEvent::Model { result, .. } => {
                state.insert("tries".to_owned(), json!(tries + 1));
                json!({"type": "tool", "name": "try_patch", "args": result?})
            }
            ControllerEvent::Tool { result, .. } => match result?.value {
                tried if tried["passed"] == true => json!({"type": "finish", "output": tried}),
                tried if tries < 3 => ask(&tried["failure"]),
                _ => {
                    json!({"type": "fail", "error": {"code": "blocked", "message": "no patch passed"}})
                }
            },
            _ => return Err(internal("unexpected event".to_owned())),
        };
        let action = from_value(action).map_err(|error| internal(error.to_string()))?;
        Ok(Decision::new(state, action))
    }
}
```

Choose this for long runs: a journal grows with every step and holds 1 MiB by default.

## Plug in your own parts

| Trait | Implement it for | In this crate |
|---|---|---|
| `Controller` | the loop | `script::controller`, `FnController`, two small reference loops |
| `Tool` | something the loop can do | `FnTool`, `ScriptedTool` |
| `ModelProvider` | a model API | `ScriptedProvider` |
| `Policy` | deciding about tool calls in code | `FnPolicy`, and rules as above |
| `ContextBuilder` | adding to what a model is sent | `WorkspaceFiles` |
| `WorkspaceProvider` | the place where a run's files are | `MemoryWorkspaces` |
| `Store` | keeping runs | `MemoryStore` |
| `Observer` | tracing (it sees events without their content) | `FnObserver` |

Real ones are in other crates: [models](../adapters/models/README.md),
[tools and directories](../adapters/tools/README.md), [SQLite](../adapters/sqlite/README.md),
[MCP servers](../adapters/mcp/README.md) and [language servers](../adapters/lsp/README.md).

## Continue after a crash

The engine stores each decision before it acts on it, and each result before it goes on. A new process with the same
store continues from there:

```rust
use reins_core::agent::Agent;
use reins_core::error::Result;

/// Call this when your program starts.
async fn continue_runs(agent: &Agent) -> Result<()> {
    for run in agent.engine().recover_all().await? {
        println!("continuing {run}");
    }
    Ok(())
}
```

- The default store is lost when the program ends. Use the SQLite store, and directory workspaces in a fixed place.
- A process holds a 60-second lease on its runs and keeps renewing it. A run whose lease has not ended is skipped, so
  call this again later. The SQLite store can tell that a process is gone, and then there is no wait.
- A model call or an `idempotent` tool that was cut off runs again. Any other tool is asked, through
  `Tool::reconcile`, whether it took effect. If it cannot tell, the loop gets the error `unknown_outcome`.
- `agent.shutdown()` before your program ends gives its runs up at once.

## Split work into child runs

A child has its own log and its own copy of the files. Its budget comes out of its parent's, and it never has more
rights:

```rust
use reins_core::script::{self, ScriptContext, ScriptController};
use serde_json::{from_value, json};

/// Review two files at the same time, each in a child run.
fn review() -> ScriptController {
    script::controller(|ctx: ScriptContext| async move {
        if ctx.task()["file"].is_string() {
            // A child: its task is the `input` below.
            let notes = ctx.model("reviewer", ctx.task().clone()).await?;
            return ctx.success(notes);
        }
        let children = from_value(json!([
            {"key": "lexer", "input": {"file": "src/lexer.rs"}},
            {"key": "parser", "input": {"file": "src/parser.rs"}}
        ]));
        ctx.spawn(children.expect("a list of children")).await?;
        let ended = ctx.join(None).await?; // waits for both
        let notes: Vec<_> = ended.iter().map(|child| &child.output).collect();
        ctx.success(json!(notes))
    })
}
```

By default four children work at a time. `join` also returns their diffs and checks.

## What it does not do

- **No sandbox.** A tool runs in your process with your rights. The policy decides whether it runs, not what it does.
- **No live model.** The providers of [`reins-models`](../adapters/models/README.md) expect chat requests, not the short
  ones used here. They have not been run against the live APIs yet.
- **No undo.** A cancelled tool has a second to stop, so watch its `CancelToken`. What it did by then stays done.
- **No other processes or languages.** The [runtime](../runtime/README.md) adds those.

## More

- [Reference](../docs/reference/core.md): every operation, setting, limit and error, durability, child runs
- [Protocol](../protocol/README.md): the actions, events and errors that all languages share
- Tests: `cargo test -p reins-core`
