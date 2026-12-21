"""A fake runtime plays the runtime's side of a connection line by line, so these tests can send what a
correct runtime never sends: requests the host must refuse, unknown events, cancels mid-stream, handlers
that misbehave, artifacts that do not match their descriptor, and a runtime that goes away."""

from __future__ import annotations

import asyncio
import base64
import hashlib
import math
import socket
import threading
import time
from typing import Any

import pytest

import reins
from reins import _json, _schema, aio
from reins.events import RunStarted, UnknownEvent

from conftest import run, time_limit, validate_outbound

USAGE = {"steps": 0, "input_tokens": 0, "output_tokens": 0, "cost_usd": 0, "elapsed_ms": 0}
FAKE_CAPABILITIES = ["model", "tool", "finish", "fail", "input", "checkpoint", "signal", "emit", "verify", "workspaces", "budget"]


class FakeRuntime:
    def __init__(self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter):
        self.reader = reader
        self.writer = writer
        self.logs: list[str] = []
        self.invalid: list[str] = []

    async def next(self, timeout: float = 10) -> dict[str, Any]:
        line = await asyncio.wait_for(self.reader.readline(), timeout)
        assert line, "the host closed the connection"
        try:
            validate_outbound(line.rstrip(b"\n"))
        except Exception as exc:  # noqa: BLE001 - recorded and checked at the end
            self.invalid.append(f"{exc}: {line!r}")
        return _json.parse_line(line.rstrip(b"\n"))

    async def silent(self, seconds: float) -> None:
        """Nothing arrives from the host for seconds."""
        with pytest.raises(asyncio.TimeoutError):
            line = await asyncio.wait_for(self.reader.readline(), seconds)
            raise AssertionError(f"the host sent {line!r}")

    def send(self, message: Any) -> None:
        self.send_line(_json.dumps_text(message))

    def send_line(self, line: str) -> None:
        self.writer.write(line.encode("utf-8") + b"\n")

    def close(self) -> None:
        self.writer.close()

    def check(self) -> None:
        assert not self.invalid, "the host sent lines that do not validate:\n" + "\n".join(self.invalid)


async def attach_fake(hellos: list[dict[str, Any]] | None = None, **options: Any) -> tuple[aio.Client, FakeRuntime]:
    """A client attached to a fake runtime; hellos, when given, receives the client's hello."""
    host_socket, fake_socket = socket.socketpair()
    host_reader, host_writer = await asyncio.open_connection(sock=host_socket)
    fake_reader, fake_writer = await asyncio.open_connection(sock=fake_socket)
    fake = FakeRuntime(fake_reader, fake_writer)

    async def answer_hello() -> None:
        hello = await fake.next()
        assert hello["op"] == "hello"
        if hellos is not None:
            hellos.append(hello)
        fake.send({"v": 1, "id": hello["id"], "result": {"protocol": 1, "runtime": {"name": "fake", "version": "0"}, "capabilities": FAKE_CAPABILITIES}})

    answering = asyncio.create_task(answer_hello())
    client = await aio.attach(host_reader, host_writer, logger=fake.logs.append, **options)
    await answering
    return client, fake


def test_a_line_longer_than_16_mib_is_a_connection_fault() -> None:
    async def main() -> None:
        client, fake = await attach_fake()
        # The longest line a receiver must accept: a reply nobody asked for, ignored.
        padding = "a" * (_json.MAX_LINE - len(b'{"v":1,"id":"h999","result":{"p":""}}\n'))
        fake.send({"v": 1, "id": "h999", "result": {"p": padding}})
        fake.send({"v": 1, "id": "h998", "result": {}})
        await fake.writer.drain()
        for _ in range(200):
            if sum("h99" in line for line in fake.logs) >= 2:
                break
            await asyncio.sleep(0.01)
        assert client.error is None and sum("h99" in line for line in fake.logs) == 2, fake.logs
        # One byte more is malformed: the connection ends with invalid_message.
        fake.send({"v": 1, "id": "h999", "result": {"p": padding + "a"}})
        cause = await asyncio.wait_for(client.wait_closed(), 10)
        assert cause.code == reins.Code.INVALID_MESSAGE and "longer than 16 MiB" in cause.message, cause
        fake.check()
        await client.close()

    run(main())


def error_code(message: dict[str, Any]) -> str | None:
    return (message.get("error") or {}).get("code")


def test_host_side_validation_of_runtime_requests() -> None:
    def only(call: reins.DecideCall) -> reins.Decision:
        return reins.Decision(reins.finish(None), state={"seen": call.event.type})

    async def main() -> None:
        client, fake = await attach_fake(controllers={"only": only})
        assert client.hello.runtime.name == "fake" and not client.has_capability("children")
        fake.send({"v": 2, "id": "r1", "op": "decide", "run": "run_1", "event": {"type": "start"}, "state": {}})
        reply = await fake.next()
        assert reply["id"] == "r1" and error_code(reply) == "unsupported_version", reply
        fake.send({"v": 1, "id": "r2", "op": "start"})
        reply = await fake.next()
        assert error_code(reply) == "unsupported_op" and reply["error"]["data"]["op"] == "start", reply
        fake.send({"v": 1, "id": "r3", "op": "decide", "run": "run_1", "event": {"type": "nonsense"}, "state": {}})
        reply = await fake.next()
        assert error_code(reply) == "invalid_message" and reply["error"]["data"]["path"], reply
        fake.send({"v": 1, "id": "run_1/call_1", "op": "invoke", "run": "run_1", "capability": "tool:nothing",
                   "effect": "run_1/0", "args": {}, "deadline_ms": 1000})
        reply = await fake.next()
        assert error_code(reply) == "unsupported_capability", reply
        # A string with an unpaired surrogate escape: invalid_message with its path, the connection stays.
        fake.send_line('{"v":1,"id":"r4","op":"decide","run":"run_1","event":{"type":"start"},"input":null,"state":{"x":"\\ud800"}}')
        reply = await fake.next()
        assert error_code(reply) == "invalid_message" and reply["error"]["data"]["path"] == "/state/x", reply
        # A cancel of an unknown request and a reply nobody asked for are ignored.
        fake.send({"v": 1, "op": "cancel", "id": "nothing"})
        fake.send({"v": 1, "id": "h999", "result": {}})
        # A decide request in the form without op, which the host answers.
        fake.send({"v": 1, "id": "run_1/0", "run": "run_1", "event": {"type": "start"}, "state": {}, "input": None})
        reply = await fake.next()
        assert reply["id"] == "run_1/0" and reply["action"]["type"] == "finish" and reply["state"] == {"seen": "start"}, reply
        assert any("h999" in line for line in fake.logs), fake.logs
        assert client.error is None
        # A line that is not JSON is a connection fault: requests fail with ConnectionClosed.
        fake.send_line("{not json")
        cause = await asyncio.wait_for(client.wait_closed(), 10)
        assert cause.code == reins.Code.INVALID_MESSAGE, cause
        with pytest.raises(reins.ConnectionClosed):
            await client.start(reins.Task(), reins.RunConfig(controller=reins.hosted("only")))
        fake.check()
        await client.close()

    run(main())


def test_unknown_event_types_and_members_are_kept() -> None:
    async def main() -> None:
        client, fake = await attach_fake()

        async def runtime_side() -> None:
            request = await fake.next()
            assert request["op"] == "subscribe"
            fake.send({"v": 1, "id": request["id"], "result": {"sub": "sub_1"}})
            fake.send({"v": 1, "op": "event", "sub": "sub_1", "event": {
                "type": "x_vendor.thing", "run": "run_1", "seq": 1, "ts": "2026-01-01T00:00:00Z", "x_detail": {"n": 1}}})
            fake.send({"v": 1, "op": "event", "sub": "sub_1", "event": {
                "type": "run.started", "run": "run_1", "seq": 2, "ts": "2026-01-01T00:00:00Z", "controller": "c", "x_new": [1]}})
            fake.send({"v": 1, "op": "end", "sub": "sub_1"})

        side = asyncio.create_task(runtime_side())
        subscription = await client.subscribe("run_1")
        events = [event async for event in subscription]
        await side
        assert len(events) == 2 and subscription.ended
        unknown = events[0]
        assert isinstance(unknown, UnknownEvent) and not unknown.known and unknown.type == "x_vendor.thing" and unknown.seq == 1
        assert unknown.get("x_detail") == {"n": 1} and unknown.run == "run_1"
        assert _json.dumps_text(unknown) == _json.dumps_text(unknown.raw) and '"x_detail":{"n":1}' in _json.dumps_text(unknown)
        started = events[1]
        assert isinstance(started, RunStarted) and started.controller == "c" and started.extra == {"x_new": [1]}
        assert started.to_json()["x_new"] == [1]
        fake.check()
        await client.close()

    run(main())


def test_an_invalid_notification_ends_the_subscription() -> None:
    async def main() -> None:
        client, fake = await attach_fake()
        subscribing = asyncio.create_task(client.subscribe("run_1"))
        request = await fake.next()
        fake.send({"v": 1, "id": request["id"], "result": {"sub": "sub_7"}})
        subscription = await subscribing
        fake.send({"v": 1, "op": "event", "sub": "sub_7", "event": {"type": "run.started", "run": "run_1", "seq": "one"}})
        with pytest.raises(reins.Error) as ended:
            async for _ in subscription:
                pass
        assert ended.value.code == reins.Code.INVALID_MESSAGE and not subscription.ended
        unsubscribe = await fake.next()
        assert unsubscribe["op"] == "unsubscribe" and unsubscribe["params"] == {"sub": "sub_7"}
        fake.send({"v": 1, "id": unsubscribe["id"], "result": {}})
        assert client.error is None
        fake.check()
        await client.close()

    run(main())


def test_a_slow_reader_loses_ephemeral_events_only() -> None:
    async def main() -> None:
        client, fake = await attach_fake()
        subscribing = asyncio.create_task(client.subscribe("run_1"))
        request = await fake.next()
        fake.send({"v": 1, "id": request["id"], "result": {"sub": "sub_1"}})
        subscription = await subscribing
        for index in range(aio.MAX_QUEUED_EPHEMERAL + 10):
            fake.send({"v": 1, "op": "event", "sub": "sub_1", "event": {
                "type": "model.delta", "run": "run_1", "seq": 1, "ts": "2026-01-01T00:00:00Z", "ephemeral": True,
                "call": "c", "name": "coder", "delta": {"text": str(index)}}})
        fake.send({"v": 1, "op": "event", "sub": "sub_1", "event": {
            "type": "run.completed", "run": "run_1", "seq": 5, "ts": "2026-01-01T00:00:00Z", "output": None,
            "diffs": [], "evidence": [], "usage": USAGE}})
        fake.send({"v": 1, "op": "end", "sub": "sub_1"})
        async with time_limit(30):
            while not (subscription.ended and subscription.dropped >= 10):
                await asyncio.sleep(0.01)
        events = [event async for event in subscription]
        assert subscription.dropped == 10 and len(events) == aio.MAX_QUEUED_EPHEMERAL + 1
        assert events[-1].type == "run.completed" and subscription.cursor == 5 and subscription.ended
        await client.close()

    run(main())


def test_deltas_stop_when_the_request_is_cancelled() -> None:
    released = threading.Event()

    async def streaming(call: reins.ModelCall, delta: Any) -> Any:
        delta({"text": "a"})
        try:
            await asyncio.sleep(3600)
        except asyncio.CancelledError:
            delta({"text": "after cancel"})
            released.set()
            raise
        return reins.ChatOutput(text="late")

    def threaded(call: reins.ToolCall, progress: Any) -> Any:
        progress({"step": 1})
        call.cancelled.wait(30)
        progress({"step": "after cancel"})
        released.set()
        return {"late": True}

    async def main() -> None:
        client, fake = await attach_fake(models={"m": streaming}, tools=[reins.Tool({"name": "slow", "description": "Slow."}, threaded)])
        for capability, args, first in (
            ("model:m", {"messages": [{"role": "user", "content": "hi"}]}, {"text": "a"}),
            ("tool:slow", {}, {"step": 1}),
        ):
            released.clear()
            fake.send({"v": 1, "id": "run_1/call_1", "op": "invoke", "run": "run_1", "capability": capability,
                       "effect": "run_1/0", "args": args, "deadline_ms": 60000, "options": {"role": "coder"}})
            delta = await fake.next()
            assert delta["id"] == "run_1/call_1" and delta["delta"] == first, delta
            fake.send({"v": 1, "op": "cancel", "id": "run_1/call_1"})
            assert await asyncio.to_thread(released.wait, 10)
            await asyncio.sleep(0.1)
            fake.send({"v": 1, "id": "r9", "op": "bogus"})
            reply = await fake.next()
            assert reply["id"] == "r9", reply
        fake.check()
        await client.close()

    run(main())


def test_served_handlers_that_misbehave() -> None:
    def tool_of(name: str, handler: Any) -> reins.Tool:
        return reins.Tool({"name": name, "description": name}, handler)

    def raises(call: reins.ToolCall, progress: Any) -> Any:
        raise RuntimeError("boom")

    def bad_code(call: reins.ToolCall, progress: Any) -> Any:
        raise reins.Error("Not A Code", "made up")

    def bad_data(call: reins.ToolCall, progress: Any) -> Any:
        raise reins.Error(reins.Code.TOOL_FAILED, "the data is broken", data={"ratio": math.nan})

    def bad_value(call: reins.ToolCall, progress: Any) -> Any:
        return reins.ToolResult({"f": object()})

    def bad_evidence(call: reins.ToolCall, progress: Any) -> Any:
        return reins.ToolResult(1, [reins.Evidence("e", True, data=math.inf)])

    def empty_error(call: reins.ToolCall, progress: Any) -> Any:
        raise reins.Error("", "")

    async def blocks(call: reins.ToolCall, progress: Any) -> Any:
        await asyncio.sleep(3600)

    def ignores_deadline(call: reins.ToolCall, progress: Any) -> Any:
        time.sleep(0.6)
        return 1

    async def bad_output(call: reins.ModelCall, delta: Any) -> Any:
        return {"text": math.inf}

    def policy_raises(query: reins.PolicyQuery) -> Any:
        raise RuntimeError("policy failure")

    def controller(behaviour: str) -> Any:
        def decide(call: reins.DecideCall) -> Any:
            if behaviour == "raises":
                raise RuntimeError("controller failure")
            if behaviour == "bad-state":
                return reins.Decision(reins.finish(None), state=[1])  # type: ignore[arg-type]
            if behaviour == "no-action":
                return reins.Decision(reins.Action(type=""))
            if behaviour == "bad-emit":
                return reins.Decision(reins.finish(None), emit=[reins.EmitItem("x", object())])
            if behaviour == "bad-error-code":
                raise reins.Error("oops", "a code of my own")
            return "not a decision"

        return decide

    tools = [
        tool_of(name, handler)
        for name, handler in {
            "raises": raises, "bad-code": bad_code, "bad-data": bad_data, "bad-value": bad_value,
            "bad-evidence": bad_evidence, "empty-error": empty_error, "blocks": blocks, "ignores-deadline": ignores_deadline,
        }.items()
    ]
    controllers = {name: controller(name) for name in ("raises", "bad-state", "no-action", "bad-emit", "bad-error-code", "no-decision")}

    async def main() -> None:
        client, fake = await attach_fake(tools=tools, models={"bad-output": bad_output}, policies={"raises": policy_raises}, controllers=controllers)
        invokes = {
            "tool:raises": ("tool_failed", "boom"),
            "tool:bad-code": ("tool_failed", "Not A Code"),
            "tool:bad-data": ("tool_failed", "the data is broken"),
            "tool:bad-value": ("tool_failed", "cannot be"),
            "tool:bad-evidence": ("tool_failed", "cannot be"),
            "tool:empty-error": ("tool_failed", ""),
            "model:bad-output": ("model_failed", "cannot be"),
            "policy:raises": ("internal", "policy failure"),
        }
        args = {"model:bad-output": {"messages": [{"role": "user", "content": "x"}]},
                "policy:raises": {"effect": "fs.read", "tool": "t", "args": {}, "args_hash": "sha256:00", "effects": []}}
        for index, capability in enumerate(invokes):
            fake.send({"v": 1, "id": f"run_1/call_{index}", "op": "invoke", "run": "run_1", "capability": capability,
                       "effect": "run_1/0", "args": args.get(capability, {}), "deadline_ms": 10000,
                       **({"options": {"role": "coder"}} if capability.startswith("model:") else {})})
        replies = {}
        for _ in invokes:
            reply = await fake.next()
            replies[reply["id"]] = reply
        for index, (capability, (code, fragment)) in enumerate(invokes.items()):
            failure = replies[f"run_1/call_{index}"].get("error")
            assert failure is not None, (capability, replies[f"run_1/call_{index}"])
            assert failure["code"] == code and fragment in failure["message"], (capability, failure)
        for name, fragment in {
            "raises": "controller failure", "bad-state": "object", "no-action": "type", "bad-emit": "cannot be",
            "bad-error-code": "oops", "no-decision": "Decision",
        }.items():
            fake.send({"v": 1, "id": f"d/{name}", "op": "decide", "run": "run_1", "controller": name,
                       "event": {"type": "start"}, "state": {}, "input": None})
            reply = await fake.next()
            assert reply["id"] == f"d/{name}" and error_code(reply) == "internal" and fragment in reply["error"]["message"], (name, reply)
        # A handler that blocks until its deadline gets deadline_exceeded, at the deadline.
        began = time.monotonic()
        fake.send({"v": 1, "id": "run_1/late", "op": "invoke", "run": "run_1", "capability": "tool:blocks",
                   "effect": "run_1/0", "args": {}, "deadline_ms": 300})
        reply = await fake.next()
        assert error_code(reply) == "deadline_exceeded" and 0.2 < time.monotonic() - began < 5, reply
        # A thread that ignores its deadline: one reply, at the deadline; its late result is dropped.
        fake.send({"v": 1, "id": "run_1/ignores", "op": "invoke", "run": "run_1", "capability": "tool:ignores-deadline",
                   "effect": "run_1/0", "args": {}, "deadline_ms": 200})
        reply = await fake.next()
        assert reply["id"] == "run_1/ignores" and error_code(reply) == "deadline_exceeded", reply
        # A second request with the ID of one in flight is ignored; a cancelled one gets no reply.
        fake.send({"v": 1, "id": "run_1/twice", "op": "invoke", "run": "run_1", "capability": "tool:blocks",
                   "effect": "run_1/0", "args": {}, "deadline_ms": 60000})
        fake.send({"v": 1, "id": "run_1/twice", "op": "invoke", "run": "run_1", "capability": "tool:raises",
                   "effect": "run_1/0", "args": {}, "deadline_ms": 60000})
        await fake.silent(0.8)
        fake.send({"v": 1, "op": "cancel", "id": "run_1/twice"})
        await fake.silent(0.3)
        fake.send({"v": 1, "id": "r9", "op": "bogus"})
        assert (await fake.next())["id"] == "r9"
        assert client.error is None
        fake.check()
        await client.close()

    run(main())


def test_read_artifact_checks_the_descriptor() -> None:
    content = b"hello, artifact"
    digest = "sha256:" + hashlib.sha256(content).hexdigest()

    def chunk(data: bytes, offset: int, next_: int, eof: bool, size: int = len(content), sha: str = digest) -> dict[str, Any]:
        return {"artifact": {"ref": "art_1", "kind": "log", "bytes": size, "digest": sha, "media_type": "text/plain"},
                "offset": offset, "next": next_, "eof": eof, "encoding": "base64", "content": base64.b64encode(data).decode()}

    async def main() -> None:
        client, fake = await attach_fake()
        cases = [
            ([chunk(content[:5], 0, 5, False), chunk(content[5:], 5, len(content), True)], None),
            ([chunk(content, 0, len(content), True, sha="sha256:" + "0" * 64)], "digest"),
            ([chunk(content, 0, len(content), True, size=99)], "bytes"),
            ([chunk(content[:5], 0, 9, False)], "chunk says"),
            ([chunk(content[:5], 3, 8, False)], "chunk says"),
        ]
        for chunks, problem in cases:
            reading = asyncio.create_task(client.read_artifact("run_1", "art_1"))
            for answer in chunks:
                request = await fake.next()
                assert request["op"] == "artifact" and request["params"]["limit"] == 1 << 20
                fake.send({"v": 1, "id": request["id"], "result": answer})
            if problem is None:
                data, descriptor = await reading
                assert data == content and descriptor.digest == digest
            else:
                with pytest.raises(reins.Error) as mismatch:
                    await reading
                assert mismatch.value.code == "internal" and mismatch.value.data == {"ref": "art_1", "reason": "artifact_mismatch"}
                assert problem in mismatch.value.message, mismatch.value
        fake.check()
        await client.close()

    run(main())


def test_wait_does_not_poll_near_its_deadline() -> None:
    async def main() -> None:
        client, fake = await attach_fake()
        asked: list[float] = []

        async def runtime_side() -> None:
            while True:
                request = await fake.next(timeout=30)
                asked.append(request["params"].get("wait_ms", 0))
                await asyncio.sleep(min(request["params"].get("wait_ms", 0), 60_000) / 1000)
                fake.send({"v": 1, "id": request["id"], "result": {"run": "run_1", "status": "running", "usage": USAGE,
                                                                   "diffs": [], "evidence": [], "pending": []}})

        side = asyncio.create_task(runtime_side())
        for within in (0.045, 0.12, 0.5):
            asked.clear()
            began = time.monotonic()
            with pytest.raises(TimeoutError):
                await client.wait("run_1", timeout=within)
            elapsed = time.monotonic() - began
            assert within - 0.01 <= elapsed < within + 1, (within, elapsed)
            assert len(asked) == 1, (within, asked)
        side.cancel()
        fake.check()
        await client.close()

    run(main())


def test_the_runtime_going_away_mid_call() -> None:
    async def main() -> None:
        client, fake = await attach_fake()
        pending = asyncio.create_task(client.result("run_1", wait=30))
        await fake.next()
        fake.close()
        with pytest.raises(reins.ConnectionClosed) as closed:
            await asyncio.wait_for(pending, 10)
        assert closed.value.code == reins.Code.INTERNAL
        with pytest.raises(reins.ConnectionClosed):
            await client.events("run_1")
        assert client.closed and client.error is not None
        await client.close()

    run(main())


@pytest.mark.parametrize("code", reins.CODES)
def test_every_registry_code_maps_to_an_error(code: str) -> None:
    async def main() -> None:
        client, fake = await attach_fake()
        asking = asyncio.create_task(client.events("run_1"))
        request = await fake.next()
        fake.send({"v": 1, "id": request["id"], "error": {"code": code, "message": f"a {code}", "retryable": True, "data": {"k": [1]}}})
        with pytest.raises(reins.Error) as failure:
            await asking
        assert (failure.value.code, failure.value.message, failure.value.retryable, failure.value.data) == (code, f"a {code}", True, {"k": [1]})
        assert reins.code_of(failure.value) == code and not isinstance(failure.value, reins.ConnectionClosed)
        await client.close()

    run(main())


def test_served_controller_is_cancelled_at_its_deadline() -> None:
    """With capability deadline a decide request carries deadline_ms (section 6.1): the served controller sees
    it, its task is cancelled at the deadline, and the request is answered deadline_exceeded. Without it nothing
    but a cancel ends the decision. A host offers the capability by default."""
    seen: list[tuple[int | None, float | None]] = []
    cancelled: list[str] = []

    async def slow(call: reins.DecideCall) -> reins.Decision:
        seen.append((call.deadline_ms, call.remaining()))
        try:
            await asyncio.sleep(3600)
        except asyncio.CancelledError:
            cancelled.append(call.id)
            raise
        raise AssertionError("not reached")

    async def main() -> None:
        hellos: list[dict[str, Any]] = []
        client, fake = await attach_fake(hellos, controllers={"slow": slow})
        assert "deadline" in hellos[0]["params"]["capabilities"], hellos
        began = time.monotonic()
        fake.send({"v": 1, "id": "run_1/0", "op": "decide", "run": "run_1", "input": None, "state": {},
                   "event": {"type": "start"}, "deadline_ms": 300})
        reply = await fake.next()
        elapsed = time.monotonic() - began
        assert reply["id"] == "run_1/0" and reply["error"]["code"] == "deadline_exceeded", reply
        assert 0.25 < elapsed < 3, elapsed
        assert cancelled == ["run_1/0"]
        assert seen[0][0] == 300 and seen[0][1] is not None and 0 < seen[0][1] <= 0.3, seen
        # Without deadline_ms the decision runs until the runtime cancels it.
        fake.send({"v": 1, "id": "run_1/1", "op": "decide", "run": "run_1", "input": None, "state": {}, "event": {"type": "start"}})
        await fake.silent(0.6)
        assert cancelled == ["run_1/0"] and seen[1] == (None, None), seen
        fake.send({"v": 1, "op": "cancel", "id": "run_1/1"})
        await fake.silent(0.3)
        assert cancelled == ["run_1/0", "run_1/1"]
        await client.close()
        fake.check()

    run(main())


def test_a_decide_call_reads_and_writes_its_deadline() -> None:
    message = {"v": 1, "op": "decide", "id": "run_1/0", "run": "run_1", "input": None, "state": {}, "event": {"type": "start"},
               "deadline_ms": 1500}
    began = time.monotonic()
    call = reins.DecideCall.from_json(message)
    assert call.deadline_ms == 1500 and call.deadline is not None and began + 1.4 < call.deadline < time.monotonic() + 1.6
    assert call.to_json()["deadline_ms"] == 1500
    _schema.default().check(_schema.definition("controller.schema.json", "DecideRequest"), call.to_json())
    without = reins.DecideCall.from_json({**message, "deadline_ms": None})
    assert without.deadline_ms is None and without.remaining() is None and "deadline_ms" not in without.to_json()
