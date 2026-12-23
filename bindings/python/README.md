# Reins for Python

Build a coding agent into your Python program. The agent works on a copy of a project, runs your checks, asks your
program before a risky step, and returns a diff that you can verify and apply.

The package drives the Reins runtime, a separate program named `reins-runtime`, which it starts for you or reaches
over HTTP. It needs Python 3.10 or later and has no third-party dependencies.

## Install

Nothing is published yet: **`reins` on PyPI is another project.** Install the runtime (this needs a Rust toolchain)
and the package from the repository:

```sh
cargo install --locked --git https://github.com/aryehlev/reins reins-runtime
pip install "reins @ git+https://github.com/aryehlev/reins#subdirectory=bindings/python"
```

The package starts the `reins-runtime` it finds on your `PATH`. To use another one, set `REINS_RUNTIME` to its path or
pass `runtime=` to `reins.Agent`.

## Quick start

The repository has a complete example: a scripted model repairs a small Rust project whose test fails. It needs no key
and no network:

```sh
git clone https://github.com/aryehlev/reins && cd reins
cargo build -p reins-runtime
python3 examples/quickstart/quickstart.py
```

It prints these steps, and then the repaired file:

```text
check:   cargo.test failed (exit 101; 1 failed, 0 ignored, 0 passed) in 0.2 s
approve: workspace.apply_patch ['src/lib.rs']
check:   cargo.test passed (exit 0; 0 failed, 0 ignored, 1 passed) in 0.1 s
result:  completed
```

This is its agent:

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

The *loop* decides each next step, the *policy* says which tool calls may run, and `grants` lists the kinds of side
effect a run may have at all.

Try it on your own project with `asyncio.run(fix_tests("path/to/project", reins.anthropic("MODEL")))`. Only a Rust
project has the check `cargo.test`; without it the run fails with "blocked: the check cargo.test cannot run". In a
project with a `pyproject.toml`, for example, require `python.test` instead, which runs `pytest`. The
[list of checks](https://github.com/aryehlev/reins/blob/main/docs/reference/tools.md#checks) has the other languages,
and the files by which a check is found.

The examples below use the same imports, `from reins import aio`, and modules of the standard library.

## Choose a model

The runtime calls the model provider. It reads the key from its own environment, which is that of your program unless
you change it. Keys never appear in a run's configuration, events or result.

**Anthropic.** The runtime reads `ANTHROPIC_API_KEY`. Nothing has to be allowed first:

```python
agent = reins.Agent(model=reins.anthropic("MODEL"), loop=coding.repair())
```

**An OpenAI-compatible server.** You must allow its address, and name the environment variable whose key may be sent
there. Here `url` is the base address, such as `https://llm.example.com/v1`, and the key is in `LLM_KEY`:

```python
agent = reins.Agent(
    model=reins.ModelBinding("openai", "MODEL", {"base_url": url, "api_key_env": "LLM_KEY"}),
    runtime_options={"allow_endpoint_keys": {"LLM_KEY": url}},  # LLM_KEY may be sent to this address
    loop=coding.repair(),
)
```

For a server without a key, use `reins.openai("MODEL", url)` and `runtime_options={"allow_endpoints": [url]}`.

**Your own.** A function of your program answers. Pass `model=reins.served_model("mine", my_model)`:

```python
async def my_model(call: reins.ModelCall, delta) -> reins.ChatOutput:
    chat = call.chat()  # the system prompt, the messages and the tools on offer
    return reins.ChatOutput(text=f"I was asked: {chat.messages[-1].text}")
```

Details: [models and keys](https://github.com/aryehlev/reins/blob/main/docs/reference/python.md#models-and-keys),
[a model of your own that calls tools](https://github.com/aryehlev/reins/blob/main/docs/reference/python.md#controllers-models-and-policies)

## Follow and steer a run

A run writes every step to a log of numbered events. When the policy wants an approval, or a loop asks a question, it
waits for your answer. This function follows a run to its end:

```python
async def follow(run: reins.Run, after: int = 0) -> reins.RunResult:
    async for event in await run.subscribe(after):  # 0: from the first event
        if isinstance(event, events.ApprovalRequested):
            print(event.seq, "approve", event.tool, event.paths)
            ok = event.paths == ["app.py"]
            await run.resolve(event.id, reins.allow() if ok else reins.deny(reason="Change only app.py."))
        elif isinstance(event, events.InputRequested):
            answer = await asyncio.to_thread(input, event.prompt)
            await run.resolve(event.id, reins.value(answer))
        elif isinstance(event, events.ToolCompleted):
            print(event.seq, "done", event.tool)
    return await run.result()
```

- **Reconnect:** `follow(run, seq)` goes on after event `seq`. `await agent.run(run_id)` finds a run by its `run.id`.
  From 0 you see every request again. A request takes one answer: the same one again is refused with
  `already_resolved`, another one with `request_not_pending`.
- **Stop:** `await run.cancel(reason="The user pressed stop.")`. Cancelling an `await` stops the waiting, not the run.
- **Send a message:** `await run.signal({"note": "Keep the public API."})` reaches only a loop that reads messages.
  The built-in loops and the script loops below refuse it with `unsupported_capability`.

A program without asyncio uses `reins.Client`, which has the same operations as ordinary calls. Here `config` is
`agent.run_config()`:

```python
with reins.Client() as client:  # starts the runtime
    run = client.start(task, config).run
    for event in client.subscribe(run):
        if isinstance(event, events.ApprovalRequested):
            client.resolve(run, event.id, reins.allow())
    result = client.result(run)
```

Details: [operations](https://github.com/aryehlev/reins/blob/main/docs/reference/python.md#host-operations)

## Add your own tool

A tool is a function that the loop, or the model through the loop, can call. It runs in your program. It can return
evidence: a named check that passed or failed.

```python
@reins.tool("todos", description="List the Python files that contain TODO.",
            effects=[reins.Effect.FS_READ], idempotent=True)
def todos(call: reins.ToolCall, progress) -> reins.ToolResult:
    root = Path(call.workspace.root)
    files = [path.relative_to(root).as_posix() for path in sorted(root.rglob("*.py"))
             if "TODO" in path.read_text("utf-8")]
    return reins.ToolResult({"files": files}, [reins.Evidence("todos", passed=not files)])
```

Add it to the built-in tools. Requiring its evidence makes it a check that the agent must pass. `model` is one of the
bindings above:

```python
tool_set = tools.combine(tools.editing(), tools.host(todos))
agent = reins.Agent(
    model=model,
    tools=tool_set,
    loop=coding.repair(),
    verify=coding.require("todos"),  # completed only when `todos` passes
    policy=reins.static_policy(reins.ALLOW),
    grants=tools.grants(tool_set),
)
```

The loop runs the tool. For the model to call it too, name it in the loop's option `offer_tools`, with every other tool
that the model needs: this list replaces the
[default one](https://github.com/aryehlev/reins/blob/main/docs/reference/coding.md#options-of-the-loop).

The model can also ask a language server where a name is defined and used:
[how to set it up](https://github.com/aryehlev/reins/blob/main/adapters/lsp/README.md#use-it-from-python-go-or-typescript).

Details: [tools](https://github.com/aryehlev/reins/blob/main/docs/reference/python.md#tools)

## Write your own loop

A loop decides what happens next. Write it as ordinary code: each `await` on `ctx` is a step that the runtime carries
out and records.

```python
PATCH = {"type": "object", "properties": {"patch": {"type": "string"}},
         "required": ["patch"], "additionalProperties": False}


async def remove_todos(ctx: reins.ScriptContext, task: str) -> reins.Outcome:
    for attempt in range(3):
        found = await ctx.tool("todos")
        if not found.files:
            return ctx.success(attempts=attempt)
        for path in found.files:
            file = await ctx.tool(tools.READ, path=path)
            question = {"task": task, "path": path, "content": file.content}
            answer = await ctx.structured("coder", "unified_diff", question, PATCH)
            await ctx.tool(tools.APPLY_PATCH, patch=answer.patch)
    return ctx.blocked(reason="todos_left")


loop = reins.host_loop("remove_todos", reins.Script(remove_todos))
```

Pass it to the agent as `loop=loop`. `"coder"` is the role that `model=` fills.

**The one rule:** after every step the function runs again from the top, and the steps already taken return their
recorded answers. So `await` nothing but `ctx`, and let a tool read files, the network, the clock and random numbers.
`ctx` can also ask the user, try a patch on a copy, and start child runs.

Details: [script loops](https://github.com/aryehlev/reins/blob/main/docs/reference/python.md#script-loops)

## Keep runs across restarts

Runs live in memory unless you give the agent a store and a state directory. `directory` must exist, and survive the
restart:

```python
agent = reins.Agent(
    store=reins.sqlite_store(f"{directory}/runs.db"),     # the log and the state of every run
    runtime_options={"state_dir": f"{directory}/state"},  # the copies of projects that agents work on
    model=model,
    tools=tools.editing(),
    loop=coding.repair(),
    policy=reins.static_policy(reins.ALLOW, reins.PolicyRule(reins.DEFER, effect="fs.write")),
    grants=tools.grants(tools.editing()),
)
```

After a restart, build the same agent and resume the run by its ID. `after` is the number of the last event that was
handled:

```python
async with agent:
    run = await agent.run(run_id)
    await run.resume()
    result = await follow(run, after)
```

Details: [stores](https://github.com/aryehlev/reins/blob/main/docs/reference/python.md#stores-and-recovery)

## Run code in a worker

A worker is a process of yours that the runtime starts for a run. It can serve tools, loops and models. This one
serves a tool:

```python
import ast
from pathlib import Path

import reins
from reins import worker


@reins.tool("syntax", description="Parse every Python file.", effects=[reins.Effect.FS_READ], idempotent=True)
def syntax(call, progress):
    root = Path(call.workspace.root)
    errors = []
    for path in sorted(root.rglob("*.py")):
        try:
            ast.parse(path.read_text("utf-8"))
        except SyntaxError as error:
            errors.append(f"{path.relative_to(root)}:{error.lineno}: {error.msg}")
    return reins.ToolResult({"errors": errors}, [reins.Evidence("syntax", passed=not errors)])


if __name__ == "__main__":
    worker.serve(tools=[syntax], name="checks")
```

An agent uses it with these `tools=` and `grants=`. `script` is the path of that file:

```python
checks = reins.Worker(command=[sys.executable, script])
tool_set = tools.combine(tools.editing(), tools.worker("checks", checks, "syntax"))
effects = tools.grants(tools.editing())  # `syntax` needs fs.read, which is among them
```

A worker does not inherit your environment variables: name what it needs in `env`.

Details: [workers](https://github.com/aryehlev/reins/blob/main/docs/reference/python.md#workers)

## Connect over HTTP

One runtime can serve several programs through an
[HTTP endpoint](https://github.com/aryehlev/reins/blob/main/docs/reference/runtime.md#http-endpoint).
Whoever runs it gives you its address, `url`, and a file with a token:

```python
token = Path(token_file).read_text().strip()
async with await aio.connect_http(url, token, worker="app") as client:
    agent = reins.Agent(client=client, model=model, loop=coding.repair())
    run = await agent.start(task)
    result = await run.wait(timeout=600)
```

`worker="app"` is the name under which your program serves its own tools, loops and models. The token must be allowed
to use that name.

Details: [HTTP](https://github.com/aryehlev/reins/blob/main/docs/reference/python.md#http)

## Handle errors

A refused operation raises `reins.Error`, with a `code` and `data`. A run that fails raises nothing: its result has
the status `failed` and an `error`. A diff, for example, does not apply to a project that changed meanwhile:

```python
def apply(diff: reins.VerifiedDiff, project: str) -> bool:
    try:
        diff.apply_to(project)
    except reins.Error as error:
        if error.code != reins.Code.STALE_REVISION:
            raise
        print("Changed since the run started:", error.data["paths"])
        return False
    return True
```

Details: [errors](https://github.com/aryehlev/reins/blob/main/docs/reference/python.md#errors)

## Limits

- Not released: the API may change. The Anthropic and OpenAI-compatible adapters have not run against the live APIs.
- Without `policy=`, every tool call is denied. A tool also needs its effects in `grants=` and in the workspace.
- `reins.disposable` works on a copy. `reins.local` lets the agent change your directory itself.
- Commands and checks run as your user, without a
  [sandbox](https://github.com/aryehlev/reins/blob/main/docs/reference/runtime.md#isolation-and-limits), unless the
  runtime's settings turn it on (Linux only). Nothing contains a tool that runs in your program.
- After a crash, a tool declared `idempotent` may run again. Declare it only when that is safe.
- `run.wait()` also returns when the run waits for your answer. Check `result.status`.
- `connect_http` accepts plain `http://` only for the local machine, and it does not use a proxy.

## More

- [Reference of this package](https://github.com/aryehlev/reins/blob/main/docs/reference/python.md): every operation,
  option, error and bound
- [Runtime](https://github.com/aryehlev/reins/blob/main/runtime/README.md) and its
  [settings](https://github.com/aryehlev/reins/blob/main/docs/reference/runtime.md#settings)
- [Built-in tools and checks](https://github.com/aryehlev/reins/blob/main/docs/reference/tools.md)
- [Built-in loops](https://github.com/aryehlev/reins/blob/main/docs/reference/coding.md)
- [Protocol](https://github.com/aryehlev/reins/blob/main/protocol/README.md)

The tests run offline. They build the runtime with `cargo`, unless `REINS_RUNTIME` names one, and some run programs in
the other languages ([what they need](https://github.com/aryehlev/reins/blob/main/docs/reference/python.md#tests)):

```sh
cd bindings/python && python3 -m pytest -q
```
