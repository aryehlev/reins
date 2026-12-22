"""The code of the package's reference page (``docs/reference/python.md``) that is not in ``readme_examples.py`` or in
``test_script.py``. ``test_readme.py`` checks that every Python block of the page is an excerpt of one of these files,
and runs this code against the real runtime."""

from __future__ import annotations

import reins
from reins import aio, coding, tools

from readme_examples import todos


# --- Served handlers -----------------------------------------------------------------------------------------


def lint_and_finish(call: reins.DecideCall) -> reins.Decision:
    if call.event.type == "start":
        return reins.Decision(reins.call_tool("lint", {"path": "app.py"}))
    notes = [signal.input for signal in call.signals]  # what the host sent since the last decision
    return reins.Decision(reins.finish({"lint": call.event.value, "notes": notes}))


@reins.tool(
    "lint",
    description="Lint one file.",
    input_schema={"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]},
    path_args=["/path"],
    effects=[reins.Effect.FS_READ],
    idempotent=True,
)
async def lint(call: reins.ToolCall, progress) -> reins.ToolResult:
    progress({"file": call.args["path"]})
    return reins.ToolResult({"warnings": 0}, [reins.Evidence("lint", passed=True)])


async def model(call: reins.ModelCall, delta) -> reins.ChatOutput:
    delta({"text": "All good."})
    return reins.ChatOutput(text="All good.", stop=reins.chat.STOP_END)


def gate(query: reins.PolicyQuery) -> reins.PolicyDecision:
    if query.tool == tools.APPLY_PATCH:
        return reins.policy_defer("patches need review")
    return reins.policy_allow()


# --- Host operations -----------------------------------------------------------------------------------------


async def drive(project: str) -> reins.RunResult:
    async with await aio.connect(
        controllers={"mine": lint_and_finish}, tools=[lint], policies={"gate": gate}
    ) as client:
        snapshot = await client.start(
            reins.Task("Lint it.", workspace=reins.disposable(project, reins.Effect.FS_READ)),
            reins.RunConfig(
                controller=reins.hosted("mine"),
                tools=["lint"],
                policy=reins.host_policy("gate"),
                grants=[reins.Effect.FS_READ],
            ),
        )
        page = await client.events(snapshot.run, 0, limit=100, wait=1.0)
        async with await client.subscribe(snapshot.run, page.next) as subscription:
            async for event in subscription:
                print(event.seq, event.type)
        result = await client.wait(snapshot.run, timeout=60)
    return result


async def drive_over_http(url: str, token: str, task: reins.Task) -> reins.RunResult:
    async with await aio.connect_http(
        url, token, worker="app", controllers={"mine": lint_and_finish}, tools=[lint]
    ) as client:
        config = reins.RunConfig(
            controller=reins.hosted("mine"),
            tools=["lint"],
            policy=reins.static_policy(reins.ALLOW),
            grants=[reins.Effect.FS_READ],
        )
        snapshot = await client.start(task, config)
        result = await client.wait(snapshot.run, timeout=60)
    return result


# --- Composing an agent --------------------------------------------------------------------------------------


def composed(directory: str, model: reins.ModelBinding) -> reins.Agent:
    tool_set = tools.combine(tools.editing(), tools.host(todos))
    agent = reins.Agent(
        model=model,
        context=coding.repo_context(max_entries=200, rules=["AGENTS.md"]),
        tools=tool_set,
        loop=coding.repair(max_repairs=2),  # or coding.repair(coding.max_repairs(2))
        verify=coding.require("todos"),
        policy=reins.static_policy(reins.ALLOW),
        grants=tools.grants(tool_set),
        store=reins.sqlite_store(f"{directory}/runs.db"),
        max_steps=24,
    )
    return agent


# --- Child runs ----------------------------------------------------------------------------------------------


async def port_all(ctx: reins.ScriptContext) -> reins.Outcome:
    await ctx.spawn([
        reins.ChildSpec("lexer", {"part": "lexer"}, controller="port_one"),
        reins.ChildSpec("parser", {"part": "parser"}, controller="port_one", grants=[]),
    ])
    results = await ctx.join()  # every child, in the order of the spawns
    return ctx.success(parts=[result.output for result in results])


async def port_one(ctx: reins.ScriptContext, part: str) -> reins.Outcome:
    return ctx.success(part=part)
