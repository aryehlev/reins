"""Policies served by workers under the real runtime (protocol sections 7.8, 9 and 11.6, revision 1.4): the
policy worker tests/workers/policy_worker.py as a process worker over pipes and as a remote worker over HTTP,
and a host over HTTP that serves its own policies as its remote worker (``policies=`` of ``connect_http``).
Each run names its policy with ``reins.worker_policy``: allow, deny and defer, a query that reaches the run's
decide deadline (deny), and a query whose run is cancelled (the runtime cancels it, the handler sees
``query.cancelled``)."""

from __future__ import annotations

import asyncio
import os
import subprocess
import sys
import time
from pathlib import Path
from typing import Any, Callable, Iterator

import pytest

import reins
from reins import aio, worker
from reins.events import PolicyDecided

from conftest import TERMINATED, TESTS, run
from http_runtime import HttpRuntime, Principal

WORKER = TESTS / "workers" / "policy_worker.py"
SRC = str(TESTS.parent / "src")


def policy_tools() -> list[reins.Tool]:
    """The tools the runs call, served by the host; none has an effect."""
    tools = []
    for name in ("note", "erase", "ask"):

        def done(call: reins.ToolCall, progress: Any, name: str = name) -> reins.ToolResult:
            return reins.ToolResult({"done": name})

        tools.append(reins.tool(name, description=f"The tool {name}.", input_schema={"type": "object"}, effects=[],
                                idempotent=True)(done))
    return tools


def call_each(*tools: str) -> reins.Script:
    """A host controller that calls each tool in turn and finishes with what became of each: ``done``, or the
    code of the error the call failed with."""

    async def script(ctx: reins.ScriptContext) -> reins.Outcome:
        outcome: dict[str, str] = {}
        for name in tools:
            try:
                await ctx.tool(name, {})
                outcome[name] = "done"
            except reins.Error as error:
                outcome[name] = error.code
        return ctx.success(outcome)

    return reins.Script(script)


def host_options() -> dict[str, Any]:
    """What a host serves for the runs: the controllers ``each`` and ``note`` and the tools."""
    return {"controllers": {"each": call_each("note", "erase", "ask"), "note": call_each("note")}, "tools": policy_tools()}


def process_worker(dir: Path) -> reins.Worker:
    return reins.Worker(command=[sys.executable, str(WORKER), str(dir)], env={"PYTHONPATH": SRC})


async def policy_decisions(client: aio.Client, run_id: str) -> list[tuple[str, str, str | None]]:
    """The tool, decision and reason of the run's policy.decided events."""
    events = (await client.events(run_id, limit=1000)).events
    return [(event.tool, event.decision, event.reason) for event in events if isinstance(event, PolicyDecided)]


async def wait_for(check: Callable[[], bool], what: str, limit: float = 20) -> None:
    deadline = time.monotonic() + limit
    while not check():
        if time.monotonic() > deadline:
            raise AssertionError(f"{what} within {limit}s")
        await asyncio.sleep(0.02)


async def read_file(dir: Path, name: str) -> str:
    """The file of the policy worker's directory, once a whole line was written: the worker creates the file
    before it writes to it, so the file can exist and still be empty."""

    def written() -> bool:
        return (dir / name).exists() and (dir / name).read_text().endswith("\n")

    await wait_for(written, f"the policy worker did not write {name}")
    return (dir / name).read_text()


def config(policy: reins.PolicyConfig, workers: dict[str, reins.Worker], controller: str, tools: list[str],
           deadlines: reins.Deadlines | None = None) -> reins.RunConfig:
    return reins.RunConfig(controller=reins.hosted(controller), tools=tools, workers=workers, policy=policy,
                           deadlines=deadlines)


async def play_review(client: aio.Client, policy: reins.PolicyConfig, workers: dict[str, reins.Worker],
                      dir: Path | None) -> None:
    """A run whose policy is review: note is allowed, erase denied, and ask deferred to a person, who allows
    it."""
    snapshot = await client.start(reins.Task(), config(policy, workers, "each", ["note", "erase", "ask"]))
    pending = await client.wait(snapshot.run, timeout=60)
    assert pending.status == reins.Status.AWAITING_APPROVAL, pending
    assert [request.tool for request in pending.pending] == ["ask"], pending
    await client.resolve(snapshot.run, pending.pending[0].id, reins.allow())
    result = await client.wait(snapshot.run, timeout=60)
    assert result.status == reins.Status.COMPLETED, result
    assert result.output == {"note": "done", "erase": reins.Code.DENIED, "ask": "done"}
    assert await policy_decisions(client, snapshot.run) == [
        ("note", "allow", "reviewed"),
        ("erase", "deny", "erasing needs a person"),
        ("ask", "defer", "a person decides"),
    ]
    if dir is not None:
        assert await read_file(dir, "review.log") == "note\nerase\nask\n"


async def play_deadline(client: aio.Client, policy: reins.PolicyConfig, workers: dict[str, reins.Worker],
                        dir: Path | None) -> None:
    """A run whose policy never answers, with a decide deadline of 1.5 s: the query denies at its deadline,
    and the handler stops. It learns it from its own deadline or from the runtime, which cancels a query it
    stopped waiting for (over HTTP: refuses the renewal of its lease), whichever comes first."""
    snapshot = await client.start(reins.Task(), config(policy, workers, "note", ["note"], reins.Deadlines(decide_ms=1500)))
    result = await client.wait(snapshot.run, timeout=60)
    assert result.status == reins.Status.COMPLETED, result
    assert result.output == {"note": reins.Code.DENIED}
    decisions = await policy_decisions(client, snapshot.run)
    assert [(tool, decision) for tool, decision, _ in decisions] == [("note", "deny")], decisions
    if dir is not None:
        assert await read_file(dir, "slow.ended") in ("deadline\n", "cancelled\n")


async def play_cancel(client: aio.Client, policy: reins.PolicyConfig, workers: dict[str, reins.Worker],
                      dir: Path | None, asked: Callable[[], bool]) -> None:
    """A run whose policy never answers, cancelled while the query waits: the runtime cancels the query,
    which the handler sees, and the tool never runs."""
    snapshot = await client.start(reins.Task(), config(policy, workers, "note", ["note"]))
    await wait_for(asked, "the policy was not asked")
    cancelled = await client.cancel(snapshot.run)
    assert cancelled.status == reins.Status.CANCELLED, cancelled
    if dir is not None:
        assert await read_file(dir, "slow.ended") == "cancelled\n"
    events = (await client.events(snapshot.run, limit=1000)).events
    assert [event.type for event in events] == ["run.started", "step.decided", "run.cancelled"]


async def connect_pipes(runtime: str, **options: Any) -> aio.Client:
    return await aio.connect(runtime, **host_options(), **options)


def test_a_process_worker_serves_the_policy_of_a_run(runtime: str, tmp_path: Path) -> None:
    """The runtime starts the policy worker from config.workers, offers it the worker capability policies,
    and asks its policy review about each tool call of the run."""

    async def main() -> None:
        client = await connect_pipes(runtime)
        try:
            assert client.has_capability(reins.Capability.WORKER_POLICIES)
            await play_review(client, reins.worker_policy("guard", "review"), {"guard": process_worker(tmp_path)}, tmp_path)
        finally:
            await client.close()

    run(main(), timeout=120)


def test_a_process_worker_policy_that_does_not_answer_denies(runtime: str, tmp_path: Path) -> None:
    """A policy query ends at the run's decide deadline with deny; the handler's query.cancelled is set."""

    async def main() -> None:
        client = await connect_pipes(runtime)
        try:
            await play_deadline(client, reins.worker_policy("guard", "slow"), {"guard": process_worker(tmp_path)}, tmp_path)
        finally:
            await client.close()

    run(main(), timeout=120)


def test_cancelling_a_run_cancels_the_process_worker_policy_query(runtime: str, tmp_path: Path) -> None:
    """The runtime sends the worker cancel for the query of a run that is cancelled: the handler, a plain
    function in a thread, sees query.cancelled before the query's deadline."""

    async def main() -> None:
        client = await connect_pipes(runtime)
        try:
            await play_cancel(client, reins.worker_policy("guard", "slow"), {"guard": process_worker(tmp_path)}, tmp_path,
                              (tmp_path / "slow.log").exists)
        finally:
            await client.close()

    run(main(), timeout=120)


def test_a_pipe_host_without_worker_policies_cannot_name_a_worker_policy(runtime: str, tmp_path: Path) -> None:
    """A host whose hello does not offer worker_policies (explicit capabilities without it) gets
    unsupported_capability; a policy the worker does not serve fails the start at /config/policy/name."""
    workers = {"guard": process_worker(tmp_path)}

    async def main() -> None:
        client = await connect_pipes(runtime, capabilities=list(reins.SCRIPT_CAPABILITIES))
        try:
            assert not client.has_capability(reins.Capability.WORKER_POLICIES)
            with pytest.raises(reins.Error) as refused:
                await client.start(reins.Task(), config(reins.worker_policy("guard", "review"), workers, "note", ["note"]))
            assert refused.value.code == reins.Code.UNSUPPORTED_CAPABILITY
            assert refused.value.data["capability"] == reins.Capability.WORKER_POLICIES
        finally:
            await client.close()
        offering = await connect_pipes(runtime)
        try:
            with pytest.raises(reins.Error) as unknown:
                await offering.start(reins.Task(), config(reins.worker_policy("guard", "absent"), workers, "note", ["note"]))
            assert unknown.value.code == reins.Code.VALIDATION_FAILED
            assert unknown.value.data["path"] == "/config/policy/name"
        finally:
            await offering.close()

    run(main(), timeout=120)


@pytest.fixture
def server(runtime: str, tmp_path: Path) -> Iterator[HttpRuntime]:
    """A runtime that serves HTTP, with the principal host (whose remote worker is py-host) and the principal
    workers (whose remote worker is py-guard). Short leases make a leased query learn of a cancellation
    within a second."""
    server = HttpRuntime(
        runtime=runtime,
        dir=tmp_path / "http",
        principals=[Principal("host", host=True, workers=["py-host"]), Principal("workers", workers=["py-guard"])],
        http={"lease_ms": 1000, "heartbeat_ms": 1000},
    ).start()
    yield server
    server.close()


def test_a_remote_worker_serves_the_policy_of_a_run(server: HttpRuntime, tmp_path: Path) -> None:
    """worker.serve_http announces the policy worker twice (the second time with provides.policies, once the
    answer listed the worker capability policies), and the runtime leases each policy query to it: allow,
    deny and defer, a query that reaches its deadline, and a query whose run is cancelled, which the worker
    learns when the renewal of its lease is refused."""
    dir = tmp_path / "worker"
    dir.mkdir()
    env = {
        **os.environ,
        "PYTHONPATH": SRC,
        worker.URL_ENV: server.endpoint,
        worker.TOKEN_FILE_ENV: server.token_file("workers"),
        worker.WORKER_ENV: "py-guard",
    }
    process = subprocess.Popen([sys.executable, str(WORKER), str(dir)], env=env, stdin=subprocess.DEVNULL,
                               stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    try:
        assert process.stdout is not None
        assert process.stdout.readline().rstrip() == b"ready"
        workers = {"py-guard": reins.remote_worker()}

        async def main() -> None:
            client = await aio.connect_http(server.endpoint, server.tokens["host"], worker="py-host",
                                            logger=lambda text: None, **host_options())
            try:
                await play_review(client, reins.worker_policy("py-guard", "review"), workers, dir)
                await play_deadline(client, reins.worker_policy("py-guard", "slow"), workers, dir)
                for name in ("slow.log", "slow.ended"):
                    (dir / name).unlink()
                await play_cancel(client, reins.worker_policy("py-guard", "slow"), workers, dir, (dir / "slow.log").exists)
            finally:
                await client.close()

        run(main(), timeout=180)
        process.terminate()
        assert process.wait(15) == TERMINATED
    finally:
        if process.poll() is None:
            process.kill()
            process.wait()
        stderr = process.stderr.read().decode() if process.stderr else ""
        for token in server.tokens.values():
            assert token not in stderr


def test_connect_http_serves_its_policies_as_its_remote_worker(server: HttpRuntime) -> None:
    """A host over HTTP serves its policies through its own remote worker (policies= of connect_http), and
    its runs name them with reins.worker_policy. The query carries its deadline; a coroutine handler is
    cancelled at the deadline or when its run is cancelled, and query.cancelled is set then."""
    asked: list[str] = []
    ended: list[tuple[str, bool]] = []
    deadlines: list[float | None] = []

    async def review(query: reins.PolicyQuery) -> reins.PolicyDecision:
        asked.append(query.tool)
        if query.tool == "erase":
            return reins.policy_deny("erasing needs a person")
        if query.tool == "ask":
            return reins.policy_defer("a person decides")
        return reins.policy_allow("reviewed")

    async def slow(query: reins.PolicyQuery) -> reins.PolicyDecision:
        asked.append("slow:" + query.tool)
        deadlines.append(query.remaining())
        try:
            await asyncio.Event().wait()
        except asyncio.CancelledError:
            remaining = query.remaining()
            ended.append(("cancelled" if remaining is not None and remaining > 0 else "deadline", query.cancelled.is_set()))
            raise
        raise AssertionError("unreachable")

    async def main() -> None:
        client = await aio.connect_http(server.endpoint, server.tokens["host"], worker="py-host", logger=lambda text: None,
                                        policies={"review": review, "slow": slow}, **host_options())
        try:
            # The answer to the announcements lists the worker capability policies; the host capability
            # worker_policies is in effect over HTTP.
            assert client.hello is not None and reins.Capability.POLICIES in client.hello.capabilities
            assert client.has_capability(reins.Capability.WORKER_POLICIES)
            workers = {"py-host": reins.remote_worker()}

            await play_review(client, reins.worker_policy("py-host", "review"), workers, None)
            assert asked == ["note", "erase", "ask"]

            await play_deadline(client, reins.worker_policy("py-host", "slow"), workers, None)
            assert asked[3:] == ["slow:note"]
            # The query's deadline is the run's decide deadline of 1.5 s.
            assert deadlines[0] is not None and 0 < deadlines[0] <= 1.5, deadlines
            await wait_for(lambda: len(ended) == 1, "the handler was not cancelled")
            # Its own deadline, or the refused renewal of the lease the runtime stopped waiting for.
            assert ended[0][1] is True, ended

            await play_cancel(client, reins.worker_policy("py-host", "slow"), workers, None, lambda: len(asked) == 5)
            await wait_for(lambda: len(ended) == 2, "the handler was not cancelled after the run was cancelled")
            assert ended[1] == ("cancelled", True), ended
        finally:
            await client.close()

    run(main(), timeout=180)
