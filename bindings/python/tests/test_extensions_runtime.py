"""Protocol revision 1.4 end to end against the real runtime, over a pipe and over HTTP (the client then serves as
the remote worker ``py-host``): per-controller capability sets and run information, provide (over HTTP the remote
worker's second announcement) with deferred items and ``serve``, context builders and observers the host serves,
artifacts of host-served tools with media and structured requests, trials that discard their fork on exit, and the
worker SDK serving a controller, a tool, a model, a context builder and an observer as a process worker over a pipe
and as a remote worker over HTTP. The Python twin of bindings/go/phase4_test.go."""

from __future__ import annotations

import asyncio
import base64
import json
import os
import subprocess
import sys
import time
from contextlib import asynccontextmanager
from pathlib import Path
from typing import Any, AsyncIterator

import pytest

import reins
from reins import aio, tools, worker
from reins.events import ToolCompleted

from conftest import TERMINATED, TESTS, run
from test_http import Logs, start_http

TRANSPORTS = ["pipes", "http"]
SRC = str(TESTS.parent / "src")
SERVED_WORKER = TESTS / "workers" / "served_worker.py"
#: A PNG of one pixel.
PIXEL_BASE64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR42mP438AAAAQBAYD718vxAAAAAElFTkSuQmCC"
PIXEL = base64.b64decode(PIXEL_BASE64)
C = reins.Capability


@asynccontextmanager
async def serving(transport: str, runtime: str, tmp_path: Path, **options: Any) -> AsyncIterator[aio.Client]:
    """A client that serves what ``options`` serve: over a pipe, or over HTTP as the remote worker ``py-host``."""
    if transport == "pipes":
        client = await aio.connect(runtime, logger=lambda text: None, **options)
        try:
            yield client
        finally:
            await client.close()
        return
    server = start_http(runtime, tmp_path)
    logs = Logs()
    try:
        client = await aio.connect_http(server.endpoint, server.tokens["host"], logger=logs, worker="py-host", **options)
        try:
            yield client
        finally:
            await client.close()
        logs.check(server)
    finally:
        server.close()


class Asker:
    """Asks for input, then finishes with what ``finish`` makes of the decide request with the response."""

    def __init__(self, capabilities: list[str], finish: Any):
        self.capabilities = capabilities
        self._finish = finish

    async def decide(self, call: reins.DecideCall) -> reins.Decision:
        if call.event.type == "start":
            return reins.Decision(reins.ask_input("Steer?"))
        return reins.Decision(reins.finish(self._finish(call)))


@reins.tool("note", description="Records a note.", input_schema={"type": "object"}, idempotent=True)
async def note(call: reins.ToolCall, progress: Any) -> reins.ToolResult:
    return reins.ToolResult({"noted": call.args})


def completed(result: reins.RunResult) -> Any:
    assert result.status == reins.Status.COMPLETED, result
    return result.output


@pytest.mark.parametrize("transport", TRANSPORTS)
def test_each_controller_has_its_own_capabilities_and_run_information(runtime: str, tmp_path: Path, transport: str) -> None:
    """G3 and run_info: each controller's runs are governed by base ∪ (declared ∩ the connection's); one that
    declares run_info sees the run information, one that does not sees none, and a signal to the run of a
    controller that does not declare signal is unsupported_capability."""
    steer = Asker(
        [C.INPUT, C.SIGNAL, C.RUN_INFO],
        lambda call: {
            "signals": [signal.input for signal in call.signals],
            "tools": call.run_info.tool_names(),
            "options": call.run_info.options,
        },
    )
    plain = Asker([C.INPUT], lambda call: {"run_info": call.run_info is not None, "signals": len(call.signals)})

    async def main() -> None:
        offered = [C.MODEL, C.TOOL, C.FINISH, C.FAIL, C.INPUT, C.SIGNAL, C.RUN_INFO, C.PROVIDE]
        async with serving(transport, runtime, tmp_path, capabilities=offered,
                           controllers={"steer": steer, "plain": plain}, tools=[note]) as client:
            assert client.controller_capabilities("plain") == ["model", "tool", "finish", "fail", "input"]
            assert {C.SIGNAL, C.RUN_INFO} <= set(client.controller_capabilities("steer"))
            for name in ("steer", "plain"):
                config = reins.RunConfig(
                    controller=reins.ControllerSpec(kind="host", name=name, options={"attempts": 2}),
                    tools=["note"],
                    policy=reins.static_policy(reins.ALLOW),
                )
                await client.start(reins.Task(), config, run=name)
                waiting = await client.wait(name, 30)
                assert waiting.status == reins.Status.AWAITING_INPUT and len(waiting.pending) == 1, waiting
                if name == "steer":
                    await client.signal(name, "left")
                else:
                    with pytest.raises(reins.Error) as refused:
                        await client.signal(name, "left")
                    assert refused.value.code == reins.Code.UNSUPPORTED_CAPABILITY
                    assert refused.value.data_str("capability") == C.SIGNAL
                await client.resolve(name, waiting.pending[0].id, reins.value(True))
            assert completed(await client.wait("steer", 30)) == {"signals": ["left"], "tools": ["note"], "options": {"attempts": 2}}
            assert completed(await client.wait("plain", 30)) == {"run_info": False, "signals": 0}

    run(main(), timeout=120)


@pytest.mark.parametrize("transport", TRANSPORTS)
def test_provide_adds_and_withdraws_what_the_host_serves(runtime: str, tmp_path: Path, transport: str) -> None:
    """G2: a deferred tool is unknown until a provide names it; serve adds a controller after the connection is
    made; a withdrawn tool makes the configuration that names it invalid; an agent given the client provides its
    loop's controller. Over HTTP each change is a new announcement of the remote worker."""

    @reins.tool("added", description="Added later.", input_schema={"type": "object"}, idempotent=True)
    async def added(call: reins.ToolCall, progress: Any) -> reins.ToolResult:
        return reins.ToolResult({"added": True})

    async def late(ctx: reins.ScriptContext) -> reins.Outcome:
        result = await ctx.tool("added", {})
        return ctx.success(result.value)

    def finisher(call: reins.DecideCall) -> reins.Decision:
        return reins.Decision(reins.finish({"echo": call.input}))

    config = reins.RunConfig(controller=reins.hosted("late"), tools=["added"], policy=reins.static_policy(reins.ALLOW))

    async def main() -> None:
        async with serving(transport, runtime, tmp_path, tools=[note, added], deferred={"tools": ["added"]}) as client:
            assert client.can_serve
            with pytest.raises(reins.Error) as unknown:
                await client.start(reins.Task(), config, run="before")
            assert unknown.value.code == reins.Code.VALIDATION_FAILED
            names = await client.serve(controllers={"late": reins.Script(late)})
            assert names.controllers == ["late"] and names.tools == ["note"], names
            names = await client.provide(client.provision_for({"tools": ["added"]}))
            assert names.tools == ["added", "note"], names
            assert completed(await client.wait((await client.start(reins.Task(), config, run="after")).run, 30)) == {"added": True}
            with pytest.raises(reins.Error) as unserved:
                client.provision_for({"tools": ["never"]})
            assert unserved.value.code == reins.Code.NOT_FOUND
            names = await client.provide(None, reins.Withdrawal(tools=["added"]))
            assert names.tools == ["note"], names
            with pytest.raises(reins.Error) as withdrawn:
                await client.start(reins.Task(), config, run="withdrawn")
            assert withdrawn.value.code == reins.Code.VALIDATION_FAILED
            agent = reins.Agent(client=client, loop=reins.host_loop("finisher", finisher))
            started = await agent.start(reins.Task(goal="echo"))
            assert completed(await started.wait(30)) == {"echo": {"task": "echo"}}
            await agent.close()
            assert not client.closed

    run(main(), timeout=120)


@pytest.mark.parametrize("transport", TRANSPORTS)
def test_a_served_context_builder_and_observer(runtime: str, tmp_path: Path, transport: str) -> None:
    """P8: a context builder the host serves assembles the input of a model call, and an observer the host serves
    receives the run's committed events, redacted."""
    builds: list[Any] = []
    observed: list[reins.Event] = []

    def builder(request: reins.ContextRequest) -> reins.ContextValue:
        builds.append((request.role, request.options, request.max_tokens))
        args = dict(request.args)
        args["messages"] = [{"role": "user", "content": "Notes: keep it short."}] + list(args["messages"])
        return reins.ContextValue.from_json({"args": args, "items": [{"source": "rule", "ref": "notes", "bytes": 21, "selected": True}]})

    async def observer(batch: reins.ObserverBatch) -> None:
        observed.extend(batch.events)

    async def coder(call: reins.ModelCall, delta: Any) -> Any:
        return {"text": call.args["messages"][0]["content"], "stop": "end"}

    async def ask(ctx: reins.ScriptContext) -> reins.Outcome:
        reply = await ctx.model("coder", {"messages": [{"role": "user", "content": "Summarize."}], "max_tokens": 64})
        return ctx.success(reply["text"])

    async def main() -> None:
        async with serving(transport, runtime, tmp_path, controllers={"ask": reins.Script(ask)}, models={"coder": coder},
                           context_builders={"notes": builder}, observers={"audit": observer}) as client:
            config = reins.RunConfig(
                controller=reins.hosted("ask"),
                models={"coder": reins.ModelBinding(provider="coder")},
                context=reins.ContextSettings(builder="notes", max_tokens=1000, options={"style": "short"}),
            )
            await client.start(reins.Task(), config, run="notes")
            assert completed(await client.wait("notes", 30)) == "Notes: keep it short."
            assert builds == [("coder", {"style": "short"}, 1000)]
            # Delivery to an observer is best effort and after the commit: wait for the end.
            deadline = time.monotonic() + 15
            while not any(event.type == "run.completed" for event in observed):
                assert time.monotonic() < deadline, [event.type for event in observed]
                await asyncio.sleep(0.05)
            end = next(event for event in observed if event.type == "run.completed")
            assert end.run == "notes" and "keep it short" not in json.dumps(end.raw)
            assert observed[0].type == "run.started"

    run(main(), timeout=120)


def test_a_runtime_started_with_recover_waits_for_what_the_handshake_provides(runtime: str, tmp_path: Path) -> None:
    """The capabilities a controller declares and the context builders follow hello in a provide (section 8.2). A
    new runtime that recovers a killed one's run takes them into account: the run goes on by itself, with its
    controller's capabilities and its context builder."""

    def builder(request: reins.ContextRequest) -> reins.ContextValue:
        args = dict(request.args)
        args["messages"] = [{"role": "user", "content": "Notes: keep it short."}] + list(args["messages"])
        return reins.ContextValue.from_json({"args": args, "items": []})

    async def coder(call: reins.ModelCall, delta: Any) -> Any:
        return {"text": call.args["messages"][0]["content"], "stop": "end"}

    class Plain:
        """Handles the base capabilities only, so hello cannot offer what the script needs."""

        capabilities = ("model", "tool", "finish", "fail")

        async def decide(self, request: Any) -> Any:
            raise AssertionError("no run uses this controller")

    async def ask(ctx: reins.ScriptContext) -> reins.Outcome:
        answer = await ctx.input("go on?")
        reply = await ctx.model("coder", {"messages": [{"role": "user", "content": "Summarize."}], "max_tokens": 64})
        return ctx.success([answer, reply["text"]])

    async def connect(recover: bool) -> aio.Client:
        return await aio.connect(
            runtime, controllers={"ask": reins.Script(ask), "plain": Plain()}, models={"coder": coder},
            context_builders={"notes": builder}, store=f"sqlite:{tmp_path / 'runs.db'}", state_dir=str(tmp_path / "state"),
            recover=recover, logger=lambda text: None,
        )

    async def main() -> None:
        config = reins.RunConfig(
            controller=reins.hosted("ask"),
            models={"coder": reins.ModelBinding(provider="coder")},
            context=reins.ContextSettings(builder="notes", max_tokens=1000),
        )
        first = await connect(False)
        try:
            await first.start(reins.Task(), config, run="r1")
            assert (await first.wait("r1", 30)).status == "awaiting_input"
        finally:
            await first.kill()
        second = await connect(True)
        try:
            # Nobody asks for the recovery: reading events does not recover a run.
            deadline = time.monotonic() + 15
            while "run.resumed" not in [event.type for event in (await second.events("r1", 0)).events]:
                assert time.monotonic() < deadline
                await asyncio.sleep(0.05)
            pending = (await second.result("r1")).pending[0]
            await second.resolve("r1", pending.id, reins.value("yes"))
            assert completed(await second.wait("r1", 30)) == ["yes", "Notes: keep it short."]
        finally:
            await second.close()

    run(main(), timeout=120)


@pytest.mark.parametrize("transport", TRANSPORTS)
def test_artifacts_media_and_structured_requests(runtime: str, tmp_path: Path, transport: str) -> None:
    """P1, S1 and rich content: a host-served tool puts an image as an artifact of its call (put_artifact over a
    pipe, the lease step artifact_put over HTTP) and reads it back; the script sends it to a model that declares
    the chat feature image, which receives it as base64; it asks a model that declares structured with
    ctx.structured, and one that does not with the tool convention; the run information carries the features."""
    requests: list[Any] = []

    @reins.tool("snapshot", description="Takes a picture.", input_schema={"type": "object"}, idempotent=True)
    async def snapshot(call: reins.ToolCall, progress: Any) -> reins.ToolResult:
        assert call.artifacts is not None
        ref = await call.artifacts.put_value("binary", PIXEL, "image/png")
        content, descriptor = await call.artifacts.read_all(ref.ref)
        with pytest.raises(reins.Error) as missing:
            await call.artifacts.read("sha256:" + "0" * 64)
        return reins.ToolResult({"image": ref.ref, "same": content == PIXEL, "bytes": descriptor.bytes,
                                 "missing": missing.value.code})

    class Vision:
        features = ["image"]

        async def call(self, call: reins.ModelCall, delta: Any) -> Any:
            requests.append(call.args)
            return {"text": "one pixel", "stop": "end"}

    class Planner:
        features = ["structured"]

        async def call(self, call: reins.ModelCall, delta: Any) -> Any:
            requests.append(call.args)
            return {"stop": "end", "structured": {"steps": ["read", "write"]}}

    async def plain(call: reins.ModelCall, delta: Any) -> Any:
        requests.append(call.args)
        return {"stop": "tool_calls", "tool_calls": [{"id": "c1", "name": "answer", "args": {"ok": True}}]}

    async def look(ctx: reins.ScriptContext) -> reins.Outcome:
        snap = (await ctx.tool("snapshot", {})).value
        seen = await ctx.model("eyes", {"messages": [{"role": "user", "content": [
            {"type": "text", "text": "What is in the image?"},
            {"type": "image", "source": {"type": "artifact", "ref": snap["image"]}},
        ]}], "max_tokens": 16})
        schema = {"type": "object", "properties": {"steps": {"type": "array"}}, "required": ["steps"]}
        plan = await ctx.structured("planner", "plan", {"goal": "port"}, schema)
        answer = await ctx.model("plain").answer(question="ok?")
        return ctx.success({**snap, "seen": seen["text"], "plan": plan, "answer": answer,
                            "eyes": ctx.features("eyes"), "plain": ctx.features("plain")})

    async def main() -> None:
        async with serving(transport, runtime, tmp_path, controllers={"look": reins.Script(look)}, tools=[snapshot],
                           models={"vision": Vision(), "planner": Planner(), "plain": plain}) as client:
            if transport == "pipes":
                assert C.ARTIFACTS in client.host_capabilities and C.PROVIDE in client.host_capabilities
            config = reins.RunConfig(
                controller=reins.hosted("look"),
                tools=["snapshot"],
                models={"eyes": reins.ModelBinding(provider="vision"), "planner": reins.ModelBinding(provider="planner"),
                        "plain": reins.ModelBinding(provider="plain")},
                policy=reins.static_policy(reins.ALLOW),
            )
            await client.start(reins.Task(), config, run="look")
            output = completed(await client.wait("look", 30))
            image = output.pop("image")
            assert output == {"same": True, "bytes": len(PIXEL), "missing": "not_found", "seen": "one pixel",
                              "plan": {"steps": ["read", "write"]}, "answer": {"ok": True}, "eyes": ["image"], "plain": []}
            content, descriptor = await client.read_artifact("look", image)
            assert content == PIXEL and descriptor.media_type == "image/png" and descriptor.kind == "binary"
            eyes, plan, ask = requests
            assert eyes["messages"][0]["content"][1] == {
                "type": "image", "source": {"type": "base64", "media_type": "image/png", "data": PIXEL_BASE64}}
            assert plan["structured"]["name"] == "plan"
            assert [tool["name"] for tool in ask["tools"]] == ["answer"]

    run(main(), timeout=120)


@pytest.mark.parametrize("transport", TRANSPORTS)
def test_a_trial_discards_its_fork_on_exit(runtime: str, tmp_path: Path, transport: str) -> None:
    """P7: a trial block that was not selected discards its fork when it ends, because the run information lists
    workspace.discard; without the tool in the run the fork stays (nothing is called)."""
    source = tmp_path / "source"
    source.mkdir()
    (source / "a.txt").write_text("a\n", newline="\n")

    async def trial(ctx: reins.ScriptContext) -> reins.Outcome:
        async with ctx.workspace.trial() as attempt:
            read = await attempt.tool(tools.READ, {"path": "a.txt"})
        return ctx.success({"fork": attempt.workspace, "read": read.value})

    async def main() -> None:
        async with serving(transport, runtime, tmp_path) as client:
            for name, chosen in (("with-discard", tools.builtin(tools.READ, tools.FORK, tools.DISCARD)),
                                 ("without-discard", tools.builtin(tools.READ, tools.FORK))):
                agent = reins.Agent(client=client, tools=chosen, loop=reins.host_loop(f"trial-{name}", reins.Script(trial)),
                                    policy=reins.static_policy(reins.ALLOW), grants=tools.grants(chosen))
                started = await agent.start(reins.Task(workspace=reins.disposable(str(source), reins.Effect.FS_READ,
                                                                                    reins.Effect.FS_WRITE)))
                output = completed(await started.wait(60))
                assert output["fork"] and "a" in json.dumps(output["read"]), output
                page = await client.events(started.id, limit=1000)
                called = [event.tool for event in page.events if isinstance(event, ToolCompleted)]
                expected = [tools.FORK, tools.READ] + ([tools.DISCARD] if name == "with-discard" else [])
                assert called == expected, (name, called)
                await agent.close()

    run(main(), timeout=180)


@pytest.mark.parametrize("transport", TRANSPORTS)
def test_the_worker_sdk_serves_extensions(runtime: str, tmp_path: Path, transport: str) -> None:
    """The worker SDK end to end: tests/workers/served_worker.py serves a controller that declares run_info and
    reads an artifact in its decide request, a tool that puts and reads an artifact of its call, a model that
    declares the chat feature image, a context builder and an observer; over a pipe as a process worker, over HTTP
    as the remote worker ``pyw`` (lease steps for the artifacts, the second announcement for what needs the worker
    capability provide). The observer sees the run end before the worker stops."""
    observed = tmp_path / "observed.jsonl"

    async def main(endpoint: str | None = None, token: str | None = None) -> Any:
        connect = (aio.connect(runtime, logger=lambda text: None) if endpoint is None
                   else aio.connect_http(endpoint, token, logger=lambda text: None))
        client = await connect
        try:
            pipe_worker = reins.Worker(command=[sys.executable, str(SERVED_WORKER)],
                                       env={"PYTHONPATH": SRC, "REINS_TEST_OBSERVED": str(observed)})
            config = reins.RunConfig(
                controller=reins.ControllerSpec(kind="worker", worker="pyw", name="look"),
                tools=["snap"],
                models={"eyes": reins.ModelBinding(provider="eyes")},
                context=reins.ContextSettings(builder="brief"),
                workers={"pyw": pipe_worker if endpoint is None else reins.Worker(kind="remote")},
                policy=reins.static_policy(reins.ALLOW),
            )
            await client.start(reins.Task(), config, run="served")
            output = completed(await client.wait("served", 60))
            content, descriptor = await client.read_artifact("served", output["image"])
            assert content == PIXEL and descriptor.media_type == "image/png"
            types = [event.type for event in (await client.events("served", limit=1000)).events]
            return output, types
        finally:
            await client.close()

    def check(output: Any, types: list[str]) -> None:
        assert output["seen"] == f"Brief.|image/png|{len(PIXEL)}", output
        assert output["features"] == ["image"] and output["read"] == 8, output
        assert output["put"] == reins.Code.CONFLICT, output
        assert "context.assembled" in types and types[-1] == "run.completed", types
        deadline = time.monotonic() + 15
        while True:
            batches = [json.loads(line) for line in observed.read_text().splitlines()] if observed.exists() else []
            seen = [kind for batch in batches for kind in batch["types"]]
            if "run.completed" in seen:
                break
            assert time.monotonic() < deadline, seen
            time.sleep(0.05)
        assert {batch["run"] for batch in batches} == {"served"} and seen[0] == "run.started", batches
        # Redacted: the observer never sees a payload such as the model's text.
        assert "Brief." not in json.dumps([batch["events"] for batch in batches])

    if transport == "pipes":
        check(*run(main(), timeout=120))
        return
    server = start_http(runtime, tmp_path)
    env = {
        **os.environ,
        "PYTHONPATH": SRC,
        "REINS_TEST_OBSERVED": str(observed),
        worker.URL_ENV: server.endpoint,
        worker.TOKEN_FILE_ENV: server.token_file("workers"),
        worker.WORKER_ENV: "pyw",
    }
    process = subprocess.Popen([sys.executable, str(SERVED_WORKER)], env=env, stdin=subprocess.DEVNULL,
                               stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    try:
        assert process.stdout is not None
        assert process.stdout.readline().rstrip() == b"ready"
        check(*run(main(server.endpoint, server.tokens["host"]), timeout=120))
        process.terminate()
        assert process.wait(15) == TERMINATED
    finally:
        if process.poll() is None:
            process.kill()
            process.wait()
        server.close()
