"""The host API against the real runtime: hello, start, events, result, cancel, errors."""

from __future__ import annotations

import asyncio
import json
import os
import sys

import pytest

import reins
from reins import aio

from conftest import Tracer, run


def finisher(call: reins.DecideCall) -> reins.Decision:
    """A host-served controller that finishes at once with its input."""
    return reins.Decision(reins.finish({"echo": call.input}))


async def connect(runtime: str, tracer: Tracer, **options):
    options.setdefault("logger", lambda text: None)
    return await aio.connect(runtime, trace=tracer, **options)


def test_hello_and_start_with_a_hosted_controller(runtime, tracer):
    async def main():
        client = await connect(runtime, tracer, controllers={"finisher": finisher})
        try:
            assert client.hello.protocol == 1 and client.hello.runtime.name
            assert client.has_capability(reins.Capability.CHECKPOINT)
            snapshot = await client.start(
                reins.Task(goal="say hello", input={"n": 1}), reins.RunConfig(controller=reins.hosted("finisher"))
            )
            result = await client.wait(snapshot.run)
            assert result.status == reins.Status.COMPLETED
            assert result.output == {"echo": {"n": 1, "task": "say hello"}}
            page = await client.events(snapshot.run)
            assert page.events[0].type == "run.started"
            assert isinstance(page.events[-1], reins.events.RunCompleted)
            assert page.events[-1].output == result.output
            assert page.next == page.events[-1].seq and page.done
            again = await client.cancel(snapshot.run)
            assert again.status == reins.Status.COMPLETED
            with pytest.raises(reins.Error) as caught:
                await client.start(
                    reins.Task(input=1), reins.RunConfig(controller=reins.hosted("finisher")), run=snapshot.run
                )
            assert caught.value.code == reins.Code.CONFLICT and caught.value.data_str("reason") == "run_exists"
            with pytest.raises(reins.Error) as caught:
                await client.events("no-such-run")
            assert caught.value.code == reins.Code.NOT_FOUND
        finally:
            await client.close()
        tracer.check()

    run(main())


@pytest.mark.parametrize("is_async", [False, True], ids=["a function", "a coroutine function"])
def test_a_handler_that_ends_the_program_only_fails_its_call(runtime, is_async: bool) -> None:
    async def leaves(call: reins.DecideCall) -> reins.Decision:
        sys.exit(3)

    controllers = {"leaves": leaves if is_async else lambda call: sys.exit(3), "finisher": finisher}
    lines: list[str] = []
    with reins.Client(runtime, logger=lines.append, controllers=controllers) as client:
        for name, status in (("leaves", reins.Status.FAILED), ("finisher", reins.Status.COMPLETED)):
            snapshot = client.start(reins.Task(input=1), reins.RunConfig(controller=reins.hosted(name)))
            result = client.wait(snapshot.run, timeout=15)
            assert result.status == status
            if result.error is not None:
                assert "called sys.exit(3)" in result.error.message
    assert any("SystemExit: 3" in line for line in lines), lines


def test_the_sync_client(runtime, tracer):
    with reins.Client(runtime, trace=tracer, controllers={"finisher": finisher}) as client:
        snapshot = client.start(reins.Task(input=[1, "two"]), reins.RunConfig(controller=reins.hosted("finisher")))
        result = client.wait(snapshot.run, timeout=30)
        assert result.output == {"echo": [1, "two"]}
        with client.subscribe(snapshot.run) as events:
            types = [event.type for event in events]
        assert types[0] == "run.started" and types[-1] == "run.completed"
        assert events.ended and events.error is None
    tracer.check()


HEADLESS_HOST = '''
import json, os, sys

import reins

# No terminal anywhere: the standard streams are not terminals and there is no controlling terminal (on
# Windows: no console). Windows calls its null device, which is the standard input here, a terminal too.
windows = os.name == "nt"
assert not any(os.isatty(fd) for fd in ((1, 2) if windows else (0, 1, 2)))
try:
    open("CONIN$" if windows else "/dev/tty", "rb").close()
except OSError:
    pass
else:
    raise SystemExit("this process has a controlling terminal")


@reins.tool("note", description="Record a note.", effects=[], idempotent=True)
def note(call, progress):
    return reins.ToolResult({"noted": call.args["text"]})


async def script(ctx, task):
    value = await ctx.tool("note", text="ship it")
    return ctx.success(value)


with reins.Client(sys.argv[1], controllers={"script": reins.Script(script)}, tools=[note],
                  logger=lambda text: None) as client:
    snapshot = client.start(
        reins.Task(goal="note something"),
        reins.RunConfig(
            controller=reins.hosted("script"),
            tools=["note"],
            policy=reins.static_policy(reins.DENY, reins.PolicyRule(tool="note", decision=reins.DEFER)),
        ),
    )
    asked = 0
    with client.subscribe(snapshot.run) as events:
        for event in events:
            if event.type == "approval.requested":
                asked += 1
                client.resolve(snapshot.run, event.id, reins.allow(reason="approved by the host program"))
    result = client.result(snapshot.run)
    print(json.dumps({"status": result.status, "output": result.output, "asked": asked}))
'''


def test_a_host_program_runs_without_a_terminal_or_input(runtime, tmp_path):
    """Release test "run without a terminal": a host program in a new session (no controlling terminal; on
    Windows, detached from the console), with standard input at end of file and an empty environment, runs
    a run whose tool call needs an approval, answers it through the API, and gets the structured result.
    Nothing is read from a terminal and nothing is printed but the result."""
    import subprocess
    import sys
    from pathlib import Path

    script = tmp_path / "host.py"
    script.write_text(HEADLESS_HOST, encoding="utf-8")
    source = Path(__file__).resolve().parent.parent / "src"
    done = subprocess.run(
        [sys.executable, "-I", "-c", f"import sys; sys.path.insert(0, {str(source)!r}); "
         f"sys.argv = [{str(script)!r}, {runtime!r}]; exec(open({str(script)!r}).read())"],
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
        env={name: os.environ[name] for name in ("SYSTEMROOT",) if os.name == "nt"},  # Windows sockets need it
        start_new_session=True,
        creationflags=getattr(subprocess, "DETACHED_PROCESS", 0),
        timeout=120,
    )
    assert done.returncode == 0, done.stderr
    assert done.stderr == ""
    assert json.loads(done.stdout) == {"status": "completed", "output": {"noted": "ship it"}, "asked": 1}
