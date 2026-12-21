"""Adversarial tests of the host connection: every call cancelled or timed out, close with calls in flight,
the runtime going away, many concurrent calls, subscriptions closed by either side and a reader too slow
for them, unknown members, every error code through served handlers, handlers that ignore their
cancellation or return what cannot be sent, and the synchronous wrapper where an event loop runs.

The fake runtime of test_fake.py plays the runtime where a test needs a peer that misbehaves or a reply
held back; the real runtime is used where its replay semantics matter."""

from __future__ import annotations

import asyncio
import gc
import json
import random
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from typing import Any

import pytest

import reins
from reins import _json, _peer, _schema, aio
from reins.events import EventsPage

from conftest import Tracer, run
from test_fake import USAGE, FakeRuntime, attach_fake, error_code


def other_tasks() -> list[asyncio.Task[Any]]:
    return [task for task in asyncio.all_tasks() if task is not asyncio.current_task() and not task.done()]


def custom(seq: int, pad: str = "") -> dict[str, Any]:
    return {"type": "custom", "run": "run_1", "seq": seq, "ts": "2026-01-01T00:00:00Z", "name": "x_step", "data": {"pad": pad}}


def delta(seq: int, text: str) -> dict[str, Any]:
    return {"type": "model.delta", "run": "run_1", "seq": seq, "ts": "2026-01-01T00:00:00Z", "ephemeral": True,
            "call": "c", "name": "coder", "delta": {"text": text}}


async def subscribed(client: aio.Client, fake: FakeRuntime, sub: str, after: int = 0) -> aio.Subscription:
    subscribing = asyncio.create_task(client.subscribe("run_1", after))
    request = await fake.next()
    assert request["op"] == "subscribe" and request["params"] == {"run": "run_1", "after": after}, request
    fake.send({"v": 1, "id": request["id"], "result": {"sub": sub}})
    return await subscribing


# --- cancellation of every call --------------------------------------------------------------------------------


RESULT = {"run": "run_1", "status": "running", "usage": USAGE, "diffs": [], "evidence": [], "pending": []}
SNAPSHOT = {"run": "run_1", "status": "running", "seq": 1}
CHUNK = {"artifact": {"ref": "art_1", "kind": "log", "bytes": 2, "digest": "sha256:" + "0" * 64, "media_type": "text/plain"},
         "offset": 0, "next": 2, "eof": True, "encoding": "utf8", "content": "ok"}

#: Each host operation, a call of it, and the result the fake answers it with.
OPERATIONS: dict[str, tuple[Any, dict[str, Any]]] = {
    "start": (lambda c: c.start(reins.Task(goal="x"), reins.RunConfig(controller=reins.builtin("repair"))), SNAPSHOT),
    "events": (lambda c: c.events("run_1", wait=30), {"events": [], "next": 0, "status": "running", "done": False}),
    "subscribe": (lambda c: c.subscribe("run_1"), {"sub": "sub_late"}),
    "unsubscribe": (lambda c: c.unsubscribe("sub_1"), {}),
    "signal": (lambda c: c.signal("run_1", {"stop": True}), {"signal": "sig_1", "seq": 2}),
    "resolve": (lambda c: c.resolve("run_1", "req_1", reins.allow()), {"run": "run_1", "request": "req_1", "status": "running", "seq": 3}),
    "cancel": (lambda c: c.cancel("run_1"), SNAPSHOT),
    "resume": (lambda c: c.resume("run_1"), SNAPSHOT),
    "result": (lambda c: c.result("run_1", wait=30), RESULT),
    "artifact": (lambda c: c.artifact("run_1", "art_1"), CHUNK),
    "read_artifact": (lambda c: c.read_artifact("run_1", "art_1"), CHUNK),
    "wait": (lambda c: c.wait("run_1"), RESULT),
}


@pytest.mark.parametrize("how", ["task.cancel", "wait_for"])
def test_cancelling_any_call_abandons_only_the_wait(how: str) -> None:
    """Cancelling the task that awaits a call, or a timeout around it, abandons the wait: the request stays
    answered on the wire, its late reply is discarded, nothing cancels the run, no task or pending call is
    left behind, and the connection goes on. An abandoned subscribe is unsubscribed when its reply comes."""

    async def main() -> None:
        client, fake = await attach_fake()
        for name, (call, result) in OPERATIONS.items():
            if how == "task.cancel":
                waiting = asyncio.create_task(call(client))
                request = await fake.next()
                waiting.cancel()
                with pytest.raises(asyncio.CancelledError):
                    await waiting
            else:
                waiting = asyncio.create_task(asyncio.wait_for(call(client), 0.2))
                request = await fake.next()
                with pytest.raises((asyncio.TimeoutError, TimeoutError)):
                    await waiting
            assert request["op"] == ("result" if name == "wait" else "artifact" if name == "read_artifact" else name), (name, request)
            fake.send({"v": 1, "id": request["id"], "result": result})
            if name == "subscribe":
                unsubscribe = await fake.next()
                assert unsubscribe["op"] == "unsubscribe" and unsubscribe["params"] == {"sub": "sub_late"}, unsubscribe
                fake.send({"v": 1, "id": unsubscribe["id"], "result": {}})
            # The connection goes on: the next call is answered.
            probing = asyncio.create_task(client.events("run_1"))
            probe = await fake.next()
            assert probe["op"] == "events", (name, probe)
            fake.send({"v": 1, "id": probe["id"], "result": {"events": [], "next": 7, "status": "running", "done": False}})
            assert (await probing).next == 7
            assert client._conn._calls == {}, (name, client._conn._calls)
            assert other_tasks() == [] or all("_read_loop" in repr(t) or "_write_loop" in repr(t) for t in other_tasks()), (name, other_tasks())
        assert client.error is None and not any(line.startswith("{") for line in fake.logs)
        # Nothing asked the runtime to cancel the run.
        await client.close()
        fake.check()

    run(main())


# --- close and the runtime going away ---------------------------------------------------------------------------


def test_close_with_calls_handlers_and_subscriptions_in_flight() -> None:
    """close fails every call in flight at once with ConnectionClosed, ends subscriptions (a reader waiting
    in another task gets the error), cancels served handlers (coroutines and threads see it), refuses later
    calls, and leaves no task behind."""
    thread_started = threading.Event()
    thread_saw_cancel = threading.Event()

    async def blocks(call: reins.ToolCall, progress: Any) -> Any:
        await asyncio.sleep(3600)

    def threaded(call: reins.ToolCall, progress: Any) -> Any:
        thread_started.set()
        if call.cancelled.wait(30):
            thread_saw_cancel.set()
        return None

    async def main() -> None:
        client, fake = await attach_fake(tools=[reins.Tool({"name": "blocks", "description": "b"}, blocks),
                                                reins.Tool({"name": "threaded", "description": "t"}, threaded)])
        subscription = await subscribed(client, fake, "sub_1")
        fake.send({"v": 1, "op": "event", "sub": "sub_1", "event": custom(1)})

        async def read_all() -> list[Any]:
            return [event async for event in subscription]

        reader = asyncio.create_task(read_all())
        calls = [asyncio.create_task(OPERATIONS[name][0](client)) for name in OPERATIONS for _ in range(5)]
        for _ in calls:
            await fake.next()
        for index, tool in enumerate(("blocks", "threaded")):
            fake.send({"v": 1, "id": f"run_1/c{index}", "op": "invoke", "run": "run_1", "capability": f"tool:{tool}",
                       "effect": "run_1/0", "args": {}, "deadline_ms": 60000})
        for _ in range(200):
            if len(client._conn._handler_tasks) == 2:
                break
            await asyncio.sleep(0.01)
        assert await asyncio.to_thread(thread_started.wait, 10)
        began = time.monotonic()
        await client.close()
        assert time.monotonic() - began < 2
        outcomes = await asyncio.gather(*calls, return_exceptions=True)
        assert all(isinstance(outcome, reins.ConnectionClosed) for outcome in outcomes), outcomes
        with pytest.raises(reins.ConnectionClosed):
            await reader
        assert subscription.error is not None and not subscription.ended
        assert await asyncio.to_thread(thread_saw_cancel.wait, 10)
        with pytest.raises(reins.ConnectionClosed):
            await client.events("run_1")
        await client.close()  # a second close is harmless
        for _ in range(100):
            if not other_tasks():
                break
            await asyncio.sleep(0.01)
        assert other_tasks() == [], other_tasks()
        fake.check()

    run(main())


def test_a_handler_cancelled_before_its_thread_starts_is_not_counted_as_running() -> None:
    """An executor drops a cancelled call that no thread took yet. The handler never runs, and nothing waits for
    it: a worker that counted it as running would never report a clean stop. Found by running the test suites
    side by side on a busy machine."""

    async def main() -> None:
        asyncio.get_running_loop().set_default_executor(ThreadPoolExecutor(1))
        entered, release = threading.Event(), threading.Event()
        ran: list[str] = []

        def holds() -> None:
            entered.set()
            release.wait(30)
            ran.append("holds")

        before = _peer.running_threads()
        first = asyncio.create_task(_peer.call_handler(holds))
        while not entered.is_set():
            await asyncio.sleep(0.01)
        second = asyncio.create_task(_peer.call_handler(ran.append, "second"))
        await asyncio.sleep(0.05)
        assert _peer.running_threads() == before + 2
        second.cancel()
        with pytest.raises(asyncio.CancelledError):
            await second
        assert _peer.running_threads() == before + 1
        # One that a thread took is counted until it returns, also after its cancellation.
        first.cancel()
        with pytest.raises(asyncio.CancelledError):
            await first
        assert _peer.running_threads() == before + 1
        release.set()
        assert before > 0 or await _peer.threads_stopped(10)
        assert ran == ["holds"] and _peer.running_threads() == before

    run(main())


def test_the_runtime_killed_under_a_subscription_a_stream_and_the_sync_client(runtime: str) -> None:
    """The runtime is killed (by the PID of the process this test started) while a subscription is read, a
    served model streams and a blocking call of the synchronous client waits in another thread: each fails
    with ConnectionClosed saying how the runtime ended, and nothing keeps running."""
    streaming = threading.Event()
    stopped = threading.Event()

    async def slow_model(call: reins.ModelCall, delta: Any) -> Any:
        try:
            for index in range(10_000):
                delta({"text": str(index)})
                streaming.set()
                await asyncio.sleep(0.01)
        except asyncio.CancelledError:
            stopped.set()
            raise
        return reins.ChatOutput(text="late")

    async def script(ctx: reins.ScriptContext) -> reins.Outcome:
        return ctx.success(await ctx.model("coder", reins.ChatRequest(messages=[reins.chat.user_text("go")])))

    client = reins.Client(runtime, models={"slow": slow_model}, controllers={"asks": reins.Script(script)}, logger=lambda text: None)
    snapshot = client.start(reins.Task(), reins.RunConfig(
        controller=reins.hosted("asks"), models={"coder": reins.ModelBinding(provider="slow")}))
    subscription = client.subscribe(snapshot.run)
    first = subscription.next(timeout=30)
    assert first.type == "run.started"
    assert streaming.wait(30)
    outcome: dict[str, Any] = {}

    def wait() -> None:
        try:
            client.wait(snapshot.run, timeout=60)
        except BaseException as exc:  # noqa: BLE001 - the outcome is checked below
            outcome["wait"] = exc

    waiter = threading.Thread(target=wait)
    waiter.start()
    time.sleep(0.2)
    process = client.aio._proc.process  # type: ignore[union-attr]
    import os

    os.kill(process.pid, 9)
    waiter.join(10)
    assert not waiter.is_alive()
    assert isinstance(outcome["wait"], reins.ConnectionClosed) and "killed by signal 9" in str(outcome["wait"]), outcome
    with pytest.raises(reins.ConnectionClosed):
        while True:
            subscription.next(timeout=10)
    assert stopped.wait(10)
    loop_thread = client._loop.thread
    with pytest.raises(reins.Error, match="killed by signal 9"):
        client.close()
    assert process.returncode == -9 and not loop_thread.is_alive()


# --- many concurrent calls --------------------------------------------------------------------------------------


def test_many_concurrent_calls_and_handlers_are_matched_by_id() -> None:
    """Two thousand calls in flight with their replies in random order, interleaved with five hundred served
    tool requests: every caller gets its own reply, every request its own answer."""

    async def echo(call: reins.ToolCall, progress: Any) -> Any:
        await asyncio.sleep(random.random() / 100)
        return {"n": call.args["n"]}

    def echo_thread(call: reins.ToolCall, progress: Any) -> Any:
        return {"n": call.args["n"]}

    async def main() -> None:
        random.seed(7)
        client, fake = await attach_fake(tools=[reins.Tool({"name": "echo", "description": "e"}, echo),
                                                reins.Tool({"name": "echo_thread", "description": "e"}, echo_thread)])
        count = 2000
        calls = [asyncio.create_task(client.events(f"run_{index}", after=index)) for index in range(count)]
        requests = [await fake.next() for _ in range(count)]
        random.shuffle(requests)
        for index, request in enumerate(requests):
            fake.send({"v": 1, "id": request["id"], "result": {"events": [], "next": request["params"]["after"],
                                                              "status": "running", "done": False}})
            if index % 4 == 0:
                tool = "echo" if index % 8 == 0 else "echo_thread"
                fake.send({"v": 1, "id": f"run_1/c{index}", "op": "invoke", "run": "run_1", "capability": f"tool:{tool}",
                           "effect": "run_1/0", "args": {"n": index}, "deadline_ms": 60000})
        pages: list[EventsPage] = await asyncio.gather(*calls)
        assert [page.next for page in pages] == list(range(count))
        replies = [await fake.next(timeout=30) for _ in range(count // 4)]
        assert sorted(int(reply["id"].split("/c")[1]) for reply in replies) == list(range(0, count, 4))
        assert all(reply["value"] == {"n": int(reply["id"].split("/c")[1])} for reply in replies)
        assert client._conn._calls == {} and client._conn._inbound == {}
        await client.close()
        fake.check()

    run(main())


# --- subscriptions --------------------------------------------------------------------------------------------


def test_a_slow_reader_holds_bounded_memory_and_loses_no_durable_event(monkeypatch: pytest.MonkeyPatch) -> None:
    """A reader that falls behind: the subscription never holds more than MAX_QUEUED_EVENTS durable events;
    beyond them it unsubscribes, and once the reader has read what it holds it subscribes again after the
    last one, so every durable event arrives once, in order; ephemeral ones are dropped and counted."""
    monkeypatch.setattr(aio, "MAX_QUEUED_EVENTS", 50)
    total = 130

    async def main() -> None:
        client, fake = await attach_fake()
        subscription = await subscribed(client, fake, "sub_1")
        seqs: list[int] = []
        ephemeral = 0
        deltas = 0

        async def drain() -> None:
            nonlocal ephemeral
            while subscription._queue:
                assert subscription._durable <= 50
                event = await subscription.__anext__()
                if event.is_ephemeral:
                    ephemeral += 1
                else:
                    seqs.append(event.seq)

        async def replay(sub: str, after: int) -> None:
            """What the runtime does for a subscription after after: every later event, then the end; the
            reader, which reads at most one of them meanwhile, unsubscribes when more than 51 come."""
            nonlocal deltas
            for seq in range(after + 1, total + 1):
                fake.send({"v": 1, "op": "event", "sub": sub, "event": custom(seq)})
                fake.send({"v": 1, "op": "event", "sub": sub, "event": delta(seq, "d")})
                deltas += 1
            fake.send({"v": 1, "op": "end", "sub": sub})
            if total - after > 51:
                unsubscribe = await fake.next()
                assert unsubscribe["op"] == "unsubscribe" and unsubscribe["params"] == {"sub": sub}, unsubscribe
                fake.send({"v": 1, "id": unsubscribe["id"], "result": {}})
                await asyncio.sleep(0.2)
                assert 49 <= subscription._durable <= 50, subscription._durable

        await replay("sub_1", 0)
        await drain()
        resubscribed = []
        number = 2
        while not subscription._finished:
            reading = asyncio.create_task(subscription.__anext__())
            request = await fake.next()
            assert request["op"] == "subscribe" and request["params"] == {"run": "run_1", "after": seqs[-1]}, (request, seqs[-1])
            resubscribed.append(request["params"]["after"])
            fake.send({"v": 1, "id": request["id"], "result": {"sub": f"sub_{number}"}})
            await replay(f"sub_{number}", request["params"]["after"])
            number += 1
            seqs.append((await reading).seq)
            await drain()
            if total - resubscribed[-1] <= 51:
                break
        async for event in subscription:
            if event.is_ephemeral:
                ephemeral += 1
            else:
                seqs.append(event.seq)
        assert seqs == list(range(1, total + 1)), seqs
        assert len(resubscribed) == 2 and resubscribed[0] == 50 and resubscribed[1] in (100, 101), resubscribed
        assert subscription.ended and subscription.cursor == total and subscription.id == "sub_3"
        # Ephemeral events are never sent again: those that came after the reader's queue overflowed (for a
        # subscription it had left) are not delivered.
        assert 50 <= ephemeral + subscription.dropped < deltas, (ephemeral, subscription.dropped, deltas)
        await client.close()
        fake.check()

    run(main())


def test_large_events_are_bounded_by_bytes(monkeypatch: pytest.MonkeyPatch) -> None:
    """The byte bound: events of 1 MiB each overflow a subscription bounded to 4 MiB after three of them,
    and one event larger than the bound is still held when nothing else is."""
    monkeypatch.setattr(aio, "MAX_QUEUED_BYTES", 4 << 20)

    async def main() -> None:
        client, fake = await attach_fake()
        subscription = await subscribed(client, fake, "sub_1")
        fake.send({"v": 1, "op": "event", "sub": "sub_1", "event": custom(1, "x" * (5 << 20))})
        for seq in range(2, 8):
            fake.send({"v": 1, "op": "event", "sub": "sub_1", "event": custom(seq, "y" * (1 << 20))})
        unsubscribe = await fake.next()
        assert unsubscribe["op"] == "unsubscribe", unsubscribe
        fake.send({"v": 1, "id": unsubscribe["id"], "result": {}})
        await asyncio.sleep(0.3)
        assert subscription._durable == 1 and subscription._bytes > (5 << 20)
        first = await subscription.__anext__()
        assert first.seq == 1 and subscription._bytes == 0
        reading = asyncio.create_task(subscription.__anext__())
        request = await fake.next()
        assert request["op"] == "subscribe" and request["params"]["after"] == 1, request
        fake.send({"v": 1, "id": request["id"], "result": {"sub": "sub_2"}})
        for seq in range(2, 8):
            fake.send({"v": 1, "op": "event", "sub": "sub_2", "event": custom(seq, "y" * (1 << 20))})
        fake.send({"v": 1, "op": "end", "sub": "sub_2"})
        unsubscribe = await fake.next()
        assert unsubscribe["op"] == "unsubscribe" and unsubscribe["params"] == {"sub": "sub_2"}, unsubscribe
        fake.send({"v": 1, "id": unsubscribe["id"], "result": {}})
        assert (await reading).seq == 2
        assert subscription._durable == 3 and subscription._bytes <= 4 << 20
        assert [(await subscription.__anext__()).seq for _ in range(3)] == [3, 4, 5]
        await subscription.close()
        await client.close()
        fake.check()

    run(main())


def test_large_ephemeral_events_are_bounded_by_bytes(monkeypatch: pytest.MonkeyPatch) -> None:
    """Ephemeral events have a byte budget of their own: deltas of 1 MiB each beyond 4 MiB of undelivered ones
    are dropped and counted, and the durable events around them are still delivered."""
    monkeypatch.setattr(aio, "MAX_QUEUED_BYTES", 4 << 20)

    async def main() -> None:
        client, fake = await attach_fake()
        subscription = await subscribed(client, fake, "sub_1")
        fake.send({"v": 1, "op": "event", "sub": "sub_1", "event": custom(1)})
        for _ in range(7):
            fake.send({"v": 1, "op": "event", "sub": "sub_1", "event": delta(1, "z" * (1 << 20))})
        fake.send({"v": 1, "op": "event", "sub": "sub_1", "event": custom(2)})
        fake.send({"v": 1, "op": "end", "sub": "sub_1"})
        while not subscription._finished:
            await asyncio.sleep(0.01)
        assert subscription._ephemeral_bytes <= 4 << 20
        events = [event async for event in subscription]
        assert [event.type for event in events] == ["custom"] + ["model.delta"] * 3 + ["custom"], [e.type for e in events]
        assert subscription.dropped == 4 and subscription.ended and subscription._ephemeral_bytes == 0
        await client.close()
        fake.check()

    run(main())


def test_concurrent_readers_of_an_overflowed_subscription_subscribe_once(monkeypatch: pytest.MonkeyPatch) -> None:
    """Two tasks read an overflowed subscription at once: one subscribe, not two (two would deliver every
    later event twice); each reader gets one of the events that follow."""
    monkeypatch.setattr(aio, "MAX_QUEUED_EVENTS", 2)

    async def main() -> None:
        client, fake = await attach_fake()
        subscription = await subscribed(client, fake, "sub_1")
        for seq in range(1, 5):
            fake.send({"v": 1, "op": "event", "sub": "sub_1", "event": custom(seq)})
        unsubscribe = await fake.next()
        assert unsubscribe["op"] == "unsubscribe", unsubscribe
        fake.send({"v": 1, "id": unsubscribe["id"], "result": {}})
        assert [(await subscription.__anext__()).seq for _ in range(2)] == [1, 2]
        readers = [asyncio.create_task(subscription.__anext__()) for _ in range(2)]
        request = await fake.next()
        assert request["op"] == "subscribe" and request["params"] == {"run": "run_1", "after": 2}, request
        await fake.silent(0.2)
        fake.send({"v": 1, "id": request["id"], "result": {"sub": "sub_2"}})
        for seq in (3, 4):
            fake.send({"v": 1, "op": "event", "sub": "sub_2", "event": custom(seq)})
        fake.send({"v": 1, "op": "end", "sub": "sub_2"})
        assert sorted([(await reader).seq for reader in readers]) == [3, 4]
        assert [event async for event in subscription] == [] and subscription.ended
        await fake.silent(0.1)
        await client.close()
        fake.check()

    run(main())


def test_subscriptions_closed_by_either_side() -> None:
    """The runtime ends a subscription while a reader waits; the host closes one while another task reads it
    and while it subscribes again after an overflow; notifications for unknown or closed subscriptions are
    ignored; close is idempotent and harmless after the connection ended."""

    async def main() -> None:
        client, fake = await attach_fake()
        # The runtime ends it while a reader waits.
        first = await subscribed(client, fake, "sub_1")
        reader = asyncio.create_task(first.__anext__())
        await asyncio.sleep(0.05)
        fake.send({"v": 1, "op": "end", "sub": "sub_1"})
        with pytest.raises(StopAsyncIteration):
            await reader
        assert first.ended and first.error is None
        await first.close()
        # The host closes it while another task waits: the reader stops, an unsubscribe is sent once.
        second = await subscribed(client, fake, "sub_2")
        reader = asyncio.create_task(second.__anext__())
        await asyncio.sleep(0.05)
        closing = asyncio.create_task(second.close())
        unsubscribe = await fake.next()
        assert unsubscribe["params"] == {"sub": "sub_2"}
        with pytest.raises(StopAsyncIteration):
            await reader
        fake.send({"v": 1, "op": "event", "sub": "sub_2", "event": custom(1)})
        fake.send({"v": 1, "op": "end", "sub": "sub_2"})
        fake.send({"v": 1, "op": "event", "sub": "sub_nobody", "event": custom(1)})
        fake.send({"v": 1, "id": unsubscribe["id"], "error": {"code": "not_found", "message": "gone"}})
        await closing
        await second.close()
        assert [event async for event in second] == [] and not second.ended
        # Closed while it subscribes again after an overflow: the new subscription is unsubscribed.
        aio_max = aio.MAX_QUEUED_EVENTS
        aio.MAX_QUEUED_EVENTS = 2
        try:
            third = await subscribed(client, fake, "sub_3")
            for seq in range(1, 4):
                fake.send({"v": 1, "op": "event", "sub": "sub_3", "event": custom(seq)})
            unsubscribe = await fake.next()
            assert unsubscribe["params"] == {"sub": "sub_3"}
            fake.send({"v": 1, "id": unsubscribe["id"], "result": {}})
            assert [(await third.__anext__()).seq for _ in range(2)] == [1, 2]
            reader = asyncio.create_task(third.__anext__())
            again = await fake.next()
            assert again["op"] == "subscribe" and again["params"]["after"] == 2
            await third.close()
            fake.send({"v": 1, "id": again["id"], "result": {"sub": "sub_4"}})
            with pytest.raises(StopAsyncIteration):
                await reader
            unsubscribe = await fake.next()
            assert unsubscribe["op"] == "unsubscribe" and unsubscribe["params"] == {"sub": "sub_4"}, unsubscribe
            fake.send({"v": 1, "id": unsubscribe["id"], "result": {}})
        finally:
            aio.MAX_QUEUED_EVENTS = aio_max
        # A subscription whose connection ended: queued events first, then the error; close is harmless.
        fourth = await subscribed(client, fake, "sub_5")
        fake.send({"v": 1, "op": "event", "sub": "sub_5", "event": custom(1)})
        await asyncio.sleep(0.05)
        fake.close()
        await asyncio.wait_for(client.wait_closed(), 10)
        assert (await fourth.__anext__()).seq == 1
        with pytest.raises(reins.ConnectionClosed):
            await fourth.__anext__()
        await fourth.close()
        await client.close()
        fake.check()

    run(main())


def test_resubscribing_against_the_runtime(runtime: str, tracer: Tracer, monkeypatch: pytest.MonkeyPatch) -> None:
    """The real runtime's replay: a reader that falls behind a run of many durable events, with a
    subscription bounded to seven, reads each event once, in order, through several subscriptions."""
    monkeypatch.setattr(aio, "MAX_QUEUED_EVENTS", 7)

    def checkpoints(call: reins.DecideCall) -> reins.Decision:
        step = call.state.get("step", 0) if isinstance(call.state, dict) else 0
        if step >= 40:
            return reins.Decision(reins.finish({"steps": step}), state={"step": step})
        return reins.Decision(reins.checkpoint(f"c{step}"), state={"step": step + 1}, emit=[reins.EmitItem("x_step", step)])

    async def main() -> None:
        client = await aio.connect(runtime, trace=tracer, logger=lambda text: None, controllers={"many": checkpoints})
        try:
            snapshot = await client.start(reins.Task(), reins.RunConfig(controller=reins.hosted("many")))
            done = await client.wait(snapshot.run, timeout=60)
            assert done.status == reins.Status.COMPLETED
            page = await client.events(snapshot.run, limit=1000)
            subscription = await client.subscribe(snapshot.run)
            seqs = []
            async for event in subscription:
                seqs.append(event.seq)
                await asyncio.sleep(0.002)
            assert seqs == [event.seq for event in page.events] and len(seqs) > 100
            assert subscription.ended and len(tracer.sent('"op":"subscribe"')) > 10
        finally:
            await client.close()
        tracer.check()

    run(main())


# --- what the runtime sends -------------------------------------------------------------------------------------


def test_extension_members_and_unknown_codes_are_kept() -> None:
    """Message-level x_ members on replies and notifications are accepted; an application error code and
    retryable/data survive; an unknown capability in hello is not negotiated."""

    async def main() -> None:
        fake_side: dict[str, Any] = {}

        async def answer_hello(fake: FakeRuntime) -> None:
            hello = await fake.next()
            fake.send({"v": 1, "id": hello["id"], "x_build": "abc",
                       "result": {"protocol": 1, "runtime": {"name": "fake", "version": "0"},
                                  "capabilities": ["model", "tool", "finish", "fail", "x_teleport"]}})

        import socket

        host_socket, fake_socket = socket.socketpair()
        host_reader, host_writer = await asyncio.open_connection(sock=host_socket)
        fake_reader, fake_writer = await asyncio.open_connection(sock=fake_socket)
        fake = FakeRuntime(fake_reader, fake_writer)
        answering = asyncio.create_task(answer_hello(fake))
        client = await aio.attach(host_reader, host_writer, logger=fake.logs.append)
        await answering
        assert "x_teleport" not in client.capabilities and client.capabilities == ["model", "tool", "finish", "fail"]
        asking = asyncio.create_task(client.result("run_1"))
        request = await fake.next()
        fake.send({"v": 1, "id": request["id"], "x_trace": {"span": [1, 2]}, "result": RESULT})
        assert (await asking).status == "running"
        asking = asyncio.create_task(client.cancel("run_1"))
        request = await fake.next()
        fake.send({"v": 1, "id": request["id"], "error": {"code": "x_quota", "message": "over quota", "retryable": True,
                                                         "data": {"limit": 3, "nested": {"é": [None]}}}})
        with pytest.raises(reins.Error) as failure:
            await asking
        assert (failure.value.code, failure.value.retryable, failure.value.data) == ("x_quota", True, {"limit": 3, "nested": {"é": [None]}})
        subscription = await subscribed(client, fake, "sub_1")
        fake.send({"v": 1, "op": "event", "sub": "sub_1", "x_hint": 1, "event": {**custom(1), "x_new": True}})
        fake.send({"v": 1, "op": "end", "sub": "sub_1", "x_why": "done"})
        events = [event async for event in subscription]
        assert subscription.ended and events[0].raw["x_new"] is True and fake_side == {}
        await client.close()
        fake.check()

    run(main())


def test_the_registry_codes_are_the_schemas() -> None:
    schema = json.loads(_schema.raw("common.schema.json"))
    codes = schema["$defs"]["ErrorCode"]
    enum = next(option["enum"] for option in codes["anyOf"] if "enum" in option)
    assert list(reins.CODES) == enum


@pytest.mark.parametrize("code", list(reins.CODES) + ["x_custom_code"])
def test_every_code_a_handler_raises_reaches_the_runtime(code: str) -> None:
    """A tool, a model, a policy and a controller that raise reins.Error with any registry code, and a tool
    and a model with an application code (section 4.4): the error reply carries that code, its retryable
    flag and its data, and validates."""

    def raise_it(*args: Any) -> Any:
        raise reins.Error(code, f"raised {code}", retryable=True, data={"code": code, "é": ["\U0001F600"]})

    async def main() -> None:
        client, fake = await attach_fake(
            tools=[reins.Tool({"name": "t", "description": "t"}, raise_it)],
            models={"m": raise_it}, policies={"p": raise_it}, controllers={"c": raise_it},
        )
        fake.send({"v": 1, "id": "i1", "op": "invoke", "run": "run_1", "capability": "tool:t", "effect": "run_1/0", "args": {}, "deadline_ms": 10000})
        fake.send({"v": 1, "id": "i2", "op": "invoke", "run": "run_1", "capability": "model:m", "effect": "run_1/0",
                   "args": {"messages": [{"role": "user", "content": "x"}]}, "options": {"role": "coder"}, "deadline_ms": 10000})
        fake.send({"v": 1, "id": "i3", "op": "invoke", "run": "run_1", "capability": "policy:p", "effect": "run_1/0",
                   "args": {"effect": "fs.read", "tool": "t", "args": {}, "args_hash": "sha256:00", "effects": []}, "deadline_ms": 10000})
        fake.send({"v": 1, "id": "d1", "op": "decide", "run": "run_1", "event": {"type": "start"}, "state": {}, "input": None})
        replies = {}
        for _ in range(4):
            reply = await fake.next()
            replies[reply["id"]] = reply
        if code.startswith("x_"):
            # Only tools and models may introduce application codes (the binding does not police the others).
            replies = {key: reply for key, reply in replies.items() if key in ("i1", "i2")}
        for reply in replies.values():
            assert reply["error"] == {"code": code, "message": f"raised {code}", "retryable": True,
                                      "data": {"code": code, "é": ["\U0001F600"]}}, reply
        await client.close()
        fake.check()

    run(main())


# --- served handlers ---------------------------------------------------------------------------------------------


def test_handlers_that_ignore_their_cancellation() -> None:
    """A coroutine that swallows CancelledError: at its deadline the request is answered deadline_exceeded
    all the same; a cancel notification gets no reply; the connection goes on; close waits for such a
    handler at most its timeout and reports it."""
    swallowed = []

    async def stubborn(call: Any, progress: Any) -> Any:
        while True:
            try:
                await asyncio.sleep(3600)
            except asyncio.CancelledError:
                swallowed.append(call.id)
                if len(swallowed) > 50:
                    raise

    async def main() -> None:
        logs: list[str] = []
        client, fake = await attach_fake(tools=[reins.Tool({"name": "stubborn", "description": "s"}, stubborn)],
                                         models={"stubborn": stubborn})
        client._conn._log = logs.append
        began = time.monotonic()
        fake.send({"v": 1, "id": "run_1/t", "op": "invoke", "run": "run_1", "capability": "tool:stubborn", "effect": "run_1/0", "args": {}, "deadline_ms": 300})
        fake.send({"v": 1, "id": "run_1/m", "op": "invoke", "run": "run_1", "capability": "model:stubborn", "effect": "run_1/0",
                   "args": {"messages": [{"role": "user", "content": "x"}]}, "options": {"role": "coder"}, "deadline_ms": 300})
        replies = {reply["id"]: reply for reply in [await fake.next(), await fake.next()]}
        elapsed = time.monotonic() - began
        assert 0.25 < elapsed < 3, elapsed
        assert error_code(replies["run_1/t"]) == "deadline_exceeded" and error_code(replies["run_1/m"]) == "deadline_exceeded", replies
        assert set(swallowed) == {"run_1/t", "run_1/m"}
        fake.send({"v": 1, "id": "run_1/c", "op": "invoke", "run": "run_1", "capability": "tool:stubborn", "effect": "run_1/0", "args": {}, "deadline_ms": 60000})
        await asyncio.sleep(0.1)
        fake.send({"v": 1, "op": "cancel", "id": "run_1/c"})
        await fake.silent(0.5)
        fake.send({"v": 1, "id": "r9", "op": "bogus"})
        assert (await fake.next())["id"] == "r9"
        assert len(client._conn._handler_tasks) == 3 and client._conn._inbound == {}
        client._shutdown_timeout = 0.3
        began = time.monotonic()
        await client.close()
        assert time.monotonic() - began < 3
        # The stubborn tasks are still running; stop them so the loop ends cleanly.
        for task in other_tasks():
            for _ in range(60):
                task.cancel()
                await asyncio.sleep(0)
        await asyncio.gather(*other_tasks(), return_exceptions=True)
        fake.check()

    run(main())


def test_handlers_that_return_what_cannot_be_sent() -> None:
    """Values nested too deeply, holding an unpaired surrogate, too large for a line, or of no JSON type:
    one error reply each with the handler kind's code; deltas that cannot be sent are dropped and the reply
    still comes; deltas after the reply are not sent."""
    after_reply: list[Any] = []

    def deep(call: Any, progress: Any) -> Any:
        value: Any = "bottom"
        for _ in range(100_000):
            value = [value]
        return value

    def surrogate(call: Any, progress: Any) -> Any:
        return {"text": "half \ud83d of a pair"}

    def too_large(call: Any, progress: Any) -> Any:
        return "x" * (_json.MAX_LINE + 1)

    def raw_bytes(call: Any, progress: Any) -> Any:
        return b"\x00\x01"

    def bad_deltas(call: Any, progress: Any) -> Any:
        progress({"text": "\udc00"})
        progress("y" * (_json.MAX_LINE + 1))
        progress({"ok": 1})
        after_reply.append(progress)
        return {"done": True}

    async def deep_state(call: reins.DecideCall) -> reins.Decision:
        value: Any = 0
        for _ in range(100_000):
            value = {"a": value}
        return reins.Decision(reins.finish(None), state={"deep": value})

    async def surrogate_output(call: reins.DecideCall) -> reins.Decision:
        return reins.Decision(reins.finish({"text": "\udfff"}))

    async def main() -> None:
        tools = [reins.Tool({"name": name, "description": name}, handler) for name, handler in
                 {"deep": deep, "surrogate": surrogate, "too_large": too_large, "bytes": raw_bytes, "bad_deltas": bad_deltas}.items()]
        client, fake = await attach_fake(tools=tools, models={"surrogate": surrogate},
                                         controllers={"deep_state": deep_state, "surrogate_output": surrogate_output})
        for name in ("deep", "surrogate", "too_large", "bytes"):
            fake.send({"v": 1, "id": f"run_1/{name}", "op": "invoke", "run": "run_1", "capability": f"tool:{name}",
                       "effect": "run_1/0", "args": {}, "deadline_ms": 30000})
            reply = await fake.next(timeout=30)
            assert reply["id"] == f"run_1/{name}" and error_code(reply) == "tool_failed", reply
        fake.send({"v": 1, "id": "run_1/m", "op": "invoke", "run": "run_1", "capability": "model:surrogate", "effect": "run_1/0",
                   "args": {"messages": [{"role": "user", "content": "x"}]}, "options": {"role": "coder"}, "deadline_ms": 30000})
        assert error_code(await fake.next()) == "model_failed"
        for name in ("deep_state", "surrogate_output"):
            fake.send({"v": 1, "id": f"d/{name}", "op": "decide", "run": "run_1", "controller": name,
                       "event": {"type": "start"}, "state": {}, "input": None})
            reply = await fake.next()
            assert reply["id"] == f"d/{name}" and error_code(reply) == "internal", reply
        fake.send({"v": 1, "id": "run_1/bd", "op": "invoke", "run": "run_1", "capability": "tool:bad_deltas",
                   "effect": "run_1/0", "args": {}, "deadline_ms": 30000})
        assert await fake.next() == {"v": 1, "id": "run_1/bd", "delta": {"ok": 1}}
        assert (await fake.next())["value"] == {"done": True}
        after_reply[0]({"late": True})
        await fake.silent(0.3)
        assert client.error is None
        await client.close()
        fake.check()

    run(main())


class Unprintable(Exception):
    """An exception without a string form."""

    def __str__(self) -> str:
        raise RuntimeError("no string")

    def __repr__(self) -> str:
        raise RuntimeError("no repr")


def test_exceptions_without_a_string_form_are_answered() -> None:
    """A handler (coroutine or thread, tool, model, controller, script) raising an exception whose __str__
    and __repr__ raise: one error reply each, with its kind's code; before the fix the outcome callback
    raised and the request was never answered."""

    async def coroutine(call: Any, progress: Any = None) -> Any:
        raise Unprintable()

    def thread(call: Any, progress: Any = None) -> Any:
        raise Unprintable()

    async def scripted(ctx: reins.ScriptContext) -> reins.Outcome:
        raise Unprintable()

    async def main() -> None:
        client, fake = await attach_fake(
            tools=[reins.Tool({"name": "coroutine", "description": "c"}, coroutine), reins.Tool({"name": "thread", "description": "t"}, thread)],
            models={"unprintable": coroutine},
            controllers={"coroutine": coroutine, "thread": thread, "script": reins.Script(scripted)},
        )
        want = {"tool:coroutine": "tool_failed", "tool:thread": "tool_failed", "model:unprintable": "model_failed"}
        for capability in want:
            model = capability.startswith("model:")
            fake.send({"v": 1, "id": capability, "op": "invoke", "run": "run_1", "capability": capability, "effect": "run_1/0",
                       "args": {"messages": []} if model else {}, **({"options": {"role": "coder"}} if model else {}), "deadline_ms": 30000})
        for name in ("coroutine", "thread", "script"):
            fake.send({"v": 1, "id": f"d/{name}", "op": "decide", "run": "run_1", "controller": name,
                       "event": {"type": "start"}, "state": {}, "input": None})
            want[f"d/{name}"] = "internal"
        replies = {}
        for _ in want:
            reply = await fake.next(timeout=10)
            replies[reply["id"]] = reply
        for request, code in want.items():
            assert error_code(replies[request]) == code, replies[request]
            assert "Unprintable that cannot be converted to a string" in replies[request]["error"]["message"], replies[request]
        await fake.silent(0.2)
        assert client.error is None
        await client.close()
        fake.check()

    run(main())


def test_decisions_and_results_that_would_not_validate() -> None:
    """An action with a member of the wrong type, a custom event that is not one, evidence whose members have
    the wrong types: one error reply each, with the path of the problem, instead of a line the runtime
    rejects (fake.check validates every line the binding sent)."""
    decisions = {
        "tool-name": reins.Decision(reins.Action(type="tool", name=5, args={})),  # type: ignore[arg-type]
        "no-name": reins.Decision(reins.Action(type="model", args={})),
        "emit-name": reins.Decision(reins.finish(None), emit=[{"name": 3}]),  # type: ignore[list-item]
    }
    controllers = {name: (lambda call, decision=decision: decision) for name, decision in decisions.items()}

    def evidence(call: Any, progress: Any) -> Any:
        return reins.ToolResult(value=1, evidence=[reins.Evidence(name="e", passed="yes")])  # type: ignore[arg-type]

    async def main() -> None:
        client, fake = await attach_fake(controllers=controllers, tools=[reins.Tool({"name": "evidence", "description": "e"}, evidence)])
        want = {"tool-name": "/action", "no-name": "/action", "emit-name": "/emit/0"}
        for name in decisions:
            fake.send({"v": 1, "id": name, "op": "decide", "run": "run_1", "controller": name,
                       "event": {"type": "start"}, "state": {}, "input": None})
            reply = await fake.next()
            assert reply["id"] == name and error_code(reply) == "internal", reply
            assert reply["error"]["message"].startswith("the decision is not valid: "), reply
            assert reply["error"]["data"]["path"].startswith(want[name]), reply
        fake.send({"v": 1, "id": "ev", "op": "invoke", "run": "run_1", "capability": "tool:evidence",
                   "effect": "run_1/0", "args": {}, "deadline_ms": 30000})
        reply = await fake.next()
        assert error_code(reply) == "tool_failed" and reply["error"]["data"]["path"] == "/evidence/0/passed", reply
        assert client.error is None
        await client.close()
        fake.check()

    run(main())


# --- the synchronous wrapper where an event loop runs -----------------------------------------------------------


def test_the_sync_client_refuses_a_running_event_loop(runtime: str) -> None:
    """Made inside a coroutine, the wrapper raises RuntimeError at once and starts nothing; made outside, it
    raises RuntimeError when a coroutine (on another loop, or a coroutine handler on its own loop) calls it,
    instead of blocking that loop or never returning; plain-function handlers, which run in threads, may
    use it; after close every call raises."""
    threads_before = threading.active_count()

    async def inside() -> None:
        with pytest.raises(RuntimeError, match="event loop is running"):
            reins.Client(runtime)

    run(inside())
    assert threading.active_count() == threads_before
    box: dict[str, reins.Client] = {}

    async def coroutine_tool(call: reins.ToolCall, progress: Any) -> Any:
        try:
            box["client"].events(call.run)
        except RuntimeError as exc:
            return {"refused": str(exc)}
        return {"refused": None}

    def thread_tool(call: reins.ToolCall, progress: Any) -> Any:
        return {"events": len(box["client"].events(call.run, limit=1000).events)}

    async def script(ctx: reins.ScriptContext) -> reins.Outcome:
        refused = await ctx.tool("in_loop")
        counted = await ctx.tool("in_thread")
        return ctx.success({"refused": refused.value["refused"], "events": counted.value["events"]})

    client = reins.Client(runtime, logger=lambda text: None, controllers={"probe": reins.Script(script)},
                          tools=[reins.Tool({"name": "in_loop", "description": "c"}, coroutine_tool),
                                 reins.Tool({"name": "in_thread", "description": "t"}, thread_tool)])
    box["client"] = client
    try:
        result = client.wait(client.start(reins.Task(), reins.RunConfig(controller=reins.hosted("probe"),
                                                                         tools=["in_loop", "in_thread"],
                                                                         policy=reins.static_policy(reins.ALLOW))).run, timeout=60)
        assert result.status == reins.Status.COMPLETED, result
        assert "its own event loop" in result.output["refused"] and result.output["events"] > 3, result.output

        async def elsewhere() -> None:
            with pytest.raises(RuntimeError, match="event loop is running"):
                client.events(result.run)
            with pytest.raises(RuntimeError, match="event loop is running"):
                client.close()

        run(elsewhere())
        assert client.result(result.run).status == reins.Status.COMPLETED
    finally:
        client.close()
    assert not client._loop.thread.is_alive()
    with pytest.raises(RuntimeError, match="closed"):
        client.events("anything")
    client.close()
    gc.collect()


# --- the worker SDK ---------------------------------------------------------------------------------------------


class Worker:
    """tests/workers/adversarial_worker.py with pipes, driven line by line; a thread reads its output."""

    def __init__(self) -> None:
        import os
        import queue
        import subprocess
        import sys

        from conftest import TESTS

        self.process = subprocess.Popen(
            [sys.executable, str(TESTS / "workers" / "adversarial_worker.py")],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            env={**os.environ, "PYTHONPATH": str(TESTS.parent / "src")},
        )
        self.lines: queue.Queue[bytes] = queue.Queue()
        self.reader = threading.Thread(target=self._read, daemon=True)
        self.reader.start()

    def _read(self) -> None:
        assert self.process.stdout is not None
        for line in self.process.stdout:
            self.lines.put(line)
        self.lines.put(b"")

    def send_bytes(self, data: bytes) -> None:
        assert self.process.stdin is not None
        self.process.stdin.write(data)
        self.process.stdin.flush()

    def send(self, message: Any) -> None:
        self.send_bytes(_json.dumps(message) + b"\n")

    def next(self, timeout: float = 10) -> dict[str, Any]:
        from conftest import validate_outbound

        line = self.lines.get(timeout=timeout)
        assert line, "the worker closed its output"
        validate_outbound(line.rstrip(b"\n"), worker=True)
        return _json.parse_line(line.rstrip(b"\n"))

    def silent(self, seconds: float) -> None:
        import queue

        try:
            line = self.lines.get(timeout=seconds)
        except queue.Empty:
            return
        raise AssertionError(f"the worker sent {line!r}")

    def end(self, timeout: float = 20) -> tuple[int, float, str]:
        """End its input; return its exit status, how long it took to exit, and its standard error."""
        assert self.process.stdin is not None and self.process.stderr is not None
        began = time.monotonic()
        self.process.stdin.close()
        code = self.process.wait(timeout=timeout)
        took = time.monotonic() - began
        self.reader.join(5)
        return code, took, self.process.stderr.read().decode("utf-8", "replace")


def invoke(id: str, tool: str, args: Any, deadline_ms: int = 60000) -> dict[str, Any]:
    return {"v": 1, "id": id, "op": "invoke", "run": "run_1", "capability": f"tool:{tool}", "effect": "run_1/1",
            "args": args, "deadline_ms": deadline_ms}


TEXT = "\u0000\u001f\u007f\"\\/\b\f\n\r\t\u2028\u2029 é" + "é\U0001F600\U0010FFFF\uFFFE שלום"


def test_a_worker_survives_malformed_input_and_keeps_text_exact() -> None:
    """Bytes that are not UTF-8, JSON that is not an object, a line longer than 16 MiB, a message without an
    id, CRLF line ends: described on standard error, and the worker goes on. Text round-trips exactly, a
    15 MiB argument too; an unpaired surrogate escape in a request is refused with its path."""
    worker = Worker()
    try:
        worker.send_bytes(b"\xff\xfe not utf-8\n")
        worker.send_bytes(b"[1, 2, 3]\n")
        worker.send_bytes(b"   \t\r\n")
        worker.send_bytes(b'{"v":1,"op":"invoke"' + b" " * (_json.MAX_LINE + 10) + b"}\n")
        worker.send({"v": 1, "op": "invoke", "run": "run_1"})
        worker.send_bytes(_json.dumps(invoke("crlf", "echo", {"a": 1})) + b"\r\n")
        assert worker.next() == {"v": 1, "id": "crlf", "value": {"a": 1}}
        args = {"text": TEXT, TEXT: [TEXT, {"": None, "\u0000": -0.0, "big": 9007199254740991, "f": 1.5e-7}]}
        worker.send(invoke("text", "echo", args))
        reply = worker.next()
        assert reply["id"] == "text" and _json.equal(reply["value"], args) and reply["value"]["text"] == TEXT
        big = "€" * (5 << 20)  # 15 MiB of UTF-8 in a line just under the limit
        worker.send(invoke("big", "echo", {"big": big}))
        assert worker.next(timeout=60)["value"]["big"] == big
        worker.send_bytes(b'{"v":1,"id":"half","op":"invoke","run":"run_1","capability":"tool:echo","effect":"run_1/1",'
                          b'"args":{"k":["ok","\\ud800"]},"deadline_ms":1000}\n')
        refused = worker.next()
        assert refused["id"] == "half" and refused["error"]["code"] == "invalid_message" and refused["error"]["data"]["path"] == "/args/k/1"
        worker.send(invoke("after", "echo", {}))
        assert worker.next()["id"] == "after"
    finally:
        code, _, stderr = worker.end()
    assert code == 0 and "the worker returned" in stderr, stderr
    assert stderr.count("adversarial-worker: reins:") >= 4, stderr
    assert "not valid UTF-8" in stderr and "not an object" in stderr and "longer than 16 MiB" in stderr, stderr


def test_a_worker_answers_once_what_cannot_be_sent() -> None:
    """A value too large for a line and half of a surrogate pair: tool_failed; a delta too large or not
    encodable is dropped and the call goes on; a value nested too deeply in the arguments is fine; an
    exception without a string form is answered and the worker serves on."""
    worker = Worker()
    try:
        worker.send(invoke("huge", "huge", {}))
        reply = worker.next(timeout=60)
        assert reply["id"] == "huge" and reply["error"]["code"] == "tool_failed" and "cannot be sent" in reply["error"]["message"], reply
        worker.send(invoke("surrogate", "surrogate", {}))
        reply = worker.next()
        assert reply["error"]["code"] == "tool_failed" and "surrogate" in reply["error"]["message"], reply
        worker.send(invoke("spam", "spam", {}))
        assert worker.next(timeout=60) == {"v": 1, "id": "spam", "delta": {"ok": True}}
        assert worker.next() == {"v": 1, "id": "spam", "value": {"done": True}}
        deep = '{"a":' * 120 + "1" + "}" * 120
        worker.send_bytes(('{"v":1,"id":"deep","op":"invoke","run":"run_1","capability":"tool:echo","effect":"run_1/1",'
                           '"args":' + deep + ',"deadline_ms":1000}\n').encode())
        assert worker.next()["id"] == "deep"
        worker.send(invoke("unprintable", "unprintable", {}))
        reply = worker.next()
        assert reply["error"] == {"code": "tool_failed", "message": "a Unprintable that cannot be converted to a string"}, reply
        worker.send(invoke("after", "echo", {"still": "here"}))
        assert worker.next() == {"v": 1, "id": "after", "value": {"still": "here"}}
    finally:
        code, _, stderr = worker.end()
    assert code == 0, stderr
    assert stderr.count("cannot be sent") >= 2, stderr


def test_a_worker_with_a_handler_that_never_returns() -> None:
    """A coroutine that ignores its cancellation: answered deadline_exceeded at its deadline, a cancel gets
    no reply, the worker serves on; at the end of its input it waits the grace (1 s) and exits with 0
    without returning from serve."""
    worker = Worker()
    try:
        began = time.monotonic()
        worker.send(invoke("late", "stubborn", {}, deadline_ms=300))
        reply = worker.next()
        assert reply["id"] == "late" and reply["error"]["code"] == "deadline_exceeded" and 0.25 < time.monotonic() - began < 5
        worker.send(invoke("cancelled", "stubborn", {}))
        time.sleep(0.2)
        worker.send({"v": 1, "op": "cancel", "id": "cancelled"})
        worker.silent(0.5)
        worker.send(invoke("still", "echo", {"x": 1}))
        assert worker.next()["value"] == {"x": 1}
    finally:
        code, took, stderr = worker.end()
    assert code == 0 and 0.9 <= took < 10, (code, took, stderr)
    assert "stubborn late ignored a cancellation" in stderr and "stubborn cancelled ignored a cancellation" in stderr
    assert "did not return" in stderr and "the worker returned" not in stderr, stderr


def test_a_worker_cancels_a_controller_at_its_deadline() -> None:
    """The worker SDK serves a decide request with deadline_ms (capability deadline, section 6.1) as the host
    does: the controller's task is cancelled at the deadline and the request answered deadline_exceeded. The
    worker offers the capability."""
    worker = Worker()
    try:
        worker.send({"v": 1, "id": "hello", "op": "hello", "protocol": {"min": 1, "max": 1},
                     "runtime": {"name": "test", "version": "0"}, "capabilities": list(reins.ALL_CAPABILITIES)})
        assert "deadline" in worker.next()["result"]["capabilities"]
        began = time.monotonic()
        worker.send({"v": 1, "id": "run_1/0", "op": "decide", "run": "run_1", "controller": "stall", "input": None,
                     "state": {}, "event": {"type": "start"}, "deadline_ms": 300})
        reply = worker.next()
        elapsed = time.monotonic() - began
        assert reply["id"] == "run_1/0" and reply["error"]["code"] == "deadline_exceeded", reply
        assert 0.25 < elapsed < 5, elapsed
    finally:
        code, _, stderr = worker.end()
    assert code == 0, stderr
    assert "stall run_1/0 deadline_ms=300" in stderr and "stall run_1/0 was cancelled" in stderr, stderr
