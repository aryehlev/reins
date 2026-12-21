"""Policies served by workers (protocol revision 1.4, sections 3.3, 7.2, 7.8, 9, 11.6 and 13), played with wire
fakes: a worker lists the worker capability ``policies`` and its policies only when the runtime negotiated the
capability (in the runtime's hello on a pipe; in the response to a first announcement over HTTP, after which it
announces again), serves policy queries with their deadline and cancellation, and the host side names such a
policy with ``reins.worker_policy`` and offers the host capability ``worker_policies``."""

from __future__ import annotations

import asyncio
import json
import os
import socket
import threading
from typing import Any

import reins
from reins import _json, _schema, aio, worker

from conftest import run, time_limit, validate_outbound
from http_runtime import new_token
from test_fake import FakeRuntime
from test_http_faults import Conn, LeaseServer, answer

HASH = "sha256:" + "0" * 64


def policy_query(id: str, name: str, deadline_ms: int = 10000) -> dict[str, Any]:
    """An invoke of policy:<name> as the runtime sends it (section 7.8)."""
    return {"v": 1, "op": "invoke", "id": id, "capability": "policy:" + name, "run": "run_1", "deadline_ms": deadline_ms,
            "args": {"effect": "run_1/3", "tool": "fs.write", "args": {"path": "a.txt"}, "args_hash": HASH,
                     "effects": ["fs.write"], "paths": ["a.txt"]}}


def hello(id: str, capabilities: list[str]) -> dict[str, Any]:
    return {"v": 1, "id": id, "op": "hello", "protocol": {"min": 1, "max": 1},
            "runtime": {"name": "fake", "version": "0"}, "capabilities": capabilities}


def review(query: reins.PolicyQuery) -> reins.PolicyDecision:
    return reins.PolicyDecision(reins.DEFER, f"{query.run} {query.tool}", deadline_ms=5000)


class PipeRuntime:
    """The runtime's side of a worker served by worker.serve_async on two pipes. The worker's output is read
    in a daemon thread, which ends when the worker's end of the pipe is closed; close() ends everything, also
    after a failure."""

    def __init__(self, **options: Any):
        self.to_worker_read, self.to_worker = os.pipe()
        self.from_worker, self.from_worker_write = os.pipe()
        self.logs: list[str] = []
        self.task = asyncio.get_running_loop().create_task(worker.serve_async(
            read_fd=self.to_worker_read, write_fd=self.from_worker_write, log=self.logs.append, grace=2.0, **options))
        self.buffer = b""
        self.open = [self.to_worker, self.to_worker_read, self.from_worker, self.from_worker_write]
        self.loop = asyncio.get_running_loop()
        self.output: asyncio.Queue[bytes] = asyncio.Queue()
        self.reader = threading.Thread(target=self._read_output, daemon=True)
        self.reader.start()

    def send(self, message: Any) -> None:
        os.write(self.to_worker, _json.dumps_text(message).encode() + b"\n")

    def _read_output(self) -> None:
        # In a thread: the event loop of Windows cannot wait for a pipe's descriptor.
        while True:
            chunk = os.read(self.from_worker, 1 << 16)
            self.loop.call_soon_threadsafe(self.output.put_nowait, chunk)
            if not chunk:
                return

    async def next(self, timeout: float = 10) -> dict[str, Any]:
        async with time_limit(timeout):
            while b"\n" not in self.buffer:
                chunk = await self.output.get()
                assert chunk, f"the worker closed its output ({self.logs})"
                self.buffer += chunk
        line, _, self.buffer = self.buffer.partition(b"\n")
        validate_outbound(line, worker=True)
        return _json.parse_line(line)

    def _close(self, fd: int) -> None:
        if fd in self.open:
            self.open.remove(fd)
            os.close(fd)

    async def end(self) -> bool:
        self._close(self.to_worker)
        try:
            return await asyncio.wait_for(self.task, 20)
        finally:
            await self.close()

    async def close(self) -> None:
        """Ends the worker's input, stops the worker if it is still serving and closes every pipe."""
        self._close(self.to_worker)
        if not self.task.done():
            self.task.cancel()
            await asyncio.gather(self.task, return_exceptions=True)
        self._close(self.from_worker_write)
        await asyncio.to_thread(self.reader.join)
        for fd in list(self.open):
            self._close(fd)


def test_policies_are_listed_only_when_offered() -> None:
    """A worker that serves policies lists the worker capability ``policies`` and ``provides.policies`` only
    when the runtime's hello offered the capability, and answers a policy query only then; a later hello
    without it withdraws them; a worker without policies never lists the capability."""

    async def main() -> None:
        runtime = PipeRuntime(policies={"review": review}, tools=[], capabilities=["model", "tool", "policies"])
        try:
            await listed(runtime)
        finally:
            await runtime.close()
        plain = PipeRuntime(tools=[], models={"echo": lambda call, delta: "x"})
        try:
            plain.send(hello("h", ["model", "tool", "policies"]))
            result = (await plain.next())["result"]
            assert "policies" not in result["capabilities"] and "policies" not in result["provides"], result
            assert await plain.end()
        finally:
            await plain.close()

    async def listed(runtime: PipeRuntime) -> None:
        runtime.send(hello("h1", ["model", "tool"]))
        result = (await runtime.next())["result"]
        assert "policies" not in result["capabilities"] and "policies" not in result["provides"], result
        runtime.send(policy_query("run_1/3/policy", "review"))
        refused = await runtime.next()
        assert refused["error"]["code"] == "unsupported_capability", refused

        runtime.send(hello("h2", ["model", "tool", "policies"]))
        result = (await runtime.next())["result"]
        assert result["capabilities"] == ["model", "tool", "policies"] and result["provides"]["policies"] == [{"name": "review"}], result
        runtime.send(policy_query("run_1/4/policy", "review"))
        reply = await runtime.next()
        assert reply == {"v": 1, "id": "run_1/4/policy", "value": {"decision": "defer", "reason": "run_1 fs.write", "deadline_ms": 5000}}
        runtime.send(policy_query("run_1/5/policy", "other"))
        assert (await runtime.next())["error"]["code"] == "unsupported_capability"

        runtime.send(hello("h3", ["model"]))
        result = (await runtime.next())["result"]
        assert "policies" not in result["provides"] and "policies" not in result["capabilities"]
        runtime.send(policy_query("run_1/6/policy", "review"))
        assert (await runtime.next())["error"]["code"] == "unsupported_capability"
        assert await runtime.end()

    run(main())


def test_policy_queries_end_at_their_deadline_and_on_cancel() -> None:
    """A policy query's handler is cancelled at its deadline_ms (the reply is deadline_exceeded, which the
    runtime counts as deny) and by a cancel notification (nothing is sent for it); the worker goes on."""
    ended: list[str] = []

    async def waits(query: reins.PolicyQuery) -> reins.PolicyDecision:
        try:
            await asyncio.sleep(60)
        except asyncio.CancelledError:
            ended.append(query.effect)
            raise
        return reins.policy_allow()

    async def main() -> None:
        runtime = PipeRuntime(policies={"waits": waits, "review": review})
        try:
            await queries(runtime)
        finally:
            await runtime.close()

    async def queries(runtime: PipeRuntime) -> None:
        runtime.send(hello("h", ["policies"]))
        await runtime.next()
        loop = asyncio.get_running_loop()
        began = loop.time()
        runtime.send(policy_query("run_1/3/policy", "waits", deadline_ms=300))
        late = await runtime.next()
        assert late["id"] == "run_1/3/policy" and late["error"]["code"] == "deadline_exceeded" and loop.time() - began < 5, late
        async with time_limit(10):
            while not ended:
                await asyncio.sleep(0.01)

        runtime.send(policy_query("run_1/4/policy", "waits", deadline_ms=600000))
        await asyncio.sleep(0.1)
        runtime.send({"v": 1, "op": "cancel", "id": "run_1/4/policy"})
        async with time_limit(10):
            while len(ended) < 2:
                await asyncio.sleep(0.01)
        runtime.send(policy_query("run_1/5/policy", "review"))
        assert (await runtime.next())["id"] == "run_1/5/policy"
        assert await runtime.end()

    run(main())


class PolicyLeaseServer(LeaseServer):
    """A lease endpoint whose announcement response lists ``capabilities``, that records the announcements, and
    answers a lease with 409 conflict (hello_required) when the queue holds HELLO_REQUIRED."""

    HELLO_REQUIRED = "hello_required"

    def __init__(self, capabilities: list[str]):
        super().__init__()
        self.capabilities = capabilities
        self.announcements: list[dict[str, Any]] = []
        self.handle = self._policy_handle

    async def _policy_handle(self, request: dict[str, Any], conn: Conn) -> None:
        path = request["target"]
        if path.endswith("/hello"):
            self.announcements.append(json.loads(request["body"]))
            await conn.write(answer(200, json.dumps({"protocol": 1, "runtime": {"name": "fake", "version": "0"}, "capabilities": self.capabilities})))
        elif path.endswith("/lease") and self.queue and self.queue[0] == self.HELLO_REQUIRED:
            self.queue.pop(0)
            await conn.write(answer(409, '{"error":{"code":"conflict","message":"announce first","data":{"reason":"hello_required"}}}'))
        else:
            await self._lease_handle(request, conn)

    def offer_query(self, lease: str, name: str) -> None:
        self.offer(lease, 30000, policy_query(f"run_1/{lease}/policy", name))


def deny(query: reins.PolicyQuery) -> reins.PolicyDecision:
    return reins.policy_deny(f"{query.run} {query.tool}")


@reins.tool("text.words", input_schema={"type": "object"}, idempotent=True)
def words(call: reins.ToolCall, progress: Any) -> Any:
    return {"words": len(str(call.args.get("text", "")).split())}


def check_double_announcement(announcements: list[dict[str, Any]]) -> None:
    assert len(announcements) == 2, announcements
    first, second = announcements
    for announcement in (first, second):
        assert "policies" in announcement["capabilities"] and "durable_leases" in announcement["capabilities"], announcement
        assert [tool["name"] for tool in announcement["provides"]["tools"]] == ["text.words"]
    assert "policies" not in first["provides"] and second["provides"]["policies"] == [{"name": "review"}]
    assert first["capabilities"] == second["capabilities"]
    for announcement in (first, second):
        _schema.default().check(_schema.definition("adapter.schema.json", "WorkerAnnouncement"), announcement)


def test_a_remote_worker_announces_its_policies_twice() -> None:
    """serve_http_async announces first with the worker capability ``policies`` and without
    ``provides.policies``, and again with them once the response lists ``policies``; a leased policy query is
    answered with the decision; after a lease answered hello_required both announcements are made again."""

    async def main() -> None:
        async with PolicyLeaseServer(["tool", "finish", "fail", "durable_leases", "policies"]) as server:
            stop = asyncio.Event()
            ready = asyncio.Event()
            serving = asyncio.create_task(worker.serve_http_async(
                server.url, token=new_token(), worker="w", tools=[words], policies={"review": deny},
                log=lambda text: None, ready=lambda hello: ready.set(), stop=stop))
            try:
                await asyncio.wait_for(ready.wait(), 20)
                check_double_announcement(server.announcements)
                server.offer_query("l-1", "review")
                reply = json.loads((await server.wait_post("l-1/reply"))[0])
                assert reply == {"v": 1, "id": "run_1/l-1/policy", "value": {"decision": "deny", "reason": "run_1 fs.write"}}, reply

                server.queue.append(PolicyLeaseServer.HELLO_REQUIRED)
                server.offer_query("l-2", "review")
                reply = json.loads((await server.wait_post("l-2/reply"))[0])
                assert reply["value"]["decision"] == "deny", reply
                check_double_announcement(server.announcements[2:])
            finally:
                stop.set()
                assert await asyncio.wait_for(serving, 20)

    run(main())


def test_a_leased_policy_query_ends_at_its_deadline_and_on_cancel() -> None:
    """A leased policy query's handler is cancelled at the query's deadline_ms (the reply is deadline_exceeded)
    and when a renewal of its lease answers cancelled (nothing is posted for it)."""
    ended: list[str] = []

    async def waits(query: reins.PolicyQuery) -> reins.PolicyDecision:
        try:
            await asyncio.sleep(60)
        except asyncio.CancelledError:
            ended.append(query.effect)
            raise
        return reins.policy_allow()

    async def main() -> None:
        async with PolicyLeaseServer(["tool", "finish", "fail", "durable_leases", "policies"]) as server:
            server.renew = lambda lease: (
                answer(409, '{"error":{"code":"cancelled","message":"the run was cancelled"}}') if lease == "l-cancel"
                else answer(200, '{"expires_in_ms":30000}'))
            stop = asyncio.Event()
            ready = asyncio.Event()
            serving = asyncio.create_task(worker.serve_http_async(
                server.url, token=new_token(), worker="w", policies={"waits": waits},
                log=lambda text: None, ready=lambda hello: ready.set(), stop=stop))
            try:
                await asyncio.wait_for(ready.wait(), 20)
                server.offer("l-deadline", 30000, policy_query("run_1/l-deadline/policy", "waits", deadline_ms=300))
                reply = json.loads((await server.wait_post("l-deadline/reply"))[0])
                assert reply["id"] == "run_1/l-deadline/policy" and reply["error"]["code"] == "deadline_exceeded", reply
                assert ended == ["run_1/3"], ended

                # The renewal, at half of the 400 ms lease, answers cancelled: the handler is cancelled.
                server.offer("l-cancel", 400, policy_query("run_1/l-cancel/policy", "waits", deadline_ms=600000))
                async with time_limit(10):
                    while len(ended) < 2:
                        await asyncio.sleep(0.01)
                await asyncio.sleep(0.2)
                assert "l-cancel/reply" not in server.posts, server.posts
            finally:
                stop.set()
                assert await asyncio.wait_for(serving, 20)

    run(main())


def test_a_remote_worker_without_the_policies_capability() -> None:
    """When the response does not list ``policies`` the worker announces once, never lists its policies, and
    answers a leased policy query unsupported_capability; its tools are served as usual."""

    async def main() -> None:
        async with PolicyLeaseServer(["tool", "finish", "fail", "durable_leases"]) as server:
            stop = asyncio.Event()
            ready = asyncio.Event()
            serving = asyncio.create_task(worker.serve_http_async(
                server.url, token=new_token(), worker="w", tools=[words], policies={"review": deny},
                log=lambda text: None, ready=lambda hello: ready.set(), stop=stop))
            try:
                await asyncio.wait_for(ready.wait(), 20)
                assert len(server.announcements) == 1
                assert "policies" in server.announcements[0]["capabilities"] and "policies" not in server.announcements[0]["provides"]
                server.offer_query("l-1", "review")
                reply = json.loads((await server.wait_post("l-1/reply"))[0])
                assert reply["error"]["code"] == "unsupported_capability", reply
                server.offer("l-2", 30000, {"v": 1, "op": "invoke", "id": "c-2", "capability": "tool:text.words", "run": "r",
                                            "args": {"text": "a b"}, "deadline_ms": 60000, "effect": "r/2"})
                reply = json.loads((await server.wait_post("l-2/reply"))[0])
                assert reply["value"] == {"words": 2}, reply
            finally:
                stop.set()
                assert await asyncio.wait_for(serving, 20)

    run(main())


def test_connect_http_serves_policies_as_its_remote_worker() -> None:
    """A host over HTTP serves its policies as its remote worker by the same double announcement; every host
    capability is in effect over HTTP, and start sends a worker policy as it is."""

    async def main() -> None:
        async with PolicyLeaseServer(["tool", "finish", "fail", "durable_leases", "policies"]) as server:
            client = await aio.connect_http(server.url, new_token(), worker="w", policies={"review": deny}, logger=lambda text: None)
            try:
                assert len(server.announcements) == 2
                assert "policies" not in server.announcements[0]["provides"] and server.announcements[1]["provides"]["policies"] == [{"name": "review"}]
                assert client.has_capability(reins.Capability.WORKER_POLICIES) and client.has_capability(reins.Capability.REMOTE_WORKERS)
                assert reins.Capability.WORKER_POLICIES not in client.capabilities
                server.offer_query("l-1", "review")
                reply = json.loads((await server.wait_post("l-1/reply"))[0])
                assert reply["value"]["decision"] == "deny", reply
            finally:
                await client.close()

    run(main())


def test_worker_policy_configuration() -> None:
    """worker_policy is ``{"kind": "worker", "worker", "name"}`` in a run configuration that validates, it reads
    back as itself, and a worker without a handshake lists its policies under ``provides.policies``."""
    config = reins.RunConfig(
        controller=reins.hosted("loop"),
        policy=reins.worker_policy("ci", "review"),
        workers={
            "ci": reins.remote_worker(),
            "gate": reins.Worker(command=["gate-worker"], handshake=False,
                                 provides=reins.WorkerProvides(policies=[reins.NamedItem("review", "Ask before writes.")])),
        },
    )
    encoded = config.to_json()
    _schema.default().check(_schema.definition("config.schema.json", "RunConfig"), encoded)
    assert encoded["policy"] == {"kind": "worker", "worker": "ci", "name": "review"}
    assert encoded["workers"]["gate"]["provides"]["policies"] == [{"name": "review", "description": "Ask before writes."}]
    read = reins.PolicyConfig.from_json({"kind": "worker", "worker": "ci", "name": "review"})
    assert read.worker == "ci" and read.name == "review" and read.host is None and read.to_json() == encoded["policy"]
    assert reins.PolicyConfig.from_json(reins.host_policy("p").to_json()).worker is None
    assert reins.RunConfig.from_json(encoded).policy == reins.worker_policy("ci", "review")


async def attach_answering(answered: list[str], **options: Any) -> tuple[aio.Client, list[str]]:
    """A client attached to a fake runtime that answers hello with ``answered``; returns what the hello offered."""
    host_socket, fake_socket = socket.socketpair()
    host_reader, host_writer = await asyncio.open_connection(sock=host_socket)
    fake_reader, fake_writer = await asyncio.open_connection(sock=fake_socket)
    fake = FakeRuntime(fake_reader, fake_writer)
    offered: list[str] = []

    async def answer_hello() -> None:
        message = await fake.next()
        offered.extend(message["params"]["capabilities"])
        fake.send({"v": 1, "id": message["id"], "result": {"protocol": 1, "runtime": {"name": "fake", "version": "0"}, "capabilities": answered}})

    answering = asyncio.create_task(answer_hello())
    client = await aio.attach(host_reader, host_writer, logger=fake.logs.append, **options)
    await answering
    fake.check()
    return client, offered


def test_hosts_offer_worker_policies() -> None:
    """A host offers the host capability ``worker_policies`` unless given capabilities say otherwise, so that
    its runs may name a worker policy on a pipe; host capabilities are reported by has_capability and never join
    the set that governs a run."""
    everything = list(reins.ALL_CAPABILITIES) + ["worker_policies", "remote_workers"]

    async def main() -> None:
        client, offered = await attach_answering(everything)
        try:
            assert "worker_policies" in offered and "remote_workers" not in offered
            assert client.has_capability("worker_policies") and not client.has_capability("remote_workers")
            assert client.capabilities == list(reins.ALL_CAPABILITIES)
        finally:
            await client.close()
        client, offered = await attach_answering(everything, capabilities=["model", "tool", "remote_workers"])
        try:
            assert "worker_policies" not in offered
            assert client.has_capability("remote_workers") and not client.has_capability("worker_policies")
            assert "remote_workers" not in client.capabilities
        finally:
            await client.close()
        client, _ = await attach_answering(list(reins.ALL_CAPABILITIES))
        try:
            assert not client.has_capability("worker_policies")
        finally:
            await client.close()

    run(main())


class RefusingLeaseServer(PolicyLeaseServer):
    """A lease endpoint that lists ``provide`` and refuses an announcement that carries what needs it with
    invalid_message and ``data.path`` ``path`` (a runtime that listed provide but refuses its members, or a proxy
    that strips them)."""

    def __init__(self, capabilities: list[str], path: str):
        super().__init__(capabilities)
        self.path = path
        self.handle = self._refusing_handle

    async def _refusing_handle(self, request: dict[str, Any], conn: Conn) -> None:
        if request["target"].endswith("/hello"):
            body = json.loads(request["body"])
            if "context_builders" in body.get("provides", {}):
                self.announcements.append(body)
                error = {"code": "invalid_message", "message": "unknown member", "data": {"path": self.path}}
                await conn.write(answer(400, json.dumps({"error": error})))
                return
        await self._policy_handle(request, conn)


def brief(request: reins.ContextRequest) -> reins.ContextValue:
    return reins.ContextValue.from_json({"args": request.args, "items": []})


def test_a_refused_provide_announcement_falls_back_to_one_without_its_members() -> None:
    """Revision 1.4: when the response to the first announcement lists ``provide`` the worker announces again with
    its context builders; when that announcement is refused with invalid_message whose data.path points into a
    member that needs provide, it announces once more without them and serves the rest. A refusal that points
    elsewhere is not hidden."""

    async def main() -> None:
        async with RefusingLeaseServer(["tool", "finish", "fail", "durable_leases", "provide"], "/provides/context_builders") as server:
            stop = asyncio.Event()
            ready = asyncio.Event()
            serving = asyncio.create_task(worker.serve_http_async(
                server.url, token=new_token(), worker="w", tools=[words], context_builders={"brief": brief},
                log=lambda text: None, ready=lambda hello: ready.set(), stop=stop))
            try:
                await asyncio.wait_for(ready.wait(), 20)
                first, refused, last = server.announcements
                assert "context_builders" not in first["provides"] and refused["provides"]["context_builders"] == [{"name": "brief"}]
                assert "context_builders" not in last["provides"] and [tool["name"] for tool in last["provides"]["tools"]] == ["text.words"]
                for announcement in server.announcements:
                    _schema.default().check(_schema.definition("adapter.schema.json", "WorkerAnnouncement"), announcement)
            finally:
                stop.set()
                assert await asyncio.wait_for(serving, 20)

        async with RefusingLeaseServer(["tool", "finish", "fail", "durable_leases", "provide"], "/provides/tools/0") as server:
            stop = asyncio.Event()
            serving = asyncio.create_task(worker.serve_http_async(
                server.url, token=new_token(), worker="w", tools=[words], context_builders={"brief": brief},
                log=lambda text: None, stop=stop))
            try:
                outcome = await asyncio.wait_for(asyncio.gather(serving, return_exceptions=True), 20)
                assert isinstance(outcome[0], reins.Error) and outcome[0].code == reins.Code.INVALID_MESSAGE, outcome
                # The first announcement and the refused one; none without the members after it.
                assert len(server.announcements) == 2
            finally:
                stop.set()

    run(main())
