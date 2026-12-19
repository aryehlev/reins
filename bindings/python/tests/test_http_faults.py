"""Fault injection for the HTTP client and the remote-worker lease transport (protocol sections 11.3 to 11.7): a
server that writes raw bytes breaks bodies, event streams, statuses and leases in the ways a network or a broken
server can, and the client must answer each with a protocol error or a transport failure, never hang, leak a
connection or a task, lose or repeat a durable event, or show its token."""

from __future__ import annotations

import asyncio
import json
import re
import time
from typing import Any, Awaitable, Callable

import pytest

import reins
from reins import _http, aio

from conftest import run
from http_runtime import new_token

ZERO_USAGE = {"steps": 0, "input_tokens": 0, "output_tokens": 0, "cost_usd": 0, "elapsed_ms": 0}
RUNNING = json.dumps({"run": "r", "status": "running", "diffs": [], "evidence": [], "pending": [], "usage": ZERO_USAGE})
SSE_HEAD = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n"


def answer(status: int, body: str, *extra: str, content_type: str = "application/json") -> bytes:
    data = body.encode()
    head = f"HTTP/1.1 {status} X\r\nContent-Type: {content_type}\r\nConnection: close\r\n"
    for line in extra:
        head += line + "\r\n"
    return (head + f"Content-Length: {len(data)}\r\n\r\n").encode() + data


def note(seq: int, run: str = "r") -> str:
    return f'id: {seq}\nevent: test.note\ndata: {{"type":"test.note","run":"{run}","seq":{seq}}}\n\n'


def cancelled(seq: int) -> str:
    return f'id: {seq}\nevent: run.cancelled\ndata: {json.dumps({"type": "run.cancelled", "run": "r", "seq": seq, "usage": ZERO_USAGE})}\n\n'


class Conn:
    """The connection of one request: the handler writes raw bytes to it."""

    def __init__(self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter):
        self.reader = reader
        self.writer = writer

    async def write(self, data: bytes | str) -> bool:
        """Write and report whether the client still reads."""
        try:
            self.writer.write(data.encode() if isinstance(data, str) else data)
            await asyncio.wait_for(self.writer.drain(), 10)
            return True
        except (ConnectionError, asyncio.TimeoutError, TimeoutError):
            return False

    async def hold(self) -> None:
        """Wait until the client closes the connection."""
        try:
            while await self.reader.read(1 << 16):
                pass
        except ConnectionError:
            pass


class RawServer:
    """Answers every request with ``handle(request, conn)``, one request per connection, and counts the
    connections still open."""

    def __init__(self, handle: Callable[[dict[str, Any], Conn], Awaitable[None]]):
        self.handle = handle
        self.requests: list[dict[str, Any]] = []
        self.open = 0
        self.arrived = asyncio.Event()
        self.url = ""
        self._server: asyncio.AbstractServer | None = None

    async def __aenter__(self) -> "RawServer":
        self._server = await asyncio.start_server(self._serve, "127.0.0.1", 0, limit=1 << 20)
        self.url = f"http://127.0.0.1:{self._server.sockets[0].getsockname()[1]}"
        return self

    async def __aexit__(self, *exc: Any) -> None:
        assert self._server is not None
        self._server.close()

    async def _serve(self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        self.open += 1
        try:
            head = await reader.readuntil(b"\r\n\r\n")
            lines = head.decode("latin-1").split("\r\n")
            method, target, _ = lines[0].split(" ")
            headers: dict[str, str] = {}
            for line in lines[1:]:
                if line:
                    name, _, value = line.partition(":")
                    headers[name.strip().lower()] = value.strip()
            length = int(headers.get("content-length", "0"))
            body = await reader.readexactly(length) if length else b""
            request = {"method": method, "target": target, "headers": headers, "body": body}
            self.requests.append(request)
            self.arrived.set()
            await self.handle(request, Conn(reader, writer))
        except (ConnectionError, asyncio.IncompleteReadError, asyncio.LimitOverrunError):
            pass
        finally:
            writer.transport.abort()
            self.open -= 1

    async def wait_open(self, at_most: int) -> None:
        for _ in range(1000):
            if self.open <= at_most:
                return
            await asyncio.sleep(0.01)
        raise AssertionError(f"{self.open} connections are still open, want at most {at_most}")


def test_bodies_that_break_or_never_end_are_transport_failures() -> None:
    written = [0]
    respond: list[Callable[[Conn], Awaitable[None]]] = []

    async def handle(request: dict[str, Any], conn: Conn) -> None:
        await respond[0](conn)

    def send(data: bytes | str) -> Callable[[Conn], Awaitable[None]]:
        async def go(conn: Conn) -> None:
            await conn.write(data)
        return go

    async def endless(conn: Conn) -> None:
        await conn.write("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n")
        chunk = f"{64 << 10:x}\r\n".encode() + b" " * (64 << 10) + b"\r\n"
        while await conn.write(chunk):
            written[0] += len(chunk)

    busy = answer(500, '{"error":{"code":"internal","message":"busy","retryable":true,"data":{"reason":"too_many_requests"}}}', "Retry-After: 1")
    cases = {
        "closed mid-body": send("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 500\r\n\r\n{\"run\":"),
        "closed inside a chunk": send("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n40\r\n{\"run\":"),
        "a chunk size that is not hex": send("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n{}\r\n0\r\n\r\n"),
        "closed inside the head": send("HTTP/1.1 200 OK\r\nContent-Ty"),
        "not HTTP": send("SSH-2.0-OpenSSH_9.6\r\n"),
        "a header line of a megabyte": send("HTTP/1.1 200 OK\r\nX-Big: " + "x" * (1 << 20) + "\r\n\r\n"),
        "a chunked body that never ends": endless,
        "200 text/plain": send(answer(200, RUNNING, content_type="text/plain")),
        "200 JSON in latin-1": send(answer(200, RUNNING, content_type="application/json; charset=iso-8859-1")),
        "409 text/html": send(answer(409, "<p>no</p>", content_type="text/html")),
        "502 from a proxy": send(answer(502, '{"error":{"code":"internal","message":"bad gateway"}}')),
        "503 from a proxy": send(answer(503, '{"error":{"code":"internal","message":"unavailable"}}', "Retry-After: 1")),
        "a redirect": send(answer(307, "", "Location: http://127.0.0.1:1/")),
        "204 to a result": send("HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n"),
        "an error body of an array": send(answer(404, "[1]")),
        "a Retry-After of 400 digits": send(busy.replace(b"Retry-After: 1", b"Retry-After: " + b"9" * 400)),
    }

    async def main() -> None:
        async with RawServer(handle) as server:
            client = await aio.connect_http(server.url, new_token())
            try:
                for name, case in cases.items():
                    respond[:] = [case]
                    began = time.monotonic()
                    if name == "a Retry-After of 400 digits":
                        # Refused, then answered: a Retry-After that is not a sane number of seconds is ignored.
                        respond[:] = [case]
                        calls = [0]

                        async def refuse_then_answer(conn: Conn) -> None:
                            calls[0] += 1
                            await conn.write(busy.replace(b"Retry-After: 1", b"Retry-After: " + b"9" * 400) if calls[0] == 1 else answer(200, RUNNING))

                        respond[:] = [refuse_then_answer]
                        assert (await client.result("r")).status == reins.Status.RUNNING
                        continue
                    with pytest.raises(reins.TransportError):
                        await client.result("r")
                    assert time.monotonic() - began < 20, name
                    respond[:] = [send(answer(200, RUNNING))]
                    assert (await client.result("r")).status == reins.Status.RUNNING, name
                assert written[0] < 24 << 20, f"read {written[0]} bytes of a body that never ends"
            finally:
                await client.close()
            await server.wait_open(0)

    run(main(), timeout=120)


def test_redirects_are_never_followed() -> None:
    async def elsewhere(request: dict[str, Any], conn: Conn) -> None:
        await conn.write(answer(200, RUNNING))

    async def main() -> None:
        async with RawServer(elsewhere) as other:
            async def redirect(request: dict[str, Any], conn: Conn) -> None:
                await conn.write(f"HTTP/1.1 {status[0]} Moved\r\nLocation: {other.url}/v1/runs/r/result\r\nContent-Length: 0\r\n\r\n")

            status = [301]
            async with RawServer(redirect) as server:
                client = await aio.connect_http(server.url, new_token())
                try:
                    for code in (301, 302, 303, 307, 308):
                        status[0] = code
                        with pytest.raises(reins.TransportError):
                            await client.result("r")
                finally:
                    await client.close()
            assert other.requests == []

    run(main())


def test_statuses_retry_after_and_the_token() -> None:
    token = new_token()
    answers: asyncio.Queue[bytes] | None = None

    async def handle(request: dict[str, Any], conn: Conn) -> None:
        assert answers is not None
        await conn.write(await asyncio.wait_for(answers.get(), 10))

    async def main() -> None:
        nonlocal answers
        answers = asyncio.Queue()
        logs: list[str] = []
        async with RawServer(handle) as server:
            client = await aio.connect_http(server.url, token, logger=logs.append)
            try:
                answers.put_nowait(answer(401, json.dumps({"error": {"code": "unauthorized", "message": f"the token Bearer {token} is not known",
                                                                     "data": {"reason": "token_invalid", "token": token, token: [token]}}}),
                                          'WWW-Authenticate: Bearer error="invalid_token"'))
                with pytest.raises(reins.Error) as failure:
                    await client.result("r")
                assert failure.value.code == reins.Code.UNAUTHORIZED and failure.value.data["reason"] == "token_invalid"
                shown = f"{failure.value} {failure.value!r} {failure.value.message} {failure.value.data} {failure.value.to_json()}"
                assert token not in shown
                answers.put_nowait(answer(410, '{"error":{"code":"lease_expired","message":"the lease expired","data":{"reason":"expired","lease":"l1"}}}'))
                with pytest.raises(reins.Error) as expired:
                    await client.cancel("r")
                assert expired.value.code == reins.Code.LEASE_EXPIRED and not isinstance(expired.value, reins.TransportError)
                busy = answer(500, '{"error":{"code":"internal","message":"busy","retryable":true,"data":{"reason":"too_many_requests"}}}', "Retry-After: 1")
                answers.put_nowait(busy)
                answers.put_nowait(answer(200, RUNNING))
                began = time.monotonic()
                assert (await client.result("r")).status == reins.Status.RUNNING
                assert time.monotonic() - began >= 0.9
                # A Retry-After far in the future, or just longer than the request timeout (120 s), is not
                # waited for: the refusal is the answer.
                for value in (b"2147483647", b"121"):
                    answers.put_nowait(busy.replace(b"Retry-After: 1", b"Retry-After: " + value))
                    began = time.monotonic()
                    with pytest.raises(reins.Error) as refused:
                        await asyncio.wait_for(client.result("r"), 30)
                    assert refused.value.code == reins.Code.INTERNAL, value
                    assert (refused.value.data or {}).get("reason") == "too_many_requests", value
                    assert time.monotonic() - began < 5, value
                # Retry-After values that are not a number of seconds are ignored.
                for value in ("Wed, 21 Oct 2037 07:28:00 GMT", "-1", "1e9", "\u0661", "9" * 400):
                    answers.put_nowait(busy.replace(b"Retry-After: 1", f"Retry-After: {value}".encode()))
                    answers.put_nowait(answer(200, RUNNING))
                    assert (await client.result("r")).status == reins.Status.RUNNING, value
                for shown in (repr(client), str(client), repr(vars(client)), repr(client._conn), repr(vars(client._conn)),
                              repr(client._conn.endpoint), str(vars(client._conn.endpoint))):
                    assert token not in shown
            finally:
                await client.close()
        assert not any(token in line for line in logs)

    run(main(), timeout=120)


def test_cancellation_leaks_nothing() -> None:
    async def hold(request: dict[str, Any], conn: Conn) -> None:
        await conn.hold()

    async def main() -> None:
        async with RawServer(hold) as server:
            client = await aio.connect_http(server.url, new_token())
            before = len(asyncio.all_tasks())
            calls: dict[str, Callable[[], Awaitable[Any]]] = {
                "start": lambda: client.start(reins.Task(), reins.RunConfig(controller=reins.builtin("one-pass")), run="r"),
                "events": lambda: client.events("r", wait=20),
                "subscribe": lambda: client.subscribe("r"),
                "signal": lambda: client.signal("r", {"x": 1}),
                "resolve": lambda: client.resolve("r", "q", reins.allow()),
                "cancel": lambda: client.cancel("r"),
                "resume": lambda: client.resume("r"),
                "result": lambda: client.result("r", wait=20),
                "artifact": lambda: client.artifact("r", "a"),
            }
            for name, call in calls.items():
                server.arrived.clear()
                task = asyncio.ensure_future(call())
                await asyncio.wait_for(server.arrived.wait(), 10)
                task.cancel()
                with pytest.raises(asyncio.CancelledError):
                    await asyncio.wait_for(task, 5)
                await server.wait_open(0)
                assert not client._conn.endpoint._writers, name
            assert len(asyncio.all_tasks()) <= before
            await client.close()
            await server.wait_open(0)

    run(main())


def test_event_streams_lose_and_repeat_nothing() -> None:
    streams: list[Callable[[dict[str, Any], Conn], Awaitable[None]]] = []
    last_event_ids: list[str | None] = []

    async def handle(request: dict[str, Any], conn: Conn) -> None:
        last_event_ids.append(request["headers"].get("last-event-id"))
        if not streams:
            await conn.write(answer(404, '{"error":{"code":"not_found","message":"no more"}}'))
            return
        await streams.pop(0)(request, conn)

    def stream(text: str, hold: bool = False) -> Callable[[dict[str, Any], Conn], Awaitable[None]]:
        async def go(request: dict[str, Any], conn: Conn) -> None:
            await conn.write(SSE_HEAD + text)
            if hold:
                await conn.hold()
        return go

    async def collect(subscription: aio.Subscription) -> tuple[list[int], reins.Error | None]:
        seqs: list[int] = []
        try:
            async for event in subscription:
                if not event.is_ephemeral:
                    seqs.append(event.seq)
        except reins.Error as exc:
            return seqs, exc
        return seqs, None

    async def main() -> None:
        async with RawServer(handle) as server:
            client = await aio.connect_http(server.url, new_token(), stream_idle=2)
            try:
                streams[:] = [
                    stream(note(1) + ": heartbeat\n\n" + note(2) + note(3)[:-1]),
                    stream("retry: 10\nretry: " + "9" * 400 + "\n\n" + note(2) + note(3) + 'event: x.progress\ndata: {"type":"x.progress","run":"r","seq":3,"ephemeral":true}\n\n'),
                    stream(note(4) + cancelled(5)),
                ]
                last_event_ids.clear()
                subscription = await client.subscribe("r")
                seqs, error = await asyncio.wait_for(collect(subscription), 30)
                assert seqs == [1, 2, 3, 4, 5] and error is None and subscription.ended
                assert last_event_ids == [None, "2", "3"]
                broken = {
                    "a skipped durable event": note(1) + note(3),
                    "an event of another run": note(1) + note(2, run="other"),
                    "data that is not JSON": note(1) + 'id: 2\nevent: test.note\ndata: {"type":\n\n',
                    "an id that is not the seq": note(1) + 'id: 7\nevent: test.note\ndata: {"type":"test.note","run":"r","seq":2}\n\n',
                }
                for name, text in broken.items():
                    streams[:] = [stream(text, hold=True)]
                    subscription = await client.subscribe("r")
                    seqs, error = await asyncio.wait_for(collect(subscription), 30)
                    assert seqs == [1] and error is not None and error.code == reins.Code.INVALID_MESSAGE, (name, seqs, error)
            finally:
                await client.close()
            await server.wait_open(0)

    run(main(), timeout=120)


def test_oversized_event_streams_are_refused() -> None:
    written = [0]
    part = [""]

    async def handle(request: dict[str, Any], conn: Conn) -> None:
        if not await conn.write(SSE_HEAD + note(1)):
            return
        for _ in range(256):
            if not await conn.write(part[0]):
                break
            written[0] += len(part[0])
        await conn.hold()

    async def main() -> None:
        async with RawServer(handle) as server:
            client = await aio.connect_http(server.url, new_token(), reconnect_timeout=1)
            try:
                for name, text in {"data lines without an end": "data: " + "x" * (1 << 20) + "\n", "a line without an end": "y" * (1 << 20)}.items():
                    written[0] = 0
                    part[0] = text
                    subscription = await client.subscribe("r")
                    with pytest.raises(reins.Error) as failure:
                        async with asyncio.timeout(60):
                            async for _ in subscription:
                                pass
                    assert failure.value.code == reins.Code.INVALID_MESSAGE, name
                    assert written[0] < 40 << 20, (name, written[0])
            finally:
                await client.close()
            await server.wait_open(0)

    run(main(), timeout=180)


class LeaseServer(RawServer):
    """A runtime's lease endpoint that hands out requests one at a time and records what the worker posts."""

    def __init__(self) -> None:
        super().__init__(self._lease_handle)
        self.queue: list[str] = []
        self.renewals: dict[str, int] = {}
        self.posts: dict[str, list[bytes]] = {}
        self.posted = asyncio.Event()
        #: The answer to a renewal; None holds the renewal unanswered.
        self.renew: Callable[[str], bytes | None] = (
            lambda lease: answer(200, '{"expires_in_ms":400}' if lease == "l-slow" else '{"expires_in_ms":30000}'))
        #: How many more times a step ("<lease>/renew", "<lease>/delta", "<lease>/reply") fails with a transport
        #: failure (the connection closes without an answer), as while the runtime restarts.
        self.fail: dict[str, int] = {}
        #: When each step arrived, by step, failed or not.
        self.attempts: dict[str, list[float]] = {}

    def _broken(self, key: str) -> bool:
        self.attempts.setdefault(key, []).append(time.monotonic())
        if self.fail.get(key, 0) > 0:
            self.fail[key] -= 1
            return True
        return False

    def offer(self, lease: str, expires_ms: int, request: dict[str, Any]) -> None:
        self.queue.append(json.dumps({"lease": lease, "expires_in_ms": expires_ms, "request": request}, ensure_ascii=False))

    async def _lease_handle(self, request: dict[str, Any], conn: Conn) -> None:
        path = request["target"]
        if path.endswith("/hello"):
            await conn.write(answer(200, '{"protocol":1,"runtime":{"name":"fake","version":"0"},"capabilities":["tool","finish","fail"]}'))
        elif path.endswith("/lease"):
            if not self.queue:
                await asyncio.sleep(0.05)
                await conn.write("HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                return
            await conn.write(answer(200, self.queue.pop(0)))
        elif path.endswith("/renew"):
            lease = path.split("/")[5]
            self.renewals[lease] = self.renewals.get(lease, 0) + 1
            if self._broken(lease + "/renew"):
                return
            renewal = self.renew(lease)
            if renewal is None:
                await conn.hold()
                return
            await conn.write(renewal)
        else:
            parts = path.split("/")
            if self._broken(parts[5] + "/" + parts[6]):
                return
            self.posts.setdefault(parts[5] + "/" + parts[6], []).append(request["body"])
            await conn.write(answer(200, "{}"))
            self.posted.set()

    async def wait_post(self, key: str) -> list[bytes]:
        async with asyncio.timeout(30):
            while key not in self.posts:
                self.posted.clear()
                await self.posted.wait()
        return self.posts[key]


def invoke(call: str, tool: str, args: Any) -> dict[str, Any]:
    return {"v": 1, "op": "invoke", "id": call, "capability": "tool:" + tool, "run": "r", "args": args, "deadline_ms": 600000, "effect": "r/" + call}


def test_leases_under_slow_late_stuck_unicode_and_huge_handlers() -> None:
    unicode = "é😀\u2028\u0000\"\\</script>" + "ß" * 1000
    late: list[str] = []
    stuck = asyncio.Event()

    @reins.tool("slow", input_schema={"type": "object"}, idempotent=True)
    async def slow(call: reins.ToolCall, progress: Any) -> Any:
        await asyncio.sleep(1.5)
        return {"slow": True}

    @reins.tool("late", input_schema={"type": "object"})
    async def late_tool(call: reins.ToolCall, progress: Any) -> Any:
        try:
            await asyncio.sleep(30)
        except asyncio.CancelledError:
            late.append("cancelled")
            raise
        return "too late"

    @reins.tool("stuck", input_schema={"type": "object"})
    async def stuck_tool(call: reins.ToolCall, progress: Any) -> Any:
        while True:
            try:
                await stuck.wait()
                return None
            except asyncio.CancelledError:
                continue  # ignores cancellation

    @reins.tool("unicode", input_schema={"type": "object"})
    async def unicode_tool(call: reins.ToolCall, progress: Any) -> Any:
        return {"text": unicode, "args": call.args}

    @reins.tool("huge", input_schema={"type": "object"})
    async def huge(call: reins.ToolCall, progress: Any) -> Any:
        return "€" * (6 << 20)

    async def main() -> None:
        async with LeaseServer() as server:
            client = await aio.connect_http(server.url, new_token(), worker="w", tools=[slow, late_tool, stuck_tool, unicode_tool, huge],
                                           leases=1, shutdown_timeout=0.5)
            try:
                server.offer("l-slow", 400, invoke("c1", "slow", {}))
                reply = await server.wait_post("l-slow/reply")
                assert server.renewals["l-slow"] >= 2 and json.loads(reply[0])["value"] == {"slow": True}

                def renew(lease: str) -> bytes:
                    if lease == "l-late":
                        return answer(410, '{"error":{"code":"lease_expired","message":"the lease expired","data":{"reason":"expired","lease":"l-late"}}}')
                    if lease == "l-stuck":
                        return answer(409, '{"error":{"code":"cancelled","message":"run r was cancelled","data":{"lease":"l-stuck"}}}')
                    return answer(200, '{"expires_in_ms":400}')

                server.renew = renew
                server.offer("l-late", 200, invoke("c2", "late", {}))
                async with asyncio.timeout(30):
                    while not late:
                        await asyncio.sleep(0.02)
                server.offer("l-stuck", 200, invoke("c3", "stuck", {}))
                server.offer("l-unicode", 30000, invoke("c4", "unicode", {"q": "é😀"}))
                reply = json.loads((await server.wait_post("l-unicode/reply"))[0])
                assert reply["id"] == "c4" and reply["value"] == {"text": unicode, "args": {"q": "é😀"}}
                server.offer("l-huge", 30000, invoke("c5", "huge", {}))
                body = (await server.wait_post("l-huge/reply"))[0]
                assert b'"error"' in body and len(body) < 1 << 20, body[:200]
                assert "l-late/reply" not in server.posts
            finally:
                began = time.monotonic()
                await client.close()
                assert time.monotonic() - began < 5
                stuck.set()
            await server.wait_open(0)

    run(main(), timeout=120)


def test_renewals_are_bounded() -> None:
    """A runtime that answers renewals with a tiny expires_in_ms does not make the worker renew in a tight
    loop: renewals are at least 0.1 s apart. A renewal that gets no answer is bounded by the lease's expiry
    (at least a second), not by the request timeout: the handler stops once the lease is over."""
    stopped = asyncio.Event()

    @reins.tool("second", input_schema={"type": "object"}, idempotent=True)
    async def second(call: reins.ToolCall, progress: Any) -> Any:
        await asyncio.sleep(1)
        return "done"

    @reins.tool("hung", input_schema={"type": "object"})
    async def hung(call: reins.ToolCall, progress: Any) -> Any:
        try:
            await asyncio.sleep(600)
        except asyncio.CancelledError:
            stopped.set()
            raise
        return None

    async def main() -> None:
        async with LeaseServer() as server:
            server.renew = lambda lease: None if lease == "l-hung" else answer(200, '{"expires_in_ms":1}')
            client = await aio.connect_http(server.url, new_token(), worker="w", tools=[second, hung], leases=1,
                                           shutdown_timeout=0.5, logger=lambda text: None)
            try:
                # Tiny: every renewal says the lease expires in 1 ms, while the handler takes a second.
                server.offer("l-tiny", 1, invoke("c1", "second", {}))
                reply = await server.wait_post("l-tiny/reply")
                assert json.loads(reply[0])["value"] == "done"
                assert 2 <= server.renewals["l-tiny"] <= 20, server.renewals
                # Hung: the renewal of a 400 ms lease is never answered (the request timeout is 120 s).
                server.offer("l-hung", 400, invoke("c2", "hung", {}))
                async with asyncio.timeout(15):
                    await stopped.wait()
                assert "l-hung/reply" not in server.posts
            finally:
                await client.close()
            await server.wait_open(0)

    run(main(), timeout=60)


def test_the_lease_loop_keeps_working_through_a_transport_failure_of_renew() -> None:
    """The worker capability durable_leases (protocol section 11.6, revision 1.4): the announcement lists it, and
    a renewal, delta or reply that fails with a transport failure (the runtime is restarting) leaves the handler
    running and is sent again after a growing pause (50 ms, doubled up to 1 s) until it is answered: the handler
    is not cancelled, the delta is not dropped, and the reply arrives."""
    renewed = asyncio.Event()
    cancelled: list[str] = []

    @reins.tool("durable", input_schema={"type": "object"})
    async def durable(call: reins.ToolCall, progress: Any) -> Any:
        progress({"step": 1})
        try:
            await renewed.wait()
        except asyncio.CancelledError:
            cancelled.append(call.id)
            raise
        return "kept"

    def gaps(times: list[float]) -> list[float]:
        return [later - earlier for earlier, later in zip(times, times[1:])]

    async def main() -> None:
        async with LeaseServer() as server:
            def renew(lease: str) -> bytes:
                renewed.set()
                return answer(200, '{"expires_in_ms":2000}')

            server.renew = renew
            server.fail = {"l-d/renew": 3, "l-d/delta": 2, "l-d/reply": 3}
            client = await aio.connect_http(server.url, new_token(), worker="w", tools=[durable], leases=1,
                                           shutdown_timeout=0.5, logger=lambda text: None)
            try:
                hello = next(request for request in server.requests if request["target"].endswith("/hello"))
                assert "durable_leases" in json.loads(hello["body"])["capabilities"]
                # The lease expires in 2 s, so the first renewal is sent after 1 s; it and the next two fail.
                server.offer("l-d", 2000, invoke("c1", "durable", {}))
                reply = json.loads((await server.wait_post("l-d/reply"))[0])
                assert reply == {"v": 1, "id": "c1", "value": "kept"}, reply
                assert cancelled == []
                assert [json.loads(body)["delta"] for body in server.posts["l-d/delta"]] == [{"step": 1}]
                assert len(server.attempts["l-d/delta"]) == 3, server.attempts
                assert len(server.attempts["l-d/renew"]) == 4 and len(server.attempts["l-d/reply"]) == 4, server.attempts
                # The pauses grow: 50, 100 and 200 ms (timers only run late, so each is at least its pause).
                for step in ("l-d/renew", "l-d/reply"):
                    pauses = gaps(server.attempts[step])
                    assert pauses[0] >= 0.045 and pauses[1] >= 0.095 and pauses[2] >= 0.195, (step, pauses)
                    assert pauses[2] > pauses[0] + 0.05, (step, pauses)
            finally:
                await client.close()
            await server.wait_open(0)

    run(main(), timeout=60)


def test_a_lease_keeps_a_bounded_backlog_of_deltas_while_the_runtime_does_not_take_them() -> None:
    """While the runtime does not take a lease's deltas (a transport failure: it is restarting), the deltas the
    handler writes wait behind the one being sent again, but at most 64 of them and at most 1 MiB together: the
    oldest are dropped to make room for a new one (a delta is progress), the dropping is logged once, the newest
    arrive in order once the runtime answers again, and the reply is never dropped."""
    release = asyncio.Event()
    logs: list[str] = []

    @reins.tool("chatty", input_schema={"type": "object"})
    async def chatty(call: reins.ToolCall, progress: Any) -> Any:
        for step in range(call.args["count"]):
            progress({"step": step, "pad": "x" * call.args["pad"]})
        await release.wait()
        return "done"

    async def main() -> None:
        async with LeaseServer() as server:
            client = await aio.connect_http(server.url, new_token(), worker="w", tools=[chatty], leases=1,
                                           shutdown_timeout=0.5, logger=logs.append)
            try:
                # 500 small deltas keep the newest 64; 40 of about 100 kB keep the newest 10 (1 MiB). The one
                # being sent again when the backlog filled may arrive too.
                for lease, count, pad, most in (("l-n", 500, 0, 64), ("l-b", 40, 100_000, 10)):
                    release.clear()
                    server.fail[lease + "/delta"] = 1 << 30
                    server.offer(lease, 30000, invoke("c-" + lease, "chatty", {"count": count, "pad": pad}))
                    async with asyncio.timeout(30):
                        while len(server.attempts.get(lease + "/delta", [])) < 3:
                            await asyncio.sleep(0.01)
                    server.fail[lease + "/delta"] = 0
                    release.set()
                    reply = json.loads((await server.wait_post(lease + "/reply"))[0])
                    assert reply == {"v": 1, "id": "c-" + lease, "value": "done"}, reply
                    steps = [json.loads(body)["delta"]["step"] for body in server.posts[lease + "/delta"]]
                    assert most <= len(steps) <= most + 1, (lease, len(steps))
                    assert steps == sorted(set(steps)) and steps[-most:] == list(range(count - most, count)), (lease, steps)
                dropped = [line for line in logs if "the oldest waiting deltas are dropped" in line]
                assert len(dropped) == 2, logs
            finally:
                await client.close()
            await server.wait_open(0)

    run(main(), timeout=60)


def test_a_lease_counts_its_time_from_its_answer() -> None:
    """A lease's expires_in_ms counts from the response (protocol section 11.6), so the first renewal is due half a
    lease after the head of the lease's answer arrived, however long the rest of the answer takes to arrive and be
    read. Here the body of a 2 s lease arrives 1.5 s after its head, as a large request does on a slow link or a
    loaded machine: the renewal still comes before the lease expires, and the handler, which takes as long again,
    keeps its lease and replies. Counted from when the answer had been read, the renewal would come 2.5 s into the
    lease, after it expired."""
    lease_s, slow = 2.0, 1.5
    expired = answer(410, '{"error":{"code":"lease_expired","message":"the lease expired","data":{"reason":"expired","lease":"l-slow"}}}')
    state: dict[str, Any] = {"leased": False, "granted": 0.0, "renewals": [], "late": []}

    @reins.tool("steady", input_schema={"type": "object"})
    async def steady(call: reins.ToolCall, progress: Any) -> Any:
        await asyncio.sleep(slow)
        return "kept"

    async def handle(request: dict[str, Any], conn: Conn) -> None:
        path = request["target"]
        if path.endswith("/hello"):
            await conn.write(answer(200, '{"protocol":1,"runtime":{"name":"fake","version":"0"},"capabilities":["tool","finish","fail","durable_leases"]}'))
        elif path.endswith("/lease"):
            if state["leased"]:
                await asyncio.sleep(0.05)
                await conn.write("HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                return
            state["leased"], state["granted"] = True, time.monotonic()
            whole = answer(200, json.dumps({"lease": "l-slow", "expires_in_ms": int(lease_s * 1000), "request": invoke("c1", "steady", {})}))
            head = whole.index(b"\r\n\r\n") + 4
            await conn.write(whole[: head + 10])
            await asyncio.sleep(slow)
            await conn.write(whole[head + 10:])
        elif path.endswith("/renew"):
            since = time.monotonic() - state["granted"]
            state["renewals"].append(since)
            if since >= lease_s:
                state["late"].append("renewal")
                await conn.write(expired)
                return
            state["granted"] = time.monotonic()
            await conn.write(answer(200, json.dumps({"expires_in_ms": int(lease_s * 1000)})))
        elif path.endswith("/reply"):
            if time.monotonic() - state["granted"] >= lease_s:
                state["late"].append("reply")
                await conn.write(expired)
                return
            state["reply"] = json.loads(request["body"])
            await conn.write(answer(200, "{}"))
        else:
            await conn.write(answer(200, "{}"))

    async def main() -> None:
        async with RawServer(handle) as server:
            client = await aio.connect_http(server.url, new_token(), worker="w", tools=[steady], leases=1,
                                           shutdown_timeout=0.5, logger=lambda text: None)
            try:
                async with asyncio.timeout(20):
                    while "reply" not in state and not state["late"]:
                        await asyncio.sleep(0.01)
                assert not state["late"], (f"the {state['late'][0]} came after the lease expired; the renewals came "
                                           f"{state['renewals']} s after the grant or the renewal before")
                assert state["reply"] == {"v": 1, "id": "c1", "value": "kept"}, state["reply"]
            finally:
                await client.close()
            await server.wait_open(0)

    run(main(), timeout=60)
