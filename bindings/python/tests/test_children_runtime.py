"""Child runs and MCP input of script controllers against the real runtime (sections 6.8.8, 6.8.9 and
10.11). A parent script spawns two script children that each ask the host for an input, joins them and
finishes with their answers, over a pipe and over HTTP; a second test kills the runtime while the parent
waits in its join and continues on a new runtime process on the same SQLite store, where the parent's
journal is replayed by a new script controller. The last test runs ctx.mcp_call against the runtime's
MCP wiring with the offline fixture server of reins-mcp. The Python twin of
bindings/go/children_test.go."""

from __future__ import annotations

import asyncio
import json
import shutil
import time
from contextlib import asynccontextmanager
from pathlib import Path
from typing import Any, AsyncIterator, Awaitable, Callable

import pytest

import reins
from reins import aio
from reins.events import ChildStarted, RunStarted, StepDecided, ToolCompleted, ToolFailed

from conftest import run
from test_http import Logs, start_http

FIXTURE = Path(__file__).resolve().parents[3] / "adapters" / "mcp" / "tests" / "fixtures" / "mcp_server.py"

PROMPTS = {"a": "first?", "b": "second?"}


async def asker(ctx: reins.ScriptContext) -> reins.Outcome:
    """Asks the host the prompt that is its task and finishes with {prompt, answer}."""
    prompt = ctx.task
    answer = await ctx.input(prompt)
    return ctx.success({"prompt": prompt, "answer": answer})


async def fan_out(ctx: reins.ScriptContext) -> reins.Outcome:
    """Spawns the children a and b (controller asker), joins every child and finishes with the run IDs the
    spawn returned and, by key, the run, status and output each join result carries."""
    spawned = await ctx.spawn([reins.ChildSpec(key=key, controller="asker", input=prompt) for key, prompt in PROMPTS.items()])
    joined = await ctx.join()
    return ctx.success(
        {
            "spawned": {child.key: child.run for child in spawned},
            "joined": {child.key: {"run": child.run, "status": child.status, "output": child.output} for child in joined},
        }
    )


def child_scripts() -> dict[str, Any]:
    """New controllers for each runtime process: the second one knows only what the journal holds."""
    return {"fan": reins.Script(fan_out), "asker": reins.Script(asker)}


def durable(dir: Path) -> dict[str, Any]:
    return {"store": f"sqlite:{dir / 'runs.db'}", "state_dir": str(dir / "state"), "lease_ms": 500}



@asynccontextmanager
async def pipe_host(runtime: str, tmp_path: Path) -> AsyncIterator[tuple[aio.Client, Callable[[], Awaitable[aio.Client]]]]:
    """A runtime over a pipe on a SQLite store; restart kills it and starts a new one on that store."""
    clients = [await aio.connect(runtime, controllers=child_scripts(), logger=lambda text: None, **durable(tmp_path))]

    async def restart() -> aio.Client:
        await clients[-1].kill()
        clients.append(await aio.connect(runtime, controllers=child_scripts(), logger=lambda text: None, **durable(tmp_path)))
        return clients[-1]

    try:
        yield clients[0], restart
    finally:
        for client in clients:
            await client.close()


@asynccontextmanager
async def http_host(runtime: str, tmp_path: Path) -> AsyncIterator[tuple[aio.Client, Callable[[], Awaitable[aio.Client]]]]:
    """A runtime over HTTP on a SQLite store; restart kills it and starts it again on the same address with
    --recover. The client reconnects and announces its controllers again."""
    store = durable(tmp_path)
    server = start_http(
        runtime,
        tmp_path,
        {"lease_ms": 1000, "heartbeat_ms": 200},
        ("--store", store["store"], "--state-dir", store["state_dir"], "--lease-ms", "500"),
    )
    logs = Logs()
    try:
        client = await aio.connect_http(
            server.endpoint, server.tokens["host"], logger=logs, worker="py-host", controllers=child_scripts(), reconnect_timeout=30
        )

        async def restart() -> aio.Client:
            await asyncio.to_thread(server.restart, "--recover")
            return client

        try:
            yield client, restart
        finally:
            await client.close()
        logs.check(server)
    finally:
        server.close()


HOSTS = {"pipes": pipe_host, "http": http_host}


async def child_of(client: aio.Client, parent: str, key: str) -> str:
    """The run ID of the child with key, from the parent's child.started event."""
    event = await await_event(client, parent, lambda event: isinstance(event, ChildStarted) and event.key == key)
    assert isinstance(event, ChildStarted)
    return event.child


async def await_event(client: aio.Client, run: str, match: Callable[[reins.Event], bool]) -> reins.Event:
    """Reads the durable events of run until one matches and returns it."""
    after = 0
    while True:
        page = await client.events(run, after, limit=1000, wait=1)
        for event in page.events:
            if match(event):
                return event
        assert not page.done, f"{run} ended without the event"
        after = page.next


async def await_input(client: aio.Client, child: str, prompt: str) -> str:
    """Waits until the child asks for its input and returns the request's ID."""
    waiting = await client.wait(child)
    assert waiting.status == reins.Status.AWAITING_INPUT and len(waiting.pending) == 1, waiting
    assert waiting.pending[0].kind == "input" and waiting.pending[0].prompt == prompt, waiting
    return waiting.pending[0].id


def check_fan_out(output: Any, children: dict[str, str], answers: dict[str, str]) -> None:
    """The spawn's and the join's run IDs are the children's, and each child completed with the host's
    answer."""
    assert set(output["spawned"]) == set(children) and set(output["joined"]) == set(children), output
    for key, child in children.items():
        joined = output["joined"][key]
        assert output["spawned"][key] == child and joined["run"] == child, output
        assert joined["status"] == "completed", output
        assert joined["output"] == {"prompt": PROMPTS[key], "answer": answers[key]}, output


async def resume_owned(client: aio.Client, run: str) -> None:
    """Resumes run, retrying while the killed process's lease holds it."""
    deadline = time.monotonic() + 30
    while True:
        try:
            await client.resume(run)
            return
        except reins.Error as error:
            owned = error.code == reins.Code.CONFLICT and (error.data or {}).get("reason") == "run_owned"
            if not owned or time.monotonic() > deadline:
                raise
        await asyncio.sleep(0.1)


@pytest.mark.parametrize("transport", sorted(HOSTS))
def test_a_script_spawns_and_joins_children(runtime: str, tmp_path: Path, transport: str) -> None:
    """With max_concurrency 1 the second child waits for a slot until the first ends, so the order is
    exact."""

    async def main() -> None:
        async with HOSTS[transport](runtime, tmp_path) as (client, _):
            assert client.has_capability(reins.Capability.CHILDREN), client.capabilities
            snapshot = await client.start(
                reins.Task(), reins.RunConfig(controller=reins.hosted("fan"), budget=reins.Budget(max_concurrency=1))
            )
            parent = snapshot.run
            a = await child_of(client, parent, "a")
            b = await child_of(client, parent, "b")
            assert len({a, b, parent}) == 3, (a, b, parent)
            request_a = await await_input(client, a, "first?")
            # b was created but waits for a slot: it has decided nothing and is still running.
            waiting_b = (await client.events(b)).events
            assert [event.type for event in waiting_b] == ["run.started"]
            started = waiting_b[0]
            assert isinstance(started, RunStarted) and started.parent == parent and started.controller == "asker", started
            result_b = await client.result(b)
            assert result_b.status == reins.Status.RUNNING and not result_b.pending, result_b
            waiting_parent = await client.result(parent)
            assert waiting_parent.status == reins.Status.RUNNING and not waiting_parent.pending, waiting_parent
            await client.resolve(a, request_a, reins.value("one"))
            request_b = await await_input(client, b, "second?")
            await client.resolve(b, request_b, reins.value("two"))
            result = await client.wait(parent)
            assert result.status == reins.Status.COMPLETED, result
            check_fan_out(result.output, {"a": a, "b": b}, {"a": "one", "b": "two"})
            events = (await client.events(parent, limit=1000)).events
            assert [event.type for event in events] == [
                "run.started",
                "step.decided",
                "child.started",
                "child.started",
                "step.decided",
                "child.finished",
                "child.finished",
                "step.decided",
                "run.completed",
            ]
            for child in (a, b):
                assert (await client.result(child)).status == reins.Status.COMPLETED

    run(main(), timeout=120)


@pytest.mark.parametrize("transport", sorted(HOSTS))
def test_child_runs_survive_a_restart(runtime: str, tmp_path: Path, transport: str) -> None:
    """The runtime is killed while the parent waits in its join and both children wait for inputs. A new
    runtime process on the same store continues the tree: each child was created once, and the parent's
    script, a new controller in the pipe case, replays its journal (the spawn entry) when the join ends."""

    async def main() -> None:
        async with HOSTS[transport](runtime, tmp_path) as (client, restart):
            snapshot = await client.start(
                reins.Task(), reins.RunConfig(controller=reins.hosted("fan"), budget=reins.Budget(max_concurrency=2))
            )
            parent = snapshot.run
            a = await child_of(client, parent, "a")
            b = await child_of(client, parent, "b")
            await await_event(client, parent, lambda event: isinstance(event, StepDecided) and event.action.type == "join")
            request_a = await await_input(client, a, "first?")
            request_b = await await_input(client, b, "second?")

            client = await restart()
            # Until the dead process's lease lapses a resume fails with run_owned.
            for each in (parent, a, b):
                await resume_owned(client, each)
            await client.resolve(a, request_a, reins.value("after"))
            await client.resolve(b, request_b, reins.value("restart"))
            result = await client.wait(parent)
            assert result.status == reins.Status.COMPLETED, result
            check_fan_out(result.output, {"a": a, "b": b}, {"a": "after", "b": "restart"})
            types = [event.type for event in (await client.events(parent, limit=1000)).events]
            assert types.count("child.started") == 2 and types.count("child.finished") == 2, types
            assert types.count("step.decided") == 3 and types[-1] == "run.completed", types

    run(main(), timeout=120)


def test_mcp_call_through_the_runtime(runtime: str, tmp_path: Path) -> None:
    """ctx.mcp_call against the runtime's MCP wiring (section 6.8.8): the fixture server's ask_name asks for
    a form elicitation, which the script turns into an input the host answers, and its summarize asks for
    sampling, which the script turns into a model action on the role of the settings, served by this host.
    Both answers reach the server through the companion tool mcp.fx."""
    python = shutil.which("python3")
    if python is None:
        pytest.skip("python3 is not installed: the MCP fixture server cannot run")
    settings = tmp_path / "settings.json"
    settings.write_text(
        json.dumps(
            {
                "mcp": {
                    "stop_ms": 500,
                    "servers": {
                        "fx": {
                            "command": [python, str(FIXTURE), "--input"],
                            "effects": [],
                            "elicitation": True,
                            "sampling": {"role": "helper"},
                        }
                    },
                }
            }
        )
    )
    asked: list[reins.ChatRequest] = []

    async def talker(call: reins.ModelCall, delta: Any) -> reins.ChatOutput:
        asked.append(call.chat())
        return reins.ChatOutput(text="Short.", stop=reins.chat.STOP_END)

    async def script(ctx: reins.ScriptContext) -> reins.Outcome:
        name = await ctx.mcp_call("fx", "ask_name", {})
        summary = await ctx.mcp_call("fx", "summarize", text="the text")
        return ctx.success({"name": name.value, "summary": summary.value})

    async def main() -> None:
        client = await aio.connect(
            runtime, settings=settings, controllers={"script": reins.Script(script)}, models={"talker": talker}, logger=lambda text: None
        )
        try:
            snapshot = await client.start(
                reins.Task(),
                reins.RunConfig(
                    controller=reins.hosted("script"),
                    tools=["mcp.fx.ask_name", "mcp.fx.summarize", "mcp.fx"],
                    models={"helper": reins.ModelBinding(provider="talker")},
                    grants=["net", "model"],
                    policy=reins.static_policy(reins.ALLOW),
                ),
            )
            waiting = await client.wait(snapshot.run)
            assert waiting.status == reins.Status.AWAITING_INPUT and len(waiting.pending) == 1, waiting
            assert waiting.pending[0].prompt == "The MCP server fx asks: What is your name?", waiting
            await client.resolve(snapshot.run, waiting.pending[0].id, reins.value({"action": "accept", "content": {"name": "Ada"}}))
            result = await client.wait(snapshot.run)
            assert result.status == reins.Status.COMPLETED, result
            assert [block["text"] for block in result.output["name"]["content"]] == ["hello Ada"], result.output
            [sampled] = result.output["summary"]["content"]
            assert json.loads(sampled["text"])["content"]["text"] == "Short.", result.output
            assert len(asked) == 1 and len(asked[0].messages) == 1, asked
            assert "Summarize: the text" in json.dumps(asked[0].messages[0].to_json()), asked
            events = (await client.events(snapshot.run, limit=1000)).events
            failed = [
                event
                for event in events
                if isinstance(event, ToolFailed)
                and event.tool.startswith("mcp.fx.")
                and event.error is not None
                and (event.error.data or {}).get("reason") == "input_required"
            ]
            companion = [event for event in events if isinstance(event, ToolCompleted) and event.tool == "mcp.fx"]
            assert len(failed) == 2 and len(companion) == 2, [event.type for event in events]
        finally:
            await client.close()

    run(main(), timeout=120)
