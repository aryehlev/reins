# reins-coding

A ready-made coding agent for Rust programs. You give it a project, a task and a model. It edits a copy of the project,
runs your checks, repairs what fails, and hands you a diff. A second, read-only agent reviews changes.

This is the place to start if you use Reins from Rust. To write your own loop, see [`core/`](../core/README.md).

## Add it to your project

You need Rust 1.89+. Install the crate `reins` from the repository; this package is its module `reins::coding`. Nothing
is published yet: `reins` on crates.io is another project.

```sh
cargo add reins --git https://github.com/aryehlev/reins
cargo add tokio --features macros,rt-multi-thread
cargo add serde_json tempfile
```

## A first agent

This function makes a project's failing tests pass. The program is asked before each write, and here it always agrees.

```rust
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
```

To see it run without an API key, start the example in a clone of the repository. A scripted model repairs a small
crate whose `add()` subtracts:

```sh
cargo run --example quickstart
```

```text
check:   cargo.test failed (exit 101; 1 failed, 0 ignored, 0 passed) in 0.2 s
approve: workspace.apply_patch ['src/lib.rs']
check:   cargo.test passed (exit 0; 0 failed, 0 ignored, 1 passed) in 0.1 s
result:  completed
```

## Use a live model

Set `ANTHROPIC_API_KEY` and add this below the code above, with the name of a model for `MODEL` and the absolute path of
your project:

```rust
use reins::models::AnthropicProvider;

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let model = AnthropicProvider::new().model("MODEL"); // the key comes from ANTHROPIC_API_KEY
    fix_tests(Path::new("/path/to/project"), Arc::new(model)).await
}
```

For a server with an OpenAI-compatible API, make the model like this:

```rust
use reins::models::OpenAiProvider;

let model = OpenAiProvider::new()
    .base_url("http://127.0.0.1:8000/v1")
    .api_key_env("MY_SERVER_KEY") // leave this out if the server needs no key
    .model("MODEL");
```

## Choose the checks

A *check* is a command that must pass before a run can complete. Common ones are found in the project, such as
`cargo.test`, `go.test` and `python.test`. Add your own with a profile (`model` and `copies` are those of the first
agent):

```rust
use reins::tools::CheckProfile;

let agent = CodingAgent::builder(model, copies)
    .profile(CheckProfile::new("docs", &["cargo", "doc", "--no-deps"]))
    .detect(true) // keep the checks found in the project, such as cargo.test
    .verify(require(["cargo.test", "docs"]))
    .build()
    .await?;
```

`.verify(Verify::detected_tests())` requires whatever tests the project has. If none are found, or without `.verify`, a
run completes unchecked.

## Choose what needs approval

The *policy* decides whether a tool call is allowed, denied, or `defer`red to your program. For each effect of a call,
the first rule that matches counts. Without a policy, everything is allowed. The checks need `exec`.

```rust
let policy = serde_json::from_value(json!({
    "default": "deny",
    "rules": [
        {"effect": "fs.read", "decision": "allow"},
        {"effect": "exec", "decision": "allow"},
        {"effect": "fs.write", "paths": ["src/**"], "decision": "allow"},
        {"effect": "fs.write", "decision": "defer"},
    ],
}))?;
```

Pass it to the builder with `.policy(AgentPolicy::Rules(policy))`. To decide in code instead, use `FnPolicy`
([reference](../docs/reference/coding.md)).

## Review a change

`ReviewAgent`, also in `reins::coding`, can only read. Apply the diff first, because its findings name lines of the
files as they are now.

```rust
let state = tempfile::tempdir()?;
let reviewer = ReviewAgent::builder(model, state.path()).build().await?;
let task = Task {
    input: json!({"changes": diff.text()}),
    ..Task::new("Review this change.")
};
let result = reviewer.start(task, project).await?.result().await?;
match result.output {
    Some(review) => Ok(review), // {"summary": ..., "findings": [...], "unverified": [...]}
    None => Err(format!("no review: {:?}", result.error).into()),
}
```

## Give the model your rules

`RepoContext` shows the model a map of the project and its rules files, `AGENTS.md`, `CLAUDE.md` and `.reins/rules.md`.

```rust
use reins::coding::RepoContext;

let agent = CodingAgent::builder(model, copies)
    .context(Arc::new(RepoContext::new()))
    .repair(Repair::new().instructions("Never change a public function's signature."))
    .build()
    .await?;
```

## Find code with a language server

By default the model finds code by searching for text. If you have a language server for the project, such as
rust-analyzer or gopls, the model can also ask it for definitions, uses and errors. See
[`reins-lsp`](../adapters/lsp/README.md); add its tools to the builder with `.tool(..)`.

## Use the loop in an agent of your own

`Repair` also works with tools and workspaces that you choose. The [tools crate](../adapters/tools/README.md) shows how
to make them; `policy` is an `AgentPolicy`, as above. `Agent` and `AgentConfig` are in `reins::core::agent`, and
`EffectClass` is in `reins::protocol::common`.

```rust
let mut config = AgentConfig {
    models: [("coder".to_owned(), model)].into(),
    tools,
    workspaces: Some(workspaces),
    policy,
    grants: vec![EffectClass::FsRead, EffectClass::FsWrite, EffectClass::Exec],
    ..AgentConfig::default()
};
Repair::new()
    .verify(require(["parity"])) // the tool `parity` must report that it passed
    .configure(&mut config)?;
let agent = Agent::new(config)?;
```

## Common options

| `Repair::new()` | Default | Meaning |
|---|---|---|
| `.max_repairs(n)` | 2 | Attempts after the first one |
| `.max_turns(n)` | 30 | Model calls per attempt |
| `.max_tokens(n)` | 16000 | Longest reply of the model |
| `.max_denials(n)` | 2 | Denied tool calls after which the run stops |

## Good to know

- **No sandbox by default.** Checks run code that the model wrote, as your user. The
  [tools crate](../adapters/tools/README.md) has a sandbox for Linux; pass it with `.executor(..)`.
- **No cost limit.** The builder limits only steps. For tokens, cost or time, set `budget` in an `AgentConfig`.
- **Runs end with the program**, unless you pass a [store on disk](../adapters/sqlite/README.md) with `.store(..)` and
  keep the directory of the copies.
- **Text only.** The model gets no images.
- **Not tried live.** The loop has not been run against a live model API yet.

## More

- [Reference](../docs/reference/coding.md): every option, how the loop and the reviewer decide, and how runs fail
- [Models](../adapters/models/README.md), [engine](../core/README.md), [protocol](../protocol/README.md)
- Tests: `cargo test -p reins-coding`, and `cargo test -p reins --test quickstart` for the code on this page
