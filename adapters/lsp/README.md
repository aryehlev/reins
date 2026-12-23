# reins-lsp

Let a Reins agent ask [language servers](https://microsoft.github.io/language-server-protocol/) about code: where a
name is defined, where it is used, which names there are, and what is wrong in a file. An answer is about the files as
they are now, also right after a patch, and it says when something may be missing.

## Install

Nothing is published to crates.io yet, so install from the repository. You need Rust 1.89+.

```sh
cargo add reins-lsp reins-tools reins-core reins-protocol --git https://github.com/aryehlev/reins
cargo add serde_json && cargo add tokio --features macros,rt-multi-thread
```

If you use the `reins` crate, turn on its feature `lsp`; this crate is then its module `reins::lsp`.

You install the language servers yourself. Each must be on your `PATH`:

| Language | Server | How to install it |
|---|---|---|
| Rust | `rust-analyzer` | `rustup component add rust-analyzer rust-src` |
| Go | `gopls` | `go install golang.org/x/tools/gopls@latest` |
| Python | `pyright` | `npm install -g pyright` |
| TypeScript, JavaScript | `typescript-language-server` | `npm install -g typescript-language-server typescript@5` |

## Find every use of a method

[This small project](examples/shapes/src/lib.rs) has two methods with the name `area`: one of `Circle`, one of
`Square`. A text search finds both. This program asks for the uses of the second one, on line 11:

```rust,no_run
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
```

In a clone of this repository, `cargo run -p reins-lsp --example find_uses` runs it. It needs `rust-analyzer`, and
prints this answer:

```json
{
  "locations": [
    {"path": "src/lib.rs", "line": 11, "column": 12, "text": "pub fn area(&self) -> f64 {"},
    {"path": "src/main.rs", "line": 5, "column": 44, "text": "println!(\"the square: {}\", Square(2.0).area());"}
  ],
  "complete": true,
  "revision": "rev_9d6e6c48..."
}
```

In a real program, give the executor a [launcher](../../docs/reference/tools.md#the-launcher). Without one, a server
keeps running when your program is killed.

## Ask with four tools

`servers.tools()` gives the agent these tools. They only read:

| Tool | Arguments | What it answers |
|---|---|---|
| `code.definition` | `path`, `line`, `symbol` | Where the name on this line is defined |
| `code.references` | `path`, `line`, `symbol` | Every use of this name, and its definition |
| `code.symbols` | `path` or `query` | The names that a file defines, or all names that contain a text |
| `code.diagnostics` | `path`, or nothing | The errors and warnings in a file, or in the whole workspace |

Lines count from 1, as `workspace.search` counts them. `symbol` is the name as it stands on the line.

**Look at `complete`.** `true` means that the server has read the project, and that nothing is known to be missing. When
it is `false`, something may be missing. `note` then says why and what to do, for example
`rust is still loading the project; use workspace.search now, or ask again later`. When there are more entries than
`limit`, the answer has `more: true`.

**Look at `also_in` before you rename or remove something**, also when `complete` is `true`. There `code.references`
names the files that contain the name although the server finds no use in them. Often that is a comment, or another
thing with the same name. But it can be a use that
[no server sees](../../docs/reference/lsp.md#complete-and-also_in).

Diagnostics are a quick hint for the model. They prove nothing: use a
[check](../../docs/reference/tools.md#checks) for that.

## Use it from another language

The Go, Python and TypeScript packages drive a program called the runtime, `reins-runtime`. List the servers in its
settings file, here `settings.json`. Runs may then use the four tools:

```json
{
  "lsp": {
    "servers": {
      "rust": {"preset": "rust-analyzer"},
      "python": {"preset": "pyright"}
    }
  }
}
```

Then give your agent the tools and the file. In Python:

```python
import reins
from reins import coding, tools

CODE = tools.builtin(tools.CODE_DEFINITION, tools.CODE_REFERENCES, tools.CODE_SYMBOLS, tools.CODE_DIAGNOSTICS)


async def ask(project: str, model: reins.ModelBinding, question: str) -> None:
    with_code = tools.combine(tools.builtin(tools.READ, tools.SEARCH), CODE)
    effects = tools.grants(with_code)  # fs.read and exec: a server is a program
    agent = reins.Agent(
        model=model,
        tools=with_code,
        loop=coding.repair(),
        policy=reins.static_policy(reins.ALLOW),  # without a policy, tools that need exec are denied
        grants=effects,
        runtime_options={"settings": "settings.json"},
    )
    async with agent:
        workspace = reins.disposable(project, *effects)
        run = await agent.start(reins.Task(question, workspace=workspace))
        print(await run.wait())
```

`project` is the path of your project. How to make `model` is in the
[Python README](../../bindings/python/README.md#choose-a-model).

The other languages do the same, and have the names of the tools in `tools` too. The file is given

- in Go, in `reins.Config`: `Runtime: reins.Options{Args: []string{"--settings", "settings.json"}}`;
- in TypeScript, in the options of `new Agent`: `runtime: { settings: "settings.json" }`.

More is in the [runtime reference](../../docs/reference/runtime.md#language-servers).

## Choose the servers

A `preset` is a server that Reins knows: how to start it, which files it reads, and how to tell that it has loaded the
project. There are four: `rust-analyzer`, `gopls`, `pyright` and `typescript-language-server`. You can change what a
preset says, for example the build tags for Go:

```json
{"preset": "gopls", "env": {"GOFLAGS": "-tags=integration"}}
```

For any other server, give its command and its files. Reins cannot know when such a server has loaded everything, so
its answers are never `complete`:

```json
{"command": ["zls"], "files": {"zig": "zig"}}
```

- It may lack some of the four tools. The answer then says so.
- It may keep a cache in your project, here `.zig-cache`. Put it in `.gitignore` first: else it counts as a change.

The reference has [the servers that were tried](../../docs/reference/lsp.md#other-servers), with what each needs.

A server starts with the first question about a directory. It stays for the next question, and ends after 10 minutes
without one. You can change these [options](../../docs/reference/lsp.md#options).

## Allow downloads

The presets for Rust and Go work offline. A dependency that is not on your computer is not downloaded. Names from it are
then not found, and the answer says so. Fetch the dependencies first, with `cargo fetch` or `go mod download`. Or let
the server do it, with [two variables](../../docs/reference/lsp.md#dependencies). The project needs its `Cargo.lock` or
`go.sum` for this.

## If it does not work

A tool answers `... cannot be started: ...` when the server does not start. What the server wrote is in the log: use
`LanguageServers::with_log`, or start the runtime with `--log`.

- **Run the command by hand**, in the project. A server that is well starts and waits without a word. End it with
  Ctrl-C.
- **It must speak over standard input and output.** Many servers need an argument for that, such as `--stdio` or
  `start`.
- **It gets few variables.** `PATH` and `HOME` are passed on, but not `GEM_HOME`, `JAVA_HOME` or the like. Name them:
  `"env": {"GEM_HOME": {"from": "GEM_HOME"}}`.
- **`did not answer initialize within ...`**: the first start may take long. Raise `init_ms`.
- **A server that ended three times soon after its start** is not started again for a minute. A new `LanguageServers`
  does not wait, nor does the runtime when you start it again.
- **Answers are empty.** The server may not have found the project. Many look for a file such as
  `compile_commands.json`.

## Limits

- **No sandbox.** A server is a program with your permissions, and it can run code of the project. `rust-analyzer`
  runs build scripts and macros. So the tools need the grant `exec`. Do not use them on code you do not trust.
- **Memory.** Each directory has its own server, and it can be large. For this repository, 217,000 lines of Rust,
  `rust-analyzer` used about 3 GB. At most four servers run at once, unless you set `max_running`.
- **Code that is not built.** Servers leave out files for another system, build tag or feature, and files that nothing
  includes. An answer that may miss something because of them is not `complete`, and names one.
- **Uses that no type shows.** A server follows types. It does not see a method call on a value without a type, as in
  Python, nor one in a function that is switched off, as with `#[cfg(windows)]` on Linux. The answer names in `also_in`
  the files where such a use may be.
- **Working copies.** Files that Git ignores, such as `node_modules`, are not in a disposable copy, so names from
  there are unknown in it. Set the workspace option
  [`copy_ignored`](../../docs/reference/tools.md#options) to copy them.
- **Long lists.** `gopls` finds at most 100 names for a `query`, the servers for Rust and TypeScript at most 1000. The
  answer is then not `complete`: ask with more of the name.
- **Other files.** Code outside the workspace, such as the standard library, is named with its path but not read.
- **Windows and macOS.** The tests with real servers run on Linux only. On Windows, npm installs servers as `.cmd`
  files, which Reins does not start: give [the command for Node.js](../../docs/reference/lsp.md#windows) instead.

## More

- [Language server reference](../../docs/reference/lsp.md): every option, preset, answer and error, and how long
  answers take.
- Tests: `cargo test -p reins-lsp`. They need no language server. The tests with the real ones are ignored unless you
  [ask for them](../../docs/reference/lsp.md#tests).
