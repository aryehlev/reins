"""The worker SDK: a Python worker that the runtime starts for a run, and the same worker driven line by
line: handshake, concurrency, cancellation, deadlines, streaming, errors, and its exit at end of input."""

from __future__ import annotations

import os
import subprocess
import sys
import time
from pathlib import Path
from typing import Any

import reins
from reins import _json, _schema

from conftest import TESTS, Tracer, run, validate_outbound

WORKER = TESTS / "workers" / "sample_worker.py"
SRC = str(TESTS.parent / "src")


def worker_config() -> reins.Worker:
    return reins.Worker(command=[sys.executable, str(WORKER)], env={"PYTHONPATH": SRC})


def test_the_runtime_runs_a_python_worker(runtime: str, tracer: Tracer) -> None:
    async def main() -> None:
        client = await reins.aio.connect(runtime, trace=tracer, logger=lambda text: None)
        try:
            snapshot = await client.start(
                reins.Task(goal="hello"),
                reins.RunConfig(
                    controller=reins.from_worker("probe", "py"),
                    tools=["shout"],
                    models={"coder": reins.ModelBinding(provider="echo")},
                    workers={"py": worker_config()},
                    policy=reins.static_policy(reins.ALLOW),
                ),
            )
            result = await client.wait(snapshot.run, timeout=60)
            page = await client.events(snapshot.run, limit=1000)
            types = [event.type for event in page.events]
            assert result.status == reins.Status.COMPLETED, (result, types, page.events[-1].raw)
            assert result.output == {"shout": "HELLO", "model": "echo: hello"}
            assert "custom" in types and "evidence.recorded" in types
        finally:
            await client.close()
        tracer.check()

    run(main())


class Driven:
    """The sample worker with pipes, driven line by line."""

    def __init__(self) -> None:
        self.process = subprocess.Popen(
            [sys.executable, str(WORKER)],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env={**os.environ, "PYTHONPATH": SRC},
        )

    def send(self, message: Any) -> None:
        self.send_line(_json.dumps_text(message))

    def send_line(self, line: str) -> None:
        assert self.process.stdin is not None
        self.process.stdin.write(line.encode("utf-8") + b"\n")
        self.process.stdin.flush()

    def next(self) -> dict[str, Any]:
        assert self.process.stdout is not None
        line = self.process.stdout.readline()
        assert line, "the worker closed its output"
        validate_outbound(line.rstrip(b"\n"), worker=True)
        return _json.parse_line(line.rstrip(b"\n"))


def invoke(id: str, capability: str, args: Any, deadline_ms: int = 60000) -> dict[str, Any]:
    message: dict[str, Any] = {"v": 1, "id": id, "op": "invoke", "run": "run_1", "capability": capability,
                               "effect": "run_1/1", "args": args, "deadline_ms": deadline_ms}
    if capability.startswith("model:"):
        message["options"] = {"role": "coder"}
    return message


def test_a_worker_line_by_line() -> None:
    worker = Driven()
    try:
        worker.send({"v": 1, "id": "hello", "op": "hello", "protocol": {"min": 1, "max": 1},
                     "runtime": {"name": "test", "version": "0"}, "capabilities": list(reins.ALL_CAPABILITIES)})
        hello = worker.next()
        result = hello["result"]
        assert result["protocol"] == 1 and result["worker"]["name"] == "sample-worker"
        assert set(result["capabilities"]) == set(reins.SCRIPT_CAPABILITIES)
        assert [tool["name"] for tool in result["provides"]["tools"]] == ["shout", "sleepy", "polite", "stuck"]
        assert result["provides"]["controllers"] == [{"name": "probe"}] and result["provides"]["models"] == [{"name": "echo"}]

        # Malformed input is described on standard error, and the worker goes on.
        worker.send_line("{not json")
        worker.send_line('{"v":1,"op":"invoke"}')
        # A request without op and without event: invalid_message; an unknown op: unsupported_op.
        worker.send({"v": 1, "id": "w1", "run": "run_1"})
        assert worker.next()["error"]["code"] == "invalid_message"
        worker.send({"v": 1, "id": "w2", "op": "subscribe"})
        assert worker.next()["error"]["code"] == "unsupported_op"
        worker.send({"v": 2, "id": "w3", "op": "invoke"})
        assert worker.next()["error"]["code"] == "unsupported_version"

        # Concurrency: a sleeping call does not hold up the next one; a cancelled call gets no reply.
        worker.send(invoke("c_sleep", "tool:sleepy", {}))
        worker.send(invoke("c_shout", "tool:shout", {"text": "hi"}))
        progress = worker.next()
        assert progress == {"v": 1, "id": "c_shout", "delta": {"step": 1}}
        reply = worker.next()
        assert reply["id"] == "c_shout" and reply["value"] == {"text": "HI"}
        assert reply["evidence"] == [{"name": "shout", "passed": True}]
        worker.send({"v": 1, "op": "cancel", "id": "c_sleep"})
        # A deadline ends a call with deadline_exceeded.
        began = time.monotonic()
        worker.send(invoke("c_late", "tool:sleepy", {}, deadline_ms=300))
        late = worker.next()
        assert late["id"] == "c_late" and late["error"]["code"] == "deadline_exceeded" and time.monotonic() - began < 5
        # A model streams, then replies; unknown capabilities and controllers are refused.
        worker.send(invoke("c_model", "model:echo", {"messages": [{"role": "user", "content": "x"}]}))
        assert worker.next() == {"v": 1, "id": "c_model", "delta": {"text": "e"}}
        assert worker.next()["value"]["text"] == "echo: x"
        worker.send(invoke("c_none", "tool:none", {}))
        assert worker.next()["error"]["code"] == "unsupported_capability"
        worker.send({"v": 1, "id": "run_1/0", "op": "decide", "run": "run_1", "controller": "nobody",
                     "input": None, "state": {}, "event": {"type": "start"}})
        unknown = worker.next()["error"]
        assert unknown["code"] == "not_found" and unknown["data"] == {"controller": "nobody"}, unknown
        # The script controller decides in the worker.
        worker.send({"v": 1, "id": "run_1/0", "run": "run_1", "input": {"task": "hey"}, "state": {}, "event": {"type": "start"}})
        decided = worker.next()
        assert decided["action"] == {"type": "tool", "name": "shout", "args": {"text": "hey"}}
        _schema.default().check(_schema.definition("controller.schema.json", "DecideReply"), decided)
    finally:
        assert worker.process.stdin is not None
        worker.process.stdin.close()
        code = worker.process.wait(timeout=20)
        stderr = worker.process.stderr.read().decode() if worker.process.stderr else ""
    assert code == 0, stderr
    assert "a stray print from the shout tool" in stderr
    assert "sample-worker: reins: the runtime sent a malformed line" in stderr, stderr
    assert "the runtime sent a request without a string id" in stderr, stderr
    assert "the worker returned" in stderr, stderr
    # Nothing but protocol lines reached standard output.
    assert worker.process.stdout is not None and worker.process.stdout.read() == b""


def end_of_input(tool: str) -> tuple[float, str]:
    """Start the tool, end the worker's input; return how long the worker took to exit and its stderr."""
    worker = Driven()
    worker.send(invoke("c_1", f"tool:{tool}", {}))
    time.sleep(0.3)
    began = time.monotonic()
    assert worker.process.stdin is not None
    worker.process.stdin.close()
    code = worker.process.wait(timeout=20)
    took = time.monotonic() - began
    assert worker.process.stdout is not None and worker.process.stdout.read() == b""
    assert worker.process.stderr is not None
    stderr = worker.process.stderr.read().decode()
    assert code == 0, stderr
    return took, stderr


def test_a_worker_exits_at_end_of_input_once_its_threads_stop() -> None:
    # A thread that honours call.cancelled finishes, and serve returns.
    took, stderr = end_of_input("polite")
    assert took < 2.0 and "the worker returned" in stderr, (took, stderr)


def test_a_worker_exits_at_end_of_input_with_a_stuck_thread() -> None:
    # A thread that does not stop: after the grace (2 s) the process exits without returning from serve.
    took, stderr = end_of_input("stuck")
    assert 2.0 <= took < 10 and "the worker returned" not in stderr, (took, stderr)


def test_a_worker_refuses_a_protocol_range_without_version_1() -> None:
    worker = Driven()
    try:
        worker.send({"v": 1, "id": "hello", "op": "hello", "protocol": {"min": 2, "max": 3},
                     "runtime": {"name": "test", "version": "0"}, "capabilities": ["model"]})
        error = worker.next()["error"]
        assert error["code"] == "unsupported_version" and error["data"] == {"received": {"min": 2, "max": 3}, "supported": {"min": 1, "max": 1}}
    finally:
        assert worker.process.stdin is not None
        worker.process.stdin.close()
        assert worker.process.wait(timeout=20) == 0
