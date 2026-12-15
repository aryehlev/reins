"""The host API against the real runtime: hello, start, events, result, cancel, errors."""

from __future__ import annotations

import asyncio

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
            assert not client.has_capability(reins.Capability.CHILDREN)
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
