# Reins

**Build your own coding agent, in any language.**

Reins is an engine for coding agents: programs in which a model reads a repository, edits it, runs the tests and
repairs what fails. It keeps the state of each run, checks every tool call against your policy, enforces budgets, and
lets a run finish only when the checks you require have passed. You bring the interface, the rules and, if you want
to, the loop that decides each next step.

It is a library, not an app. There is no terminal UI and it never prompts anyone: your program receives events and
answers them.

## See it run

You need Rust 1.89+ and Python 3.10+. No API key: the example uses a scripted model.

```sh
git clone https://github.com/aryehlev/reins && cd reins
cargo build -p reins-runtime
python3 examples/quickstart/quickstart.py
```

The example repairs a small Rust crate whose `add()` subtracts:

```text
check:   cargo.test failed (exit 101; 1 failed, 0 ignored, 0 passed) in 0.2 s
approve: workspace.apply_patch ['src/lib.rs']
check:   cargo.test passed (exit 0; 0 failed, 0 ignored, 1 passed) in 0.1 s
result:  completed
```

This is the agent behind it:

```python
import reins
from reins import coding, events, tools

async def fix_tests(project: str, model: reins.ModelBinding) -> None:
    effects = tools.grants(tools.editing())   # fs.read, fs.write, exec
    agent = reins.Agent(
        model=model,
        tools=tools.editing(),                # read, search, patch, git, run checks
        loop=coding.repair(max_repairs=2),    # the built-in loop
        verify=coding.require("cargo.test"),  # the run cannot complete unless this passes
        # Allow everything, but ask this program before a write.
        policy=reins.static_policy(reins.ALLOW, reins.PolicyRule(reins.DEFER, effect="fs.write")),
        grants=effects,
        max_steps=24,
    )
    async with agent:
        workspace = reins.disposable(project, *effects)  # the agent works on a copy
        run = await agent.start(reins.Task("Make the tests pass.", workspace=workspace))
        async for event in await run.subscribe():
            if isinstance(event, events.EvidenceRecorded):
                print("check:  ", event.evidence.summary)
            elif isinstance(event, events.ApprovalRequested):
                print("approve:", event.tool, event.paths)
                await run.resolve(event.id, reins.allow())
        result = await run.result()
        print("result: ", result.status)
        if result.status == reins.Status.COMPLETED:
            for change in result.diffs:       # empty when nothing had to change
                diff = await run.verified_diff(change)
                diff.apply_to(project)        # only now does your project change
        else:
            print("reason: ", result.error)
```

To use a live model, set `ANTHROPIC_API_KEY` and pass a model name:
`python3 examples/quickstart/quickstart.py MODEL`. For an OpenAI-compatible server, use `reins.openai(model, url)` and
[allow its address](bindings/python/README.md#choose-a-model).

For your own project, call `fix_tests` with its path, and require the
[check of its language](docs/reference/tools.md#checks), such as `python.test`: only a Rust project has `cargo.test`.

The same program in [Rust](examples/quickstart/main.rs), [Go](bindings/go/examples/quickstart/main.go) and
[TypeScript](bindings/typescript/examples/quickstart.ts).

## A harness that improves itself

[`examples/learner`](examples/learner/README.md) starts with a small agent that repairs projects. Then its own source
becomes the next project, and the goal is to repair more of the others:

```sh
python3 examples/learner/learn.py
```

```text
version 0 solves 1 of 4 projects, and 0 of 2 in the exam
round 1: version 0 works on itself
  how it works   Try up to three patches, and show the model why the last ones failed.
                 -> 2 of 4, now also roman, with +134% tokens
  what it knows  Say how slices treat bad bounds: models forget it.
                 -> 2 of 4, now also page, with +26% tokens
  merged         Take both: they are about different files.
                 -> 3 of 4, now also page and roman, with +124% tokens
version 1 solves 3 of 4 projects, and 1 of 2 in the exam
```

Each version that solves more makes the next change; after round 2 it solves all of them. Its own word counts for
nothing: a version replaces the last one only after it was measured, it cannot touch the tests, and a change that names
a file or a function of one of the projects is refused. The ideas are from recent papers, most of them by Google, and
the example says which. It runs with a scripted model, so it shows how the machinery works, not how much a real model
would learn.

## What it does for you

- **Permission first.** Before each tool call runs, your policy allows it, denies it, or asks your program. An approval
  covers exactly what was shown: if a file it touches changes in the meantime, the approval is void.
- **"Done" means checked.** A check result counts only for the exact revision it ran on, so an edit after the last
  test run cannot slip through.
- **Your checkout stays clean.** The agent can work on a copy. You get a diff that is verified against your files
  before anything is written.
- **Runs survive crashes.** With the SQLite store and a fixed state directory, another process can pick up a run where
  it stopped, or answer an approval days later.
- **Budgets.** Set a cap on steps, tokens, cost or time, and a run that reaches it stops.
- **Everything is on record.** Each run has an ordered event log that a client can reconnect to at any point.
- **Work can be split up.** A run can start child runs, wait for them and merge their diffs.
- **It can look up code like an editor.** With a [language server](adapters/lsp/README.md), the model can ask where a
  function is defined, where it is used, and what is wrong in a file.

## Write your own loop

The built-in loop uses only the public API, so you can replace it with your own, written as ordinary code. This one
ports a Go package to Rust in up to three attempts, and gives each mismatch back to the model. `capture_go` and
`parity` are tools you would write: one records what the Go program prints, the other compares the Rust program with it.

```python
async def port_package(ctx: reins.ScriptContext, package: str) -> reins.Outcome:
    baseline = await ctx.tool("capture_go", package=package)
    feedback = None
    for attempt in range(3):
        patch = await ctx.model("editor").propose_patch(package=package, baseline=baseline, feedback=feedback)
        async with ctx.workspace.trial(patch) as trial:
            report = await trial.tool("parity", baseline=baseline)
            await ctx.emit("parity.checked", report.summary)
            if report.passed:
                return ctx.success(diff=trial.diff, evidence=report)
            feedback = report.smallest_mismatch
    return ctx.blocked(reason="parity_failed", evidence=feedback)
```

The runtime records the result of every step and replays the function from the top to continue, so read files, the
network and the clock through tools, not in the function itself. A complete version that runs offline, with the loop in
Go and the two tools in Python, is in [`examples/port`](examples/port/README.md).

## How it fits together

```text
your program ─────── runtime ─────── controller     decides the next step
 interface,           state, policy,
 approvals            budgets, log ── adapters       models, tools, MCP servers
```

The runtime is a Rust library, and also a process, `reins-runtime`, that speaks JSON over pipes or HTTP. Controllers,
tools and models can run in processes of their own, called workers, so one run can mix languages.

| Language | Start here |
|---|---|
| Rust | [`coding/`](coding/README.md) for a ready-made agent, [`core/`](core/README.md) for the engine |
| Go 1.24+ | [`bindings/go`](bindings/go/README.md) |
| Python 3.10+ | [`bindings/python`](bindings/python/README.md) |
| TypeScript, Node 22.18+ | [`bindings/typescript`](bindings/typescript/README.md) |
| Anything else | The [protocol](protocol/README.md). [`examples/raw`](examples/raw/README.md) does it in Ruby and in `sh` with `curl`. |

## Use it in a project

Nothing is published to a package registry yet, so install from this repository. **The packages called `reins` on
crates.io and PyPI are other projects.**

```sh
# the runtime, needed by every language except Rust
cargo install --locked --git https://github.com/aryehlev/reins reins-runtime

# Rust (add --features sqlite,mcp,lsp for the SQLite store, MCP servers and language servers)
cargo add reins --git https://github.com/aryehlev/reins
# Go
go get github.com/aryehlev/reins/bindings/go@main
# Python
pip install "reins @ git+https://github.com/aryehlev/reins#subdirectory=bindings/python"
# TypeScript: in your project, with this repository cloned into ./reins
(cd reins/bindings/typescript && npm ci && npm run build) && npm install ./reins/bindings/typescript
```

The `reins` crate holds the others as modules: where a guide says `reins_coding`, write `reins::coding`.

## Status

Version 0.1.0, not released. The API and the protocol may still change.

- The tests run on Linux, macOS and Windows, and all four languages pass the same
  [conformance suite](conformance/MATRIX.md).
- The Anthropic and OpenAI-compatible adapters are tested against local servers that imitate the APIs. They have not
  been run against the live APIs yet.
- Commands run as your user, not in a sandbox, unless you turn the sandbox on, and it exists on Linux only
  ([isolation settings](docs/reference/runtime.md#isolation-and-limits)). Windows has no CPU, memory or file limits
  for commands, and macOS no memory limit.
- The HTTP endpoint listens on the local machine only. Put a TLS proxy in front of it for anything else.

## Documentation

Each package has a README to start with, and a reference page with every setting, limit and error:

| | Start | Reference |
|---|---|---|
| The runtime | [`runtime/`](runtime/README.md) | [settings, HTTP, workers, isolation](docs/reference/runtime.md) |
| The engine | [`core/`](core/README.md) | [core](docs/reference/core.md) |
| The ready-made coding agent | [`coding/`](coding/README.md) | [coding](docs/reference/coding.md) |
| Languages | [Go](bindings/go/README.md), [Python](bindings/python/README.md), [TypeScript](bindings/typescript/README.md) | [Go](docs/reference/go.md), [Python](docs/reference/python.md), [TypeScript](docs/reference/typescript.md) |
| Models | [`adapters/models/`](adapters/models/README.md) | [models](docs/reference/models.md) |
| Tools and workspaces | [`adapters/tools/`](adapters/tools/README.md) | [tools](docs/reference/tools.md) |
| SQLite store | [`adapters/sqlite/`](adapters/sqlite/README.md) | [SQLite](docs/reference/sqlite.md) |
| MCP servers | [`adapters/mcp/`](adapters/mcp/README.md) | [MCP](docs/reference/mcp.md) |
| Language servers | [`adapters/lsp/`](adapters/lsp/README.md) | [language servers](docs/reference/lsp.md) |

The [protocol](protocol/README.md) is specified in full, with [schemas](protocol/schema), [fixtures](protocol/fixtures)
and an [OpenAPI description](protocol/openapi.yaml). There are also [benchmarks](docs/benchmarks.md).

## Working on Reins

```sh
cargo test --workspace
(cd bindings/go && go test ./...)
(cd bindings/python && python3 -m pytest)
(cd bindings/typescript && npm ci && npm test)
python3 protocol/tools/validate.py      # schemas, fixtures and the examples in the specification
```

Each of the four suites needs Rust, Go, Python with `pytest`, and Node.js, because they all run workers in the other
languages. `validate.py` needs `jsonschema`. For releases see [docs/releasing.md](docs/releasing.md).

## Licence

[Apache License 2.0](LICENSE)
