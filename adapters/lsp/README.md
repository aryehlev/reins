# reins-lsp

A language server is the program that gives an editor "go to definition". With this package the model in a Reins agent
can ask one too: where a name is defined, where it is used, which names a file has, and what is wrong in it.

A text search finds every place with the same letters. A language server knows which of them mean the same thing. Its
answers are about the files as they are now, also right after the agent has changed them.

## Install a language server

Reins does not include one. Install the ones for your languages. Each program must be on your `PATH`.

| Language | Install it with | Reins starts |
|---|---|---|
| Rust | `rustup component add rust-analyzer rust-src` | `rust-analyzer` |
| Go | `go install golang.org/x/tools/gopls@latest` | `gopls` |
| Python | `npm install -g pyright` | `pyright-langserver --stdio` |
| TypeScript, JavaScript | `npm install -g typescript-language-server typescript@5` | `typescript-language-server --stdio` |

Do not take TypeScript 7: this server needs `tsserver.js`, which version 7 does not have.

## Use it from Python, Go or TypeScript

First set up Reins for [Python](../../bindings/python/README.md), [Go](../../bindings/go/README.md) or
[TypeScript](../../bindings/typescript/README.md). Then name the language servers in a file, here `settings.json`:

```json
{"lsp": {"servers": {"rust": {"preset": "rust-analyzer"}, "python": {"preset": "pyright"}}}}
```

`rust` and `python` are names that you choose. The other two presets are `gopls` and `typescript-language-server`.

This Python program answers a question about your project:

```python
import reins
from reins import coding, tools

CODE = [tools.CODE_DEFINITION, tools.CODE_REFERENCES, tools.CODE_SYMBOLS, tools.CODE_DIAGNOSTICS]


async def ask(project: str, model: reins.ModelBinding, question: str) -> None:
    chosen = tools.builtin(tools.READ, tools.SEARCH, *CODE)
    grants = tools.grants(chosen)  # fs.read and exec
    agent = reins.Agent(
        model=model,
        tools=chosen,
        loop=coding.repair(),
        policy=reins.static_policy(reins.ALLOW),  # without a policy, every tool call is denied
        grants=grants,
        runtime_options={"settings": "settings.json"},
    )
    async with agent:
        run = await agent.start(reins.Task(question, workspace=reins.local(project, *grants)))
        result = await run.wait()
        print(result.status, result.error or result.output["summary"])
```

`project` is the path of your project. [Choose a model](../../bindings/python/README.md#choose-a-model) says what to
give as `model`. Go and TypeScript have the same tools in `tools`. Give them the settings file like this:

- Go, in `reins.Config`: `Runtime: reins.Options{Args: []string{"--settings", "settings.json"}}`
- TypeScript, in the options of `new Agent`: `runtime: { settings: "settings.json" }`

## Use it from Rust

You need Rust 1.89 or newer. The crates are not on crates.io yet, so take them from the repository:

```sh
cargo add reins-lsp reins-tools reins-core reins-protocol --git https://github.com/aryehlev/reins
cargo add serde_json && cargo add tokio --features macros,rt-multi-thread
```

[This small project](examples/shapes/src/lib.rs) has two methods named `area`: one of `Circle`, and one of `Square` on
line 11. Where is `area` of `Square` used?

```rust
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
```

In a clone of this repository, `cargo run -p reins-lsp --example find_uses` runs it. In a real program, also give
the executor a [launcher](../../docs/reference/tools.md#the-launcher): it ends the servers when your program is killed.

## What the tools answer

| Tool | The model gives | The answer has |
|---|---|---|
| `code.definition` | `path`, `line`, `symbol` | Where the name on this line is defined |
| `code.references` | `path`, `line`, `symbol` | Where the thing with this name is used and defined |
| `code.symbols` | `path` or `query` | The names that a file defines, or all names that contain a text |
| `code.diagnostics` | `path`, or nothing | The errors and warnings in a file, or in the whole project. For a proof use a [check](../../docs/reference/tools.md#checks). |

`line` counts from 1, and `symbol` is the name on that line. The Rust example gets this answer (`revision` is shortened
here):

```json
{
  "locations": [
    {"path": "src/lib.rs", "line": 11, "column": 12, "text": "pub fn area(&self) -> f64 {"},
    {"path": "src/main.rs", "line": 5, "column": 44, "text": "println!(\"the square: {}\", Square(2.0).area());"}
  ],
  "also_in": [{"path": "src/lib.rs", "lines": [5]}, {"path": "src/main.rs", "lines": [4]}],
  "complete": true, "revision": "rev_9d6e6c48..."
}
```

- **`complete`** is `true` when the server has read the project and nothing is known to be missing. Otherwise a `note`
  says what is wrong and what to do.
- **`also_in`** has other lines with this name. Here they are about the circle. They can also be comments, or uses that
  the server does not see, such as a call on a Python value without a type. Look at them before you rename or remove
  something, also when `complete` is `true`.

## Other servers

Servers for C++, Ruby, Zig and others need their command and their files in place of `preset`:

```json
{"command": ["zls"], "files": {"zig": "zig"}}
```

Their answers always have `complete: false`, because Reins cannot know when such a server has read everything. Some lack
a tool, and some write a cache that you should add to `.gitignore`. The reference lists
[what was tried](../../docs/reference/lsp.md#other-servers).

## If it does not work

The model gets these messages. You find them in the events of the run.

| What you see | What helps |
|---|---|
| `... is not installed` | Its directory must be on the `PATH` with which your program runs. `go install` writes to `~/go/bin`. |
| `policy denied ...` | Give the agent a policy that allows the tool. |
| `the grants do not cover exec` | Grant `exec`, to the agent and to the workspace. The tools need it because a language server can run code of your project, such as a build script. |
| `... cannot be started` | Run the command by hand, in the project. A healthy server waits until you press Ctrl-C. A broken one ends and says why. [The log](../../docs/reference/lsp.md#the-log) has that text too. If the project has a `rust-toolchain.toml`, go to its directory and run the `rustup` command from the first table there. |
| `... is still loading the project` | Ask again, or raise [`wait_ms`](../../docs/reference/lsp.md#options). |
| `... reports a problem` | Often a dependency is missing, because Reins starts the servers for Rust and Go offline. Run `cargo fetch` or `go mod download`, or [allow downloads](../../docs/reference/lsp.md#dependencies). |
| Empty answers, or an error at every import | The server lacks files. A disposable copy has no files that Git ignores, such as `node_modules`: [copy them too](../../docs/reference/tools.md#options), or use a `local` workspace as above. For C++ it can be `compile_commands.json`. |

## Limits

- **No sandbox.** A server has your permissions. Do not use one on code that you do not trust.
- **Memory.** `rust-analyzer` takes 3 to 4 GB for this repository, and each disposable copy of a project has a server
  of its own. At most four servers run at once. A server ends after 10 minutes without a question.
- **Your system only.** Files for another system, tag or feature are not read. If one has the name, `complete` is
  `false`.
- **Reading only.** There is no renaming and no formatting.
- **Tested on Linux only**, with real servers. On Windows, servers from npm need
  [another command](../../docs/reference/lsp.md#windows).

The [reference](../../docs/reference/lsp.md) has every option, note and error, and says how to run the tests.
