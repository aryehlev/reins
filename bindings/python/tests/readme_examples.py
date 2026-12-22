"""The code of the package's README. Every Python block of that page is an excerpt of this file, of
``workers/readme_worker.py`` or of ``examples/quickstart/quickstart.py``; ``test_readme.py`` checks that, and runs this
code against the real runtime with models that need no key and no network."""

from __future__ import annotations

import asyncio
import sys
from pathlib import Path

import reins
from reins import aio, coding, events, tools


# --- Choose a model ------------------------------------------------------------------------------------------


def anthropic_agent() -> reins.Agent:
    agent = reins.Agent(model=reins.anthropic("MODEL"), loop=coding.repair())
    return agent


def gateway_agent(url: str) -> reins.Agent:
    agent = reins.Agent(
        model=reins.ModelBinding("openai", "MODEL", {"base_url": url, "api_key_env": "LLM_KEY"}),
        runtime_options={"allow_endpoint_keys": {"LLM_KEY": url}},  # LLM_KEY may be sent to this address
        loop=coding.repair(),
    )
    return agent


async def my_model(call: reins.ModelCall, delta) -> reins.ChatOutput:
    chat = call.chat()  # the system prompt, the messages and the tools on offer
    return reins.ChatOutput(text=f"I was asked: {chat.messages[-1].text}")


def own_model_agent() -> reins.Agent:
    agent = reins.Agent(model=reins.served_model("mine", my_model), loop=coding.repair())
    return agent


# --- Follow and steer a run ----------------------------------------------------------------------------------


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


async def stop(run: reins.Run) -> None:
    await run.cancel(reason="The user pressed stop.")


def blocking(task: reins.Task, config: reins.RunConfig) -> reins.RunResult:
    with reins.Client() as client:  # starts the runtime
        run = client.start(task, config).run
        for event in client.subscribe(run):
            if isinstance(event, events.ApprovalRequested):
                client.resolve(run, event.id, reins.allow())
        result = client.result(run)
    return result


# --- Add your own tool ---------------------------------------------------------------------------------------


@reins.tool("todos", description="List the Python files that contain TODO.",
            effects=[reins.Effect.FS_READ], idempotent=True)
def todos(call: reins.ToolCall, progress) -> reins.ToolResult:
    root = Path(call.workspace.root)
    files = [path.relative_to(root).as_posix() for path in sorted(root.rglob("*.py"))
             if "TODO" in path.read_text("utf-8")]
    return reins.ToolResult({"files": files}, [reins.Evidence("todos", passed=not files)])


def todo_agent(model: reins.ModelBinding) -> reins.Agent:
    tool_set = tools.combine(tools.editing(), tools.host(todos))
    agent = reins.Agent(
        model=model,
        tools=tool_set,
        loop=coding.repair(),
        verify=coding.require("todos"),  # completed only when `todos` passes
        policy=reins.static_policy(reins.ALLOW),
        grants=tools.grants(tool_set),
    )
    return agent


# --- Write your own loop -------------------------------------------------------------------------------------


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


def script_agent(model: reins.ModelBinding) -> reins.Agent:
    tool_set = tools.combine(tools.editing(), tools.host(todos))
    return reins.Agent(model=model, tools=tool_set, loop=loop, policy=reins.static_policy(reins.ALLOW),
                       grants=tools.grants(tool_set))


# --- Keep runs across restarts -------------------------------------------------------------------------------


def durable_agent(directory: str, model: reins.ModelBinding) -> reins.Agent:
    agent = reins.Agent(
        store=reins.sqlite_store(f"{directory}/runs.db"),     # the log and the state of every run
        runtime_options={"state_dir": f"{directory}/state"},  # the copies of projects that agents work on
        model=model,
        tools=tools.editing(),
        loop=coding.repair(),
        policy=reins.static_policy(reins.ALLOW, reins.PolicyRule(reins.DEFER, effect="fs.write")),
        grants=tools.grants(tools.editing()),
    )
    return agent


async def pick_up(agent: reins.Agent, run_id: str, after: int) -> reins.RunResult:
    async with agent:
        run = await agent.run(run_id)
        await run.resume()
        result = await follow(run, after)
    return result


# --- Run code in a worker ------------------------------------------------------------------------------------


def with_worker(script: str) -> tuple[reins.ToolSet, list[str]]:
    checks = reins.Worker(command=[sys.executable, script])
    tool_set = tools.combine(tools.editing(), tools.worker("checks", checks, "syntax"))
    effects = tools.grants(tools.editing())  # `syntax` needs fs.read, which is among them
    return tool_set, effects


# --- Connect over HTTP ---------------------------------------------------------------------------------------


async def over_http(url: str, token_file: str, model: reins.ModelBinding, task: reins.Task) -> reins.RunResult:
    token = Path(token_file).read_text().strip()
    async with await aio.connect_http(url, token, worker="app") as client:
        agent = reins.Agent(client=client, model=model, loop=coding.repair())
        run = await agent.start(task)
        result = await run.wait(timeout=600)
    return result


# --- Handle errors -------------------------------------------------------------------------------------------


def apply(diff: reins.VerifiedDiff, project: str) -> bool:
    try:
        diff.apply_to(project)
    except reins.Error as error:
        if error.code != reins.Code.STALE_REVISION:
            raise
        print("Changed since the run started:", error.data["paths"])
        return False
    return True


async def resume_when_free(run: reins.Run) -> None:
    while True:
        try:
            await run.resume()
            return
        except reins.Error as error:
            wait = reins.retry_after(error)  # seconds; None unless another process owns the run
            if wait is None:
                raise
            await asyncio.sleep(wait)
