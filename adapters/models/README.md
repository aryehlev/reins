# reins-models

Model providers for agents written in Rust with [`reins-core`](../../core/README.md): Anthropic's API, any server with
an OpenAI-compatible chat API, a fallback from one model to another, and recordings that replay a run offline.

**Neither provider has been run against a live API yet.** The tests run them against a local server that answers in each
API's format.

## Install

Nothing is published to crates.io yet, so install from the repository. You need Rust 1.88+.

```sh
cargo add reins-models reins-core --git https://github.com/aryehlev/reins
cargo add tokio --features macros,rt-multi-thread
cargo add serde_json
```

If you use the `reins` crate, this crate is its module `reins::models`. From another language, you use the same
providers through the runtime: [model endpoints and keys](../../docs/reference/runtime.md#model-endpoints-and-keys).

## Use a model in an agent

An agent asks for a model by its *role*, a name you choose. This agent has one role, `assistant`, and a loop that calls
it once. Put your key in `ANTHROPIC_API_KEY` and replace `MODEL` with the name of a model.

```rust,no_run
use std::sync::Arc;

use reins_core::agent::{Agent, AgentConfig, Task};
use reins_core::script::{self, ScriptContext};
use reins_models::AnthropicProvider;
use serde_json::json;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let answer = script::controller(|ctx: ScriptContext| async move {
        let request = json!({"messages": [{"role": "user", "content": ctx.task()["task"]}]});
        let reply = ctx.model("assistant", request).await?;
        ctx.success(reply["text"].clone())
    });
    let model = AnthropicProvider::new().model("MODEL");
    let agent = Agent::new(AgentConfig {
        controller: Arc::new(answer),
        models: [("assistant".to_owned(), Arc::new(model) as _)].into(),
        max_steps: Some(4),
        ..AgentConfig::default()
    })?;
    let result = agent.start(Task::new("Say hello.")).await?.result().await?;
    println!("{:?} {:?} {:?}", result.status, result.output, result.error);
    Ok(())
}
```

For an agent that edits code, give the same provider to [`reins-coding`](../../coding/README.md).

## Keys and base URLs

Keys come from environment variables only. Your code names the variable, never the key.

| Provider | Key | Base URL |
|---|---|---|
| `AnthropicProvider` | `ANTHROPIC_API_KEY`, or a bearer token in `ANTHROPIC_AUTH_TOKEN` | `https://api.anthropic.com`, unless `ANTHROPIC_BASE_URL` is set |
| `OpenAiProvider` | none, unless you name a variable with `.api_key_env("NAME")` | you must set it with `.base_url(..)` |

Both providers have `.api_key_env(..)` and `.base_url(..)`. The key is sent to the base URL only: a redirect fails the
call. If the key turns up in an error or an answer, it is replaced by `[redacted]`.

## Use an OpenAI-compatible server

Use this in place of `AnthropicProvider` above. The server must offer the streaming Chat Completions API.

```rust
use reins_models::OpenAiProvider;

fn local_model() -> OpenAiProvider {
    OpenAiProvider::new()
        .base_url("http://127.0.0.1:8000/v1")
        .model("MODEL")
}
```

## Fall back to another model

A router gives a role a first model and the ones to try when it fails or runs out of time. Call this on the
configuration before `Agent::new`, and leave the role out of `models`.

```rust
use reins_core::agent::AgentConfig;
use reins_models::{Binding, Router, Target};
use serde_json::json;

fn add_models(config: &mut AgentConfig) -> Result<(), Box<dyn std::error::Error>> {
    let local = Target::new("openai")
        .model("MODEL")
        .option("base_url", json!("http://127.0.0.1:8000/v1"));
    let assistant = Binding::new("anthropic").model("MODEL").fallback(local);
    Router::builtin().bind("assistant", assistant).apply_to(config)?;
    Ok(())
}
```

## Record a run and replay it offline

Wrap a provider to append each finished call to a file. Later, use the file as the provider: the same requests get the
same answers, without a network or a key.

```rust
use std::{error::Error, sync::Arc};

use reins_core::model::ModelProvider;
use reins_models::{AnthropicProvider, RecordingProvider, ReplayProvider};

fn model(record: bool) -> Result<Arc<dyn ModelProvider>, Box<dyn Error>> {
    if record {
        let live = Arc::new(AnthropicProvider::new().model("MODEL"));
        return Ok(Arc::new(RecordingProvider::to_file(live, "run.jsonl")?));
    }
    Ok(Arc::new(ReplayProvider::from_file("run.jsonl")?))
}
```

Use the same role in both runs. A request that was not recorded fails. Recordings hold your prompts and the answers in
plain text.

## What a call does

- **Streams.** The answer arrives in pieces, which you can watch as `model.delta` events. The loop gets it whole.
- **Retries.** A lost connection, a rate limit or a server error is tried again up to twice, but not after the first
  piece has arrived.
- **Counts.** `usage` has the tokens. It has `cost_usd` only for models with a known price: the built-in table covers
  Anthropic models, and `.price(..)` adds or corrects one.
- **May use a second Anthropic model.** For some models the API is asked to answer a refused request with another model.
  Both attempts are billed. Turn it off with `.option("fallbacks", json!(false))`.

## Limits

- Not supported: OpenAI's Responses API, Azure deployment URLs, a server's own native API, and audio.
- `temperature` is not sent to Anthropic, whose API refuses it.
- An answer from Anthropic may have up to 64,000 tokens unless the request sets `max_tokens`.

## More

- [Reference](../../docs/reference/models.md): every option, error and price, images, PDFs, structured answers, and how
  requests and answers are mapped to each API.
- Run the tests with `cargo test -p reins-models`. They need no key and no network.
