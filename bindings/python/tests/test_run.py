"""Runs against the real runtime with host-served controllers, tools, models and policies: a script
controller end to end, subscriptions, signals, cancellation, abandoned waits, the verification gate,
capability negotiation and concurrent runs."""

from __future__ import annotations

import asyncio
import os
import time
from pathlib import Path
from typing import Any

import pytest

import reins
from reins import aio
from reins.events import ApprovalRequested, CheckpointSaved, Custom, InputRequested, RunCancelled

from conftest import KILLED, Tracer, run


def finisher(call: reins.DecideCall) -> reins.Decision:
    return reins.Decision(reins.finish({"echo": call.input}))


async def asker(call: reins.DecideCall) -> reins.Decision:
    """Asks for input, then finishes with the answer."""
    if call.event.type == "start":
        return reins.Decision(reins.ask_input("anything?"))
    return reins.Decision(reins.finish(call.event.value))


async def connect(runtime: str, tracer: Tracer | None = None, **options: Any) -> aio.Client:
    options.setdefault("logger", lambda text: None)
    return await aio.connect(runtime, trace=tracer, **options)


def test_a_script_controller_with_host_tools_models_and_policy(runtime: str, tracer: Tracer, tmp_path: Path) -> None:
    async def main() -> None:
        subscribed = asyncio.Event()
        guarded_calls: list[dict[str, Any]] = []
        model_calls: list[reins.ModelCall] = []
        queries: list[reins.PolicyQuery] = []

        @reins.tool("lint", description="Lint.", effects=[reins.Effect.FS_READ], idempotent=True)
        async def lint(call: reins.ToolCall, progress: Any) -> reins.ToolResult:
            if call.workspace is None or call.workspace.grants != [reins.Effect.FS_READ]:
                raise reins.Error(reins.Code.INTERNAL, f"the call's workspace handle: {call.workspace}")
            await subscribed.wait()
            progress({"done": 1, "of": 2})
            progress({"done": 2, "of": 2})
            return reins.ToolResult({"warnings": 0}, [reins.Evidence("lint", True)])

        @reins.tool("guarded", description="Needs approval.", effects=[reins.Effect.FS_WRITE])
        def guarded(call: reins.ToolCall, progress: Any) -> reins.ToolResult:
            # A plain function: it runs in a thread.
            guarded_calls.append(call.args)
            return reins.ToolResult({"wrote": call.args["path"]})

        async def scripted(call: reins.ModelCall, delta: Any) -> reins.ChatOutput:
            model_calls.append(call)
            request = call.chat()
            delta({"text": "Hel"})
            delta({"text": "lo"})
            return reins.ChatOutput(
                text="Hello, " + request.messages[0].text,
                stop=reins.chat.STOP_END,
                usage=reins.ModelUsage(input_tokens=3, output_tokens=2),
            )

        def gate(query: reins.PolicyQuery) -> reins.PolicyDecision:
            queries.append(query)
            if query.tool == "guarded":
                return reins.policy_defer("writes need approval")
            return reins.policy_allow("read-only")

        async def script(ctx: reins.ScriptContext, task: str) -> reins.Outcome:
            ctx.emit("begin", {"task": task})
            linted = await ctx.tool("lint")
            reply = await ctx.model("coder", reins.ChatRequest(messages=[reins.chat.user_text(task)], max_tokens=64))
            wrote = await ctx.tool("guarded", path="a.txt")
            choice = await ctx.input("which ending?")
            await ctx.checkpoint("half")
            await ctx.emit("end")
            return ctx.success(
                lint=linted.value, evidence=len(linted.evidence or []), text=reply["text"], wrote=wrote.value, choice=choice
            )

        client = await connect(
            runtime,
            tracer,
            controllers={"script": reins.Script(script), "finisher": finisher},
            tools=[lint, guarded],
            models={"scripted": scripted},
            policies={"gate": gate},
        )
        try:
            # A served script narrows what this connection offers.
            # What the script handles and the runtime offers (run_info once the runtime lists it, revision 1.4).
            assert set(client.capabilities) == {name for name in reins.SCRIPT_CAPABILITIES if name in client.hello.capabilities}
            workspace = tmp_path / "ws"
            workspace.mkdir()
            snapshot = await client.start(
                reins.Task(goal="world", workspace=reins.disposable(str(workspace), reins.Effect.FS_READ, reins.Effect.FS_WRITE)),
                reins.RunConfig(
                    controller=reins.hosted("script"),
                    models={"coder": reins.ModelBinding(provider="scripted", model="m1")},
                    tools=["lint", "guarded"],
                    policy=reins.host_policy("gate"),
                    grants=[reins.Effect.FS_READ, reins.Effect.FS_WRITE],
                ),
            )
            subscription = await client.subscribe(snapshot.run)
            assert subscription.id and subscription.run == snapshot.run
            subscribed.set()
            approvals: list[str] = []
            inputs: list[str] = []
            events = []
            async for event in subscription:
                events.append(event)
                if isinstance(event, ApprovalRequested):
                    approvals.append(event.id)
                    assert event.tool == "guarded" and event.args == {"path": "a.txt"}
                    await client.resolve(snapshot.run, event.id, reins.allow(reason="looks fine"))
                elif isinstance(event, InputRequested):
                    inputs.append(event.id)
                    assert event.prompt == "which ending?"
                    waiting = await client.result(snapshot.run)
                    assert waiting.status == reins.Status.AWAITING_INPUT
                    assert [(item.kind, item.id) for item in waiting.pending] == [("input", event.id)]
                    await client.resolve(snapshot.run, event.id, reins.value("b"))
                    with pytest.raises(reins.Error) as again:
                        await client.resolve(snapshot.run, event.id, reins.value("b"))
                    assert again.value.code == reins.Code.ALREADY_RESOLVED
            assert subscription.ended and subscription.error is None
            assert len(approvals) == 1 and len(inputs) == 1
            types = [event.type for event in events]
            for wanted in ("tool.progress", "model.delta", "custom", "checkpoint.saved", "approval.resolved",
                           "input.resolved", "evidence.recorded", "run.completed"):
                assert wanted in types, (wanted, types)
            assert types.count("custom") == 2
            for event in events:
                assert event.is_ephemeral == (event.type in ("model.delta", "tool.progress")), event.raw
                if isinstance(event, Custom) and event.name == "begin":
                    assert event.data == {"task": "world"}
                if isinstance(event, CheckpointSaved):
                    assert event.label == "half"
            result = await client.result(snapshot.run)
            assert result.status == reins.Status.COMPLETED
            assert result.output == {
                "lint": {"warnings": 0}, "evidence": 1, "text": "Hello, world", "wrote": {"wrote": "a.txt"}, "choice": "b"
            }
            assert result.usage.input_tokens == 3 and result.usage.output_tokens == 2
            assert [(call.role, call.model, call.provider, call.run) for call in model_calls] == [("coder", "m1", "scripted", snapshot.run)]
            assert [query.tool for query in queries] == ["lint", "guarded"]
            assert queries[1].args_hash.startswith("sha256:") and queries[1].run == snapshot.run
            assert queries[1].effects == [reins.Effect.FS_WRITE] and guarded_calls == [{"path": "a.txt"}]
            # The durable log has every durable event the subscription saw, in order.
            durable = await client.events(snapshot.run, limit=1000)
            assert [event.type for event in durable.events] == [event.type for event in events if not event.is_ephemeral]
            page = await client.events(snapshot.run, limit=2)
            assert len(page.events) == 2 and not page.done and page.next == page.events[1].seq
            last = await client.events(snapshot.run, durable.next)
            assert last.events == [] and last.done and last.status == reins.Status.COMPLETED
            await subscription.close()
        finally:
            await client.close()
        tracer.check()

    run(main())


def test_path_args_bind_a_served_tools_paths(runtime: str, tracer: Tracer) -> None:
    """A served tool names the paths of a call with ``path_args`` (protocol 1.3): rules with paths match
    it, its approval requests carry the paths, and a path outside the workspace fails the call."""

    async def main() -> None:
        wrote: list[str] = []

        @reins.tool("docs.edit", description="Edit documents.", effects=[reins.Effect.NET], idempotent=True,
                    path_args=["/path", "/also"])
        def edit(call: reins.ToolCall, progress: Any) -> reins.ToolResult:
            wrote.append(call.args["path"])
            return reins.ToolResult({"ok": True})

        async def script(ctx: reins.ScriptContext, task: str) -> reins.Outcome:
            await ctx.tool("docs.edit", path="docs/a.md", also=["docs/b.md"])
            codes = []
            for args in ({"path": "docs/c.md", "also": ["src/main.py"]}, {"path": "docs/../../etc/passwd"}):
                try:
                    await ctx.tool("docs.edit", **args)
                    codes.append("ran")
                except reins.Error as error:
                    codes.append(error.code)
            return ctx.success(codes=codes)

        client = await connect(runtime, tracer, controllers={"script": reins.Script(script)}, tools=[edit])
        try:
            snapshot = await client.start(
                reins.Task(goal="edit"),
                reins.RunConfig(
                    controller=reins.hosted("script"),
                    tools=["docs.edit"],
                    policy=reins.static_policy(
                        reins.DENY,
                        reins.PolicyRule(tool="docs.edit", paths=["docs/**"], decision=reins.ALLOW),
                        reins.PolicyRule(tool="docs.edit", decision=reins.DEFER),
                    ),
                    grants=[reins.Effect.NET],
                ),
            )
            paths = []
            async for event in await client.subscribe(snapshot.run):
                if isinstance(event, ApprovalRequested):
                    paths.append(event.paths)
                    await client.resolve(snapshot.run, event.id, reins.deny())
            result = await client.result(snapshot.run)
            assert result.status == reins.Status.COMPLETED, result
            assert result.output == {"codes": [reins.Code.DENIED, reins.Code.VALIDATION_FAILED]}
            assert paths == [["docs/c.md", "src/main.py"]]
            assert wrote == ["docs/a.md"]
        finally:
            await client.close()
        tracer.check()

    run(main())


def test_subscriptions_close_and_abandon(runtime: str, tracer: Tracer) -> None:
    async def main() -> None:
        client = await connect(runtime, tracer, controllers={"asks": asker})
        try:
            snapshot = await client.start(reins.Task(), reins.RunConfig(controller=reins.hosted("asks")))
            waiting = await client.wait(snapshot.run)
            assert waiting.status == reins.Status.AWAITING_INPUT
            subscription = await client.subscribe(snapshot.run)
            got = []
            while len(got) < waiting.pending[0].seq:
                got.append(await asyncio.wait_for(subscription.__anext__(), 10))
            assert subscription.cursor == waiting.pending[0].seq
            await subscription.close()
            assert [event async for event in subscription] == []
            assert not subscription.ended
            # Unsubscribing again is harmless ({} or not_found); an unknown subscription is not_found.
            try:
                await client.unsubscribe(subscription.id)  # type: ignore[arg-type]
            except reins.Error as error:
                assert error.code == reins.Code.NOT_FOUND
            with pytest.raises(reins.Error) as unknown:
                await client.unsubscribe("sub_unknown")
            assert unknown.value.code == reins.Code.NOT_FOUND
            # A subscribe abandoned before its reply is unsubscribed when the reply arrives.
            with pytest.raises(asyncio.TimeoutError):
                await asyncio.wait_for(client.subscribe(snapshot.run), 0)
            await client.resolve(snapshot.run, waiting.pending[0].id, reins.value({"ok": True}))
            done = await client.wait(snapshot.run)
            assert done.status == reins.Status.COMPLETED and done.output == {"ok": True}
            # A subscription of a final run replays and ends.
            replay = await client.subscribe(snapshot.run)
            events = [event async for event in replay]
            assert replay.ended and events[-1].type == "run.completed"
            with pytest.raises(reins.Error) as missing:
                await client.subscribe("no-such-run")
            assert missing.value.code == reins.Code.NOT_FOUND
            # The abandoned subscribe was answered and unsubscribed: no subscription is left behind.
            for _ in range(100):
                if tracer.sent('"op":"unsubscribe"') and len(tracer.sent('"op":"unsubscribe"')) >= 2:
                    break
                await asyncio.sleep(0.02)
            assert len(tracer.sent('"op":"unsubscribe"')) >= 2
        finally:
            await client.close()
        tracer.check()

    run(main())


class Blocker:
    """A host tool that runs until it is cancelled."""

    def __init__(self) -> None:
        self.started = asyncio.Event()
        self.ended: list[str] = []
        self.spec = reins.ToolSpec(name="block", description="Blocks.")

    async def invoke(self, call: reins.ToolCall, progress: Any) -> Any:
        self.started.set()
        try:
            await asyncio.sleep(3600)
        except asyncio.CancelledError:
            self.ended.append("cancelled")
            raise
        return None


async def tool_then_finish(call: reins.DecideCall) -> reins.Decision:
    if call.event.type == "start":
        return reins.Decision(reins.call_tool("block"))
    return reins.Decision(reins.finish({"event": call.event.type, "signals": len(call.signals)}))


def test_signal_cancel_and_abandoned_waits(runtime: str, tracer: Tracer) -> None:
    async def main() -> None:
        block = Blocker()
        client = await connect(runtime, tracer, controllers={"tool-then-finish": tool_then_finish}, tools=[block])
        try:
            snapshot = await client.start(
                reins.Task(),
                reins.RunConfig(controller=reins.hosted("tool-then-finish"), tools=["block"], policy=reins.static_policy(reins.ALLOW)),
            )
            await asyncio.wait_for(block.started.wait(), 30)
            receipt = await client.signal(snapshot.run, {"note": "use tabs"})
            assert receipt.signal and receipt.seq > 0
            # A wait is bounded by its own wait: the result comes back still running.
            began = time.monotonic()
            running = await client.result(snapshot.run, wait=0.3)
            assert running.status == reins.Status.RUNNING and time.monotonic() - began < 10
            # Abandoning a wait (a timeout, a cancelled task) abandons the wait, not the run.
            began = time.monotonic()
            with pytest.raises(asyncio.TimeoutError):
                await asyncio.wait_for(client.result(snapshot.run, wait=30), 0.1)
            with pytest.raises(asyncio.TimeoutError):
                await asyncio.wait_for(client.wait(snapshot.run), 0.1)
            with pytest.raises(TimeoutError):
                await client.wait(snapshot.run, timeout=0.2)
            assert time.monotonic() - began < 10
            assert block.ended == []
            assert (await client.result(snapshot.run)).status == reins.Status.RUNNING
            # Cancel cancels the tool's handler and the run.
            await client.cancel(snapshot.run, reason="the user stopped it")
            for _ in range(500):
                if block.ended:
                    break
                await asyncio.sleep(0.01)
            assert block.ended == ["cancelled"]
            result = await client.wait(snapshot.run)
            assert result.status == reins.Status.CANCELLED
            events = (await client.events(snapshot.run)).events
            assert isinstance(events[-1], RunCancelled) and events[-1].reason == "the user stopped it"
            assert [event.type for event in events].count("signal.accepted") == 1
            again = await client.cancel(snapshot.run)
            assert again.status == reins.Status.CANCELLED
            with pytest.raises(reins.Error):
                await client.signal(snapshot.run, "late")
            # The reply to the cancelled invoke was never sent.
            assert not [line for line in tracer.sent('"value"') if '"block"' in line]
        finally:
            await client.close()
        tracer.check()

    run(main())


def test_signals_reach_the_controller(runtime: str, tracer: Tracer) -> None:
    got: list[reins.Signal] = []

    async def asks(call: reins.DecideCall) -> reins.Decision:
        got.extend(call.signals)
        if call.event.type == "start":
            return reins.Decision(reins.ask_input("go on?", {"type": "boolean"}))
        return reins.Decision(reins.finish({"signals": len(call.signals)}))

    async def main() -> None:
        client = await connect(runtime, tracer, controllers={"asks": asks})
        try:
            snapshot = await client.start(reins.Task(), reins.RunConfig(controller=reins.hosted("asks")))
            waiting = await client.wait(snapshot.run)
            assert waiting.status == reins.Status.AWAITING_INPUT and waiting.pending[0].prompt == "go on?"
            receipt = await client.signal(snapshot.run, {"note": "use tabs"})
            with pytest.raises(reins.Error):
                await client.resolve(snapshot.run, waiting.pending[0].id, reins.value("yes"))
            await client.resolve(snapshot.run, waiting.pending[0].id, reins.value(True, identity="tester"))
            assert (await client.wait(snapshot.run)).status == reins.Status.COMPLETED
            assert [(signal.id, signal.input) for signal in got] == [(receipt.signal, {"note": "use tabs"})]
        finally:
            await client.close()
        # Without the signal capability the runtime refuses signals for this host's controllers.
        limited = await connect(runtime, controllers={"asks": asks}, capabilities=["finish", "fail", "input"])
        try:
            assert not limited.has_capability(reins.Capability.SIGNAL)
            other = await limited.start(reins.Task(), reins.RunConfig(controller=reins.hosted("asks")))
            await limited.wait(other.run)
            with pytest.raises(reins.Error) as refused:
                await limited.signal(other.run, "x")
            assert refused.value.code == reins.Code.UNSUPPORTED_CAPABILITY
        finally:
            await limited.close()
        tracer.check()

    run(main())


def test_concurrent_runs_on_one_connection(runtime: str, tracer: Tracer) -> None:
    async def one(client: aio.Client, i: int) -> None:
        controller = "asker" if i % 2 else "finisher"
        snapshot = await client.start(reins.Task(input={"i": i}), reins.RunConfig(controller=reins.hosted(controller)))
        async with await client.subscribe(snapshot.run) as subscription:
            result = await client.wait(snapshot.run)
            if result.status == reins.Status.AWAITING_INPUT:
                await client.resolve(snapshot.run, result.pending[0].id, reins.value(i))
                result = await client.wait(snapshot.run)
            assert result.status == reins.Status.COMPLETED, result
            async for event in subscription:
                assert event.run == snapshot.run
            assert subscription.ended, subscription.error

    async def main() -> None:
        client = await connect(runtime, tracer, controllers={"finisher": finisher, "asker": asker})
        try:
            await asyncio.gather(*(one(client, i) for i in range(24)))
        finally:
            await client.close()
        tracer.check()

    run(main())


@pytest.mark.parametrize("capabilities", [list(reins.SCRIPT_CAPABILITIES), list(reins.ALL_CAPABILITIES)])
def test_scripts_and_the_verification_gate(runtime: str, tracer: Tracer, capabilities: list[str]) -> None:
    async def script(ctx: reins.ScriptContext) -> reins.Outcome:
        answer = await ctx.input("ready?")
        await ctx.checkpoint()
        return ctx.success({"answer": answer})

    async def main() -> None:
        client = await connect(runtime, tracer, controllers={"script": reins.Script(script)}, capabilities=capabilities)
        try:
            for verify in (None, reins.Verify(require=["tests"])):
                snapshot = await client.start(reins.Task(), reins.RunConfig(controller=reins.hosted("script"), verify=verify))
                waiting = await client.wait(snapshot.run)
                assert waiting.status == reins.Status.AWAITING_INPUT
                await client.resolve(snapshot.run, waiting.pending[0].id, reins.value("yes"))
                result = await client.wait(snapshot.run)
                if verify is None:
                    assert result.status == reins.Status.COMPLETED and result.output == {"answer": "yes"}
                else:
                    # Without evidence the gate refuses the finish; the script ends the run with its error.
                    assert result.status == reins.Status.FAILED and result.error is not None
                    assert result.error.code == reins.Code.VERIFICATION_FAILED, result.error
        finally:
            await client.close()
        tracer.check()

    run(main())


def test_finding_the_runtime(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    windows = os.name == "nt"
    binary = tmp_path / ("reins-runtime.exe" if windows else "reins-runtime")
    binary.write_text("#!/bin/sh\nexit 3\n")
    binary.chmod(0o755)
    other = tmp_path / ("other.cmd" if windows else "other")
    script = "@echo a diagnostic line>&2\n@exit 3\n" if windows else "#!/bin/sh\necho 'a diagnostic line' >&2\nexit 3\n"
    other.write_text(script)
    other.chmod(0o755)
    monkeypatch.setenv(aio.RUNTIME_ENV, "")
    monkeypatch.setenv("PATH", str(tmp_path))
    assert os.path.normcase(aio.find_runtime()) == os.path.normcase(binary)  # which() may answer .EXE
    monkeypatch.setenv(aio.RUNTIME_ENV, str(other))
    assert aio.find_runtime() == str(other)
    assert aio.find_runtime(binary) == str(binary)
    # On Windows the path may leave out .exe, as a command there may.
    assert aio.find_runtime(tmp_path / "reins-runtime") == str(binary)
    with pytest.raises(FileNotFoundError):
        aio.find_runtime(tmp_path / "missing")
    with pytest.raises(IsADirectoryError):
        aio.find_runtime(tmp_path)
    monkeypatch.setenv(aio.RUNTIME_ENV, "")
    empty = tmp_path / "empty"
    empty.mkdir()
    monkeypatch.setenv("PATH", str(empty))
    with pytest.raises(FileNotFoundError) as nowhere:
        aio.find_runtime()
    assert aio.RUNTIME_ENV in str(nowhere.value)

    # A runtime that exits at once: connect fails, says how it ended, and says it once.
    async def main() -> None:
        with pytest.raises(reins.Error) as exited:
            await aio.connect(other, logger=lambda text: None)
        text = str(exited.value)
        assert "exited with status 3" in text and text.count("a diagnostic line") == 1, text

    run(main())


def test_runtime_arguments() -> None:
    args = aio.runtime_args(
        store="sqlite:/tmp/x.db",
        state_dir="/tmp/state",
        recover=True,
        lease_ms=500,
        allow_endpoints=["https://models.example"],
        allow_endpoint_keys={"KEY_A": ["https://a.example", "https://b.example"]},
        allow_key_env=["KEY_A"],
        allow_env_from=["HOME"],
        isolation_claims="refuse",
        log=True,
    )
    assert args == [
        "--store", "sqlite:/tmp/x.db", "--state-dir", "/tmp/state", "--recover", "--lease-ms", "500",
        "--allow-endpoint", "https://models.example",
        "--allow-endpoint-key", "KEY_A=https://a.example", "--allow-endpoint-key", "KEY_A=https://b.example",
        "--allow-key-env", "KEY_A", "--allow-env-from", "HOME", "--isolation-claims", "refuse", "--log",
    ]


def test_a_runtime_that_refuses_its_arguments(runtime: str) -> None:
    lines: list[str] = []

    async def main() -> None:
        with pytest.raises(reins.Error) as refused:
            await aio.connect(runtime, allow_env_from=["NOT A NAME="], stderr=lines.append, logger=lambda text: None)
        text = str(refused.value)
        assert "exited with status 2" in text and "is not the name of an environment variable" in text, text
        assert lines, "the runtime's diagnostics were not forwarded"
        # The diagnostics are in the error once, not once per layer.
        assert text.count(lines[0].strip()) <= 1

    run(main())


def test_store_settings_reach_the_runtime(runtime: str, tmp_path: Path) -> None:
    """Recovery on another process: a run started on one connection with a sqlite store is resumed and
    finished on a second one after the first closed."""
    store = f"sqlite:{tmp_path / 'runs.db'}"

    async def main() -> None:
        first = await connect(runtime, store=store, controllers={"asks": asker})
        try:
            snapshot = await first.start(reins.Task(), reins.RunConfig(controller=reins.hosted("asks")))
            waiting = await first.wait(snapshot.run)
            assert waiting.status == reins.Status.AWAITING_INPUT
        finally:
            await first.close()
        second = await connect(runtime, store=store, controllers={"asks": asker})
        try:
            resumed = await second.resume(snapshot.run)
            assert resumed.run == snapshot.run
            pending = await second.wait(snapshot.run)
            assert pending.status == reins.Status.AWAITING_INPUT
            await second.resolve(snapshot.run, pending.pending[0].id, reins.value("after restart"))
            done = await second.wait(snapshot.run)
            assert done.status == reins.Status.COMPLETED and done.output == "after restart"
        finally:
            await second.close()

    run(main())
    assert os.path.exists(tmp_path / "runs.db")


def test_isolation_claims_reach_the_runtime(runtime: str) -> None:
    """``isolation_claims="refuse"`` becomes ``--isolation-claims refuse`` (revision 1.4): the runtime then
    disables a host tool that declares process isolation with ``isolation_unavailable`` and ``data.reason``
    ``not_contained``, and never invokes it; by default (``accept``) the same tool runs."""
    ran: list[Any] = []

    @reins.tool("boxed", description="Claims to run in a separate process.", isolation="process", idempotent=True)
    def boxed(call: reins.ToolCall, progress: Any) -> reins.ToolResult:
        ran.append(call.args)
        return reins.ToolResult({"ran": True})

    async def script(ctx: reins.ScriptContext) -> reins.Outcome:
        try:
            outcome = await ctx.tool("boxed")
            return ctx.success(ran=outcome.value)
        except reins.Error as error:
            return ctx.success(code=error.code, data=error.data)

    async def attempt(claims: str | None) -> Any:
        client = await connect(runtime, isolation_claims=claims, controllers={"script": reins.Script(script)}, tools=[boxed])
        try:
            snapshot = await client.start(
                reins.Task(),
                reins.RunConfig(controller=reins.hosted("script"), tools=["boxed"], policy=reins.static_policy(reins.ALLOW)),
            )
            result = await client.wait(snapshot.run)
            assert result.status == reins.Status.COMPLETED, result
            return result.output
        finally:
            await client.close()

    assert run(attempt("refuse")) == {
        "code": "isolation_unavailable",
        "data": {"reason": "not_contained", "tool": "boxed", "isolation": "process"},
    }
    assert ran == []
    assert run(attempt(None)) == {"ran": {"ran": True}}
    assert ran == [{}]


def test_a_failed_write_says_how_the_runtime_ended(runtime: str, tracer: Tracer) -> None:
    """When the runtime dies, writing to it can fail before its output ends: the error still says how it ended."""

    async def main() -> None:
        client = await connect(runtime, tracer)

        async def broken(line: bytes) -> None:
            raise BrokenPipeError("broken pipe")

        client._conn.transport.write = broken  # type: ignore[method-assign]
        waiting = asyncio.create_task(client.result("run", wait=30))
        await asyncio.sleep(0.05)
        os.kill(client._proc.process.pid, 9)  # type: ignore[union-attr]
        with pytest.raises(reins.ConnectionClosed, match=KILLED):
            await asyncio.wait_for(waiting, 10)
        with pytest.raises(reins.Error, match=KILLED):
            await client.close()

    run(main())


def test_the_runtime_dying_mid_call(runtime: str, tracer: Tracer) -> None:
    """The runtime is killed (by the PID of the process this test started) while a call waits: the call
    fails at once with ConnectionClosed, which says how the runtime ended, once; served handlers in flight
    are cancelled; later calls fail the same way."""

    async def main() -> None:
        block = Blocker()
        client = await connect(runtime, tracer, controllers={"tool-then-finish": tool_then_finish}, tools=[block])
        snapshot = await client.start(
            reins.Task(),
            reins.RunConfig(controller=reins.hosted("tool-then-finish"), tools=["block"], policy=reins.static_policy(reins.ALLOW)),
        )
        await asyncio.wait_for(block.started.wait(), 30)
        waiting = asyncio.create_task(client.result(snapshot.run, wait=30))
        await asyncio.sleep(0.2)
        os.kill(client._proc.process.pid, 9)  # type: ignore[union-attr]
        began = time.monotonic()
        with pytest.raises(reins.ConnectionClosed) as closed:
            await asyncio.wait_for(waiting, 10)
        assert time.monotonic() - began < 5
        text = str(closed.value)
        assert text.count(KILLED) == 1, text
        for _ in range(200):
            if block.ended:
                break
            await asyncio.sleep(0.01)
        assert block.ended == ["cancelled"]
        with pytest.raises(reins.ConnectionClosed) as later:
            await client.events(snapshot.run)
        assert str(later.value).count(KILLED) <= 1
        with pytest.raises(reins.Error, match=KILLED):
            await client.close()
        tracer.check()

    run(main())
