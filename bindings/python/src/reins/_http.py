"""The HTTP transport of protocol section 11, for :func:`reins.aio.connect_http` and
:func:`reins.worker.serve_http`.

The client is a small HTTP/1.1 client on asyncio streams (standard library only), one connection per
request. asyncio rather than ``http.client`` in threads because every request must be cancellable while it
waits (a cancelled task, a closed client, a long poll capped at the caller's deadline, an event stream that
stays open for the life of a run): cancelling the task closes the socket at once, where a thread blocked in
``http.client`` cannot be interrupted.

What crosses the wire is the protocol's: the token goes in ``Authorization`` only and never into a message,
an error or a log line.
"""

from __future__ import annotations

import asyncio
import collections
import ipaddress
import json
import re
import ssl
import time
from typing import Any, Callable, Mapping
from urllib.parse import urlsplit

from . import _json, _peer, _schema
from .errors import Code, ConnectionClosed, Error, TransportError
from .extensions import CallArtifacts, ProvidedNames
from .types import Capability

MAX_BODY = 16 << 20
_TOKEN = re.compile(r"[A-Za-z0-9\-._~+/]+=*")
_UNRESERVED = frozenset(b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-._~")
_STATUS = {
    Code.INVALID_MESSAGE: 400,
    Code.UNSUPPORTED_VERSION: 400,
    Code.UNSUPPORTED_OP: 400,
    Code.UNSUPPORTED_ACTION: 400,
    Code.UNSUPPORTED_CAPABILITY: 400,
    Code.UNAUTHORIZED: 401,
    Code.NOT_FOUND: 404,
    Code.CONFLICT: 409,
    Code.STALE_REVISION: 409,
    Code.REQUEST_NOT_PENDING: 409,
    Code.ALREADY_RESOLVED: 409,
    Code.MISMATCHED_REPLY: 409,
    Code.CANCELLED: 409,
    Code.LEASE_EXPIRED: 410,
    Code.VALIDATION_FAILED: 422,
    Code.ISOLATION_UNAVAILABLE: 422,
    Code.DEADLINE_EXCEEDED: 504,
}
_ERROR_STATUSES = frozenset({400, 401, 404, 409, 410, 422, 500, 504})
_REPLY_DEFINITIONS = {
    "start": "StartReply",
    "events": "EventsReply",
    "signal": "SignalReply",
    "resolve": "ResolveReply",
    "cancel": "CancelReply",
    "resume": "ResumeReply",
    "result": "ResultReply",
    "artifact": "ArtifactReply",
}
FINAL_EVENTS = frozenset({"run.completed", "run.failed", "run.cancelled"})


def status_of(code: str) -> int:
    """The HTTP status of an error code (section 11.1)."""
    return _STATUS.get(code, 500)


def segment(value: str) -> str:
    """Percent-encode one path parameter (section 11.3): every byte outside ``A-Z a-z 0-9 - . _ ~`` with
    upper-case hex digits; a segment made only of dots is encoded completely, so that nothing between the
    client and the server takes it for ``.`` or ``..``."""
    raw = value.encode("utf-8")
    only_dots = bool(raw) and raw.strip(b".") == b""
    out = []
    for byte in raw:
        if byte in _UNRESERVED and not (only_dots and byte == ord(".")):
            out.append(chr(byte))
        else:
            out.append(f"%{byte:02X}")
    return "".join(out)


def check_token(token: Any) -> str:
    if not isinstance(token, str) or not 32 <= len(token) <= 1024 or not _TOKEN.fullmatch(token):
        raise ValueError(
            "the token must be 32 to 1024 characters of RFC 6750 b64token (A-Z a-z 0-9 - . _ ~ + / and trailing =)"
        )
    return token


def _loopback(host: str) -> bool:
    if host.lower() == "localhost":
        return True
    try:
        return ipaddress.ip_address(host).is_loopback
    except ValueError:
        return False


def _query_integer(name: str, value: Any) -> str:
    if isinstance(value, bool) or not isinstance(value, int) or not 0 <= value <= (1 << 53) - 1:
        raise Error(Code.INVALID_MESSAGE, f"{name}: {value!r} is not an integer from 0 to 2^53 - 1", data={"path": "/" + name})
    return str(value)


def _encode_body(value: Any) -> bytes:
    data = json.dumps(value, ensure_ascii=False, separators=(",", ":"), allow_nan=False).encode("utf-8")
    if len(data) > MAX_BODY:
        raise Error(
            Code.INVALID_MESSAGE,
            f"the body needs {len(data)} bytes, more than the {MAX_BODY} a request may hold; larger content travels as an artifact",
            data={"reason": "too_large", "limit": MAX_BODY},
        )
    return data


class _Answer:
    def __init__(self, status: int, headers: dict[str, str], body: bytes, received: float):
        self.status = status
        self.headers = headers
        self.body = body
        #: When the status line and the headers arrived (time.monotonic()). A lease's expires_in_ms counts from the
        #: response (section 11.6), so its time runs from then, not from when its body has been read and checked.
        self.received = received

    def retry_after(self) -> float | None:
        return _retry_after(self.headers)


#: The shortest time between two renewals of a lease, in seconds: a runtime that answers with a tiny expires_in_ms
#: does not make the worker renew in a tight loop.
_MIN_RENEW_WAIT = 0.1
#: The least time a renewal may take, in seconds; beyond it, a renewal is bounded by the lease's expiry rather
#: than by the request timeout.
_MIN_RENEW_TIMEOUT = 1.0
#: The first and the longest pause, in seconds, before a renewal, delta or reply that failed with a transport
#: failure is sent again (the worker capability ``durable_leases``, protocol section 11.6): the pause doubles
#: from the first to the longest, and never reaches past the time the lease would expire.
_RESEND_FIRST = 0.05
_RESEND_MOST = 1.0
#: The deltas a lease keeps while the runtime does not take them (a transport failure: the runtime is restarting):
#: at most :data:`_WAITING_DELTAS` wait behind the one being sent, of at most :data:`_WAITING_DELTA_BYTES`
#: together. The oldest are dropped to make room for a new one, since a delta is progress that the reply
#: supersedes; the reply is never dropped. A single delta larger than the byte bound still waits, alone.
_WAITING_DELTAS = 64
_WAITING_DELTA_BYTES = 1 << 20

#: The largest delay a Retry-After header or a retry field may set, as for the Go binding: 2^31 - 1 seconds or
#: milliseconds. A larger value, or one that is not ASCII digits, is not one the protocol defines and is ignored.
_MAX_DELAY = (1 << 31) - 1
_DIGITS = re.compile(r"[0-9]{1,10}")


def _retry_after(headers: Mapping[str, str]) -> float | None:
    """The Retry-After of an answer in seconds, at least one (section 11.7), or None."""
    value = headers.get("retry-after", "").strip()
    if not _DIGITS.fullmatch(value) or int(value) > _MAX_DELAY:
        return None
    return float(max(1, int(value)))


def _retry_field(value: bytes) -> float | None:
    """The delay of an event stream's ``retry:`` field in seconds (section 11.5), or None."""
    text = value.decode("ascii", "replace")
    if not _DIGITS.fullmatch(text) or int(text) > _MAX_DELAY:
        return None
    return int(text) / 1000


class _Secret:
    """Holds the token so that no repr, str or vars() of the objects that keep it shows it."""

    __slots__ = ("value",)

    def __init__(self, value: str):
        self.value = value

    def __repr__(self) -> str:
        return "<token>"

    __str__ = __repr__

    def __reduce__(self) -> Any:
        raise TypeError("the token cannot be pickled")


#: What stands for the client's token wherever a server put it into an error.
REDACTED = "[token]"


def _redact(value: Any, token: str) -> Any:
    """value with the token replaced in every string and member name."""
    if isinstance(value, str):
        return value.replace(token, REDACTED)
    if isinstance(value, dict):
        return {_redact(name, token): _redact(member, token) for name, member in value.items()}
    if isinstance(value, list):
        return [_redact(item, token) for item in value]
    return value


def _media_type(value: str) -> tuple[str, dict[str, str]]:
    parts = [part.strip() for part in value.split(";")]
    params = {}
    for part in parts[1:]:
        if "=" in part:
            key, _, val = part.partition("=")
            params[key.strip().lower()] = val.strip().strip('"')
    return parts[0].lower(), params


def _is_json(headers: Mapping[str, str]) -> bool:
    media, params = _media_type(headers.get("content-type", ""))
    return media == "application/json" and params.get("charset", "utf-8").lower() == "utf-8"


class _Body:
    """The body of a response as it arrives: by Content-Length, chunked, or until the connection closes."""

    def __init__(self, reader: asyncio.StreamReader, headers: Mapping[str, str]):
        self._reader = reader
        self._chunked = "chunked" in headers.get("transfer-encoding", "").lower()
        length = headers.get("content-length")
        self._left: int | None = int(length) if length is not None and length.strip().isdigit() else None
        self._chunk_left = 0
        self._done = False

    async def read(self) -> bytes:
        """The next part of the body; b"" at its end."""
        if self._done:
            return b""
        if self._chunked:
            if self._chunk_left == 0:
                size_line = await self._reader.readline()
                if not size_line:
                    raise ConnectionError("the connection closed inside a chunked body")
                size = int(size_line.split(b";")[0].strip() or b"0", 16)
                if size == 0:
                    while (await self._reader.readline()) not in (b"\r\n", b"\n", b""):
                        pass
                    self._done = True
                    return b""
                self._chunk_left = size
            data = await self._reader.read(min(self._chunk_left, 1 << 16))
            if not data:
                raise ConnectionError("the connection closed inside a chunk")
            self._chunk_left -= len(data)
            if self._chunk_left == 0:
                await self._reader.readexactly(2)
            return data
        if self._left is not None:
            if self._left == 0:
                self._done = True
                return b""
            data = await self._reader.read(min(self._left, 1 << 16))
            if not data:
                raise ConnectionError("the connection closed before the end of the body")
            self._left -= len(data)
            return data
        data = await self._reader.read(1 << 16)
        if not data:
            self._done = True
        return data


class Endpoint:
    """An HTTP endpoint of a runtime and the token of one principal."""

    def __init__(self, url: str, token: str, *, request_timeout: float = 120.0, ssl_context: ssl.SSLContext | None = None):
        parts = urlsplit(url)
        if parts.scheme not in ("http", "https") or not parts.hostname:
            raise ValueError(f"the endpoint {url!r} is not an http or https URL with a host")
        if parts.username is not None or parts.password is not None or parts.query or parts.fragment:
            raise ValueError(f"the endpoint {url!r} must be scheme://host[:port][/path], without user information, query or fragment")
        if parts.scheme == "http" and not _loopback(parts.hostname):
            raise ValueError(
                f"the endpoint {url!r} is plain HTTP to a host that is not a loopback address; requests carry a "
                "bearer token and must use TLS (protocol section 11.1)"
            )
        self.host = parts.hostname
        self.port = parts.port or (443 if parts.scheme == "https" else 80)
        self.authority = parts.netloc
        self.prefix = parts.path.rstrip("/")
        self.tls = ssl_context or (ssl.create_default_context() if parts.scheme == "https" else None)
        self.url = url
        self._token = _Secret(check_token(token))
        self.request_timeout = request_timeout
        self.validator = _schema.default()
        self._writers: set[asyncio.StreamWriter] = set()
        self._closed = False
        #: A waiting request is not sent before this time (Retry-After of a principal at its limit).
        self._waits_not_before = 0.0

    def close(self) -> None:
        """Abort every request in flight."""
        self._closed = True
        for writer in list(self._writers):
            writer.transport.abort()

    async def _open(self, method: str, path: str, query: list[tuple[str, str]], body: bytes | None,
                    accept: str, extra: Mapping[str, str] | None) -> tuple[int, dict[str, str], _Body, asyncio.StreamWriter]:
        if self._closed:
            raise ConnectionClosed("the client is closed")
        reader, writer = await asyncio.open_connection(
            self.host, self.port, ssl=self.tls, server_hostname=self.host if self.tls else None, limit=1 << 16
        )
        self._writers.add(writer)
        try:
            target = self.prefix + path
            if query:
                target += "?" + "&".join(f"{name}={value}" for name, value in query)
            lines = [
                f"{method} {target} HTTP/1.1",
                f"Host: {self.authority}",
                f"Authorization: Bearer {self._token.value}",
                f"Accept: {accept}",
                "Connection: close",
            ]
            for name, value in (extra or {}).items():
                lines.append(f"{name}: {value}")
            if body is not None:
                lines.append("Content-Type: application/json")
                lines.append(f"Content-Length: {len(body)}")
            writer.write(("\r\n".join(lines) + "\r\n\r\n").encode("latin-1") + (body or b""))
            await writer.drain()
            status_line = await reader.readline()
            parts = status_line.decode("latin-1").split(" ", 2)
            if len(parts) < 2 or not parts[0].startswith("HTTP/1.") or not parts[1].isdigit():
                raise ConnectionError(f"not an HTTP response: {status_line[:80]!r}")
            status = int(parts[1])
            headers: dict[str, str] = {}
            for _ in range(256):
                line = await reader.readline()
                if line in (b"\r\n", b"\n"):
                    break
                if not line:
                    raise ConnectionError("the connection closed inside the response's head")
                name, _, value = line.decode("latin-1").partition(":")
                key = name.strip().lower()
                headers[key] = (headers[key] + ", " if key in headers else "") + value.strip()
            else:
                raise ConnectionError("the response has too many headers")
            return status, headers, _Body(reader, headers), writer
        except BaseException:
            self._writers.discard(writer)
            writer.transport.abort()
            raise

    def _done(self, writer: asyncio.StreamWriter) -> None:
        self._writers.discard(writer)
        writer.transport.abort()

    async def _exchange_once(self, method: str, path: str, query: list[tuple[str, str]], body: bytes | None,
                             wait: float, timeout: float | None = None) -> _Answer:
        what = f"{method} {path}"
        limit = wait + self.request_timeout if timeout is None else timeout

        async def exchange() -> _Answer:
            status, headers, reader, writer = await self._open(method, path, query, body, "application/json", None)
            received = time.monotonic()
            try:
                data = bytearray()
                while True:
                    part = await reader.read()
                    if not part:
                        break
                    data += part
                    if len(data) > MAX_BODY:
                        raise TransportError(f"{what}: the answer is longer than {MAX_BODY} bytes")
                return _Answer(status, headers, bytes(data), received)
            finally:
                self._done(writer)

        try:
            return await asyncio.wait_for(exchange(), limit)
        except (asyncio.TimeoutError, TimeoutError):
            raise TransportError(f"{what}: no answer within {limit:.1f}s") from None
        except (OSError, ConnectionError, ValueError, asyncio.IncompleteReadError) as exc:
            if self._closed:
                raise ConnectionClosed("the connection to the runtime is closed: close was called") from None
            raise TransportError(f"{what}: {exc or type(exc).__name__}") from None

    async def send(self, method: str, path: str, *, query: list[tuple[str, str]] | None = None, body: Any = None,
                   wait: float = 0.0, waiting: bool = False, timeout: float | None = None) -> _Answer:
        """Send a request and classify its answer: a 2xx answer is returned, an error status with its
        ErrorBody raises the protocol :class:`Error`, anything else raises :class:`TransportError`. A request
        refused before it ran (500 internal, too_many_requests) is sent again after its Retry-After, at most
        five times; a Retry-After longer than the request timeout is not waited for, and the refusal is raised
        (section 11.7 forbids sending the request sooner). Each attempt takes at most ``timeout`` seconds, by default ``wait`` plus the request
        timeout."""
        encoded = None if body is None else _encode_body(body)
        for attempt in range(6):
            if waiting:
                delay = self._waits_not_before - time.monotonic()
                if delay > 0:
                    await asyncio.sleep(delay)
            answer = await self._exchange_once(method, path, query or [], encoded, wait, timeout)
            retry = answer.retry_after()
            if waiting and retry is not None:
                self._waits_not_before = max(self._waits_not_before, time.monotonic() + retry)
            try:
                self.classify(f"{method} {path}", answer)
            except Error as exc:
                if (attempt < 5 and type(exc) is Error and exc.code == Code.INTERNAL and exc.retryable
                        and (exc.data or {}).get("reason") == "too_many_requests"
                        and (retry or 1.0) <= self.request_timeout):
                    await asyncio.sleep(retry or 1.0)
                    continue
                raise
            return answer
        raise AssertionError("unreachable")  # pragma: no cover

    def classify(self, what: str, answer: _Answer) -> None:
        """Check an answer (section 11.3); raise the protocol error or a transport error."""
        if answer.status == 204:
            if answer.body:
                raise TransportError(f"{what}: a 204 answer with a body")
            return
        if answer.status == 200:
            return
        if answer.status in _ERROR_STATUSES:
            if not _is_json(answer.headers):
                raise TransportError(f"{what}: HTTP {answer.status} without a protocol body")
            error = self.error_body(what, answer.body)
            if status_of(error.code) != answer.status:
                raise TransportError(f"{what}: HTTP {answer.status} carries the code {error.code}, whose status is {status_of(error.code)}")
            raise error
        raise TransportError(f"{what}: HTTP {answer.status} is not an answer of the protocol")

    def error_body(self, what: str, body: bytes) -> Error:
        try:
            message = _json.parse_line(body)
        except _json.Malformed as exc:
            raise TransportError(f"{what}: the error body is not JSON: {exc}") from None
        issues = self.validator.issues(_schema.definition("common.schema.json", "ErrorBody"), message)
        if issues:
            raise TransportError(f"{what}: the error body does not validate: {issues[0].path}: {issues[0].reason}")
        # A server or a proxy that echoes the request must not put the token into an error of the client.
        return Error.from_json(_redact(message["error"], self._token.value))

    def result(self, what: str, answer: _Answer, definition: tuple[str, str], envelope: bool) -> Any:
        """The body of a 200 answer, validated against a definition: a host reply definition (the body in a
        reply envelope, as on a pipe) or a definition of the body itself."""
        if not _is_json(answer.headers):
            raise TransportError(f"{what}: a 200 answer of type {answer.headers.get('content-type')!r}")
        try:
            result = _json.parse_line(answer.body)
        except _json.Malformed as exc:
            raise Error(Code.INVALID_MESSAGE, f"the answer to {what} is not a JSON object: {exc}") from None
        value = {"v": 1, "id": "http", "result": result} if envelope else result
        issues = self.validator.issues(_schema.definition(*definition), value)
        if issues:
            first = issues[0]
            raise _peer.invalid(f"the answer to {what} does not validate: {first.path or 'the message'}: {first.reason}", first.path)
        return result

    async def stream(self, path: str, query: list[tuple[str, str]], last_event_id: int | None):
        """Open an event stream; returns (headers, body, writer) for a 200 event stream, raises otherwise."""
        what = f"GET {path} (event stream)"
        extra = {} if last_event_id is None else {"Last-Event-ID": str(last_event_id)}
        try:
            status, headers, body, writer = await asyncio.wait_for(
                self._open("GET", path, query, None, "text/event-stream", extra), self.request_timeout
            )
            received = time.monotonic()
        except (asyncio.TimeoutError, TimeoutError):
            raise TransportError(f"{what}: no answer within {self.request_timeout:.0f}s") from None
        except (OSError, ConnectionError, ValueError, asyncio.IncompleteReadError) as exc:
            if self._closed:
                raise ConnectionClosed("the connection to the runtime is closed: close was called") from None
            raise TransportError(f"{what}: {exc or type(exc).__name__}") from None
        if status == 200 and _media_type(headers.get("content-type", ""))[0] == "text/event-stream":
            return headers, body, writer
        try:
            data = bytearray()
            while len(data) <= MAX_BODY:
                part = await asyncio.wait_for(body.read(), self.request_timeout)
                if not part:
                    break
                data += part
        except (OSError, ConnectionError, ValueError, asyncio.TimeoutError, TimeoutError, asyncio.IncompleteReadError) as exc:
            raise TransportError(f"{what}: {exc or type(exc).__name__}") from None
        finally:
            self._done(writer)
        answer = _Answer(status, headers, bytes(data), received)
        self.classify(what, answer)
        raise TransportError(f"{what}: HTTP {status} of type {headers.get('content-type')!r} is not an event stream")


def host_request(op: str, params: Mapping[str, Any]) -> tuple[str, str, list[tuple[str, str]], Any, float]:
    """The HTTP request of a host operation (section 11.4): method, path, query, body and the wait."""
    rest = dict(params)
    run = rest.pop("run", "")
    run_path = "/v1/runs/" + segment(run if isinstance(run, str) else str(run))
    if op == "start":
        return "POST", "/v1/runs", [], dict(params), 0.0
    if op in ("events", "result", "artifact"):
        path = {"events": run_path + "/events", "result": run_path + "/result"}.get(op)
        if op == "artifact":
            path = run_path + "/artifacts/" + segment(str(rest.pop("ref", "")))
        query = []
        wait = 0.0
        for name in ("after", "limit", "wait_ms", "offset"):
            if name in rest:
                value = rest.pop(name)
                query.append((name, _query_integer(name, value)))
                if name == "wait_ms":
                    wait = value / 1000
        if rest:
            raise ValueError(f"the members {sorted(rest)} of {op} have no place in its HTTP request")
        return "GET", path, query, None, wait
    if op == "resolve":
        request = str(rest.pop("request", ""))
        return "POST", run_path + "/requests/" + segment(request) + "/resolve", [], rest, 0.0
    if op in ("signal", "cancel", "resume"):
        return "POST", run_path + "/" + op, [], rest, 0.0
    raise Error(Code.UNSUPPORTED_OP, f"the operation {op} has no HTTP request", data={"op": op})


#: How many ended event streams a client remembers (section 8.5).
_MAX_ENDED = 4096


class HttpConnection:
    """The host side of an HTTP endpoint, with the interface :class:`reins.aio.Client` and its subscriptions
    use of a pipe's connection."""

    def __init__(self, endpoint: Endpoint, handlers: _peer.Handlers, *, log: Callable[[str], None] | None,
                 stream_idle: float = 45.0, reconnect_timeout: float = 60.0):
        self.endpoint = endpoint
        self.handlers = handlers
        self.error: Error | None = None
        self.closed = asyncio.Event()
        self.describe = None
        self._log = log
        self._loop = asyncio.get_running_loop()
        self._streams: dict[str, _Follow] = {}
        # The IDs of the last _MAX_ENDED event streams that ended or were unsubscribed, oldest first:
        # unsubscribing one succeeds, as the runtime answers on a pipe (section 8.5).
        self._ended: dict[str, None] = {}
        self._next_sub = 0
        self._stream_idle = stream_idle
        self._reconnect_timeout = reconnect_timeout
        self.leaser: Leaser | None = None
        self.worker: str | None = None
        self.serving = False

    def log(self, text: str) -> None:
        if self._log is not None:
            try:
                self._log(text)
            except Exception:  # pragma: no cover
                pass

    async def request(self, op: str, params: Any, subscription: Any = None) -> Any:
        if self.error is not None:
            raise self.error
        if op == "subscribe":
            return await self._subscribe(params, subscription)
        if op == "unsubscribe":
            sub_id = params.get("sub")
            follow = self._streams.pop(sub_id, None)
            if follow is None:
                if sub_id in self._ended:
                    return {}
                raise Error(Code.NOT_FOUND, f"no subscription {sub_id!r} is open on this client", data={"sub": sub_id})
            self._remember_ended(sub_id)
            follow.stop()
            return {}
        if op == "hello":
            raise Error(Code.UNSUPPORTED_OP, "there is no hello for hosts over HTTP (protocol section 11.1)", data={"op": "hello"})
        method, path, query, body, wait = host_request(op, params)
        if op == "start" and self.serving:
            body = self._rewrite_start(body)
        try:
            answer = await self.endpoint.send(method, path, query=query, body=body, wait=wait, waiting=wait > 0)
        except ConnectionClosed:
            raise self.error or ConnectionClosed("the connection to the runtime is closed")
        if answer.status != 200:
            raise TransportError(f"{method} {path}: HTTP {answer.status} is not an answer of {op}")
        return self.endpoint.result(f"{method} {path}", answer, ("host.schema.json", _REPLY_DEFINITIONS[op]), True)

    def _rewrite_start(self, body: dict[str, Any]) -> dict[str, Any]:
        """A controller or a policy of kind host that this client serves becomes the remote worker's, and workers
        names the remote worker (section 11.6). One that it does not serve is sent as it is, and the runtime
        refuses it (section 11.4)."""
        config = body.get("config")
        if not isinstance(config, dict):
            return body
        config = dict(config)
        for member, served in (("controller", self.handlers.controllers), ("policy", self.handlers.policies)):
            item = config.get(member)
            if isinstance(item, dict) and item.get("kind") == "host" and item.get("name") in served:
                config[member] = {**item, "kind": "worker", "worker": self.worker}
        workers = dict(config.get("workers") or {})
        workers.setdefault(self.worker, {"kind": "remote"})
        config["workers"] = workers
        return {**body, "config": config}

    async def _subscribe(self, params: Mapping[str, Any], subscription: Any) -> Any:
        run = params.get("run")
        after = params.get("after", 0)
        _query_integer("after", after)
        follow = _Follow(self, subscription, str(run), after)
        await follow.open_first()
        if self.error is not None:
            follow.stop()
            raise self.error
        self._next_sub += 1
        sub_id = f"sse-{self._next_sub}"
        follow.id = sub_id
        self._streams[sub_id] = follow
        subscription._start(sub_id)
        follow.begin()
        return {"sub": sub_id}

    def drop_subscription(self, sub_id: str, subscription: Any) -> None:
        # Nothing more is delivered to the subscription: its event stream ends here (there is no request to
        # send; the unsubscribe that follows finds no stream, which the subscription takes as done).
        follow = self._streams.get(sub_id)
        if follow is not None and follow.subscription is subscription:
            del self._streams[sub_id]
            self._remember_ended(sub_id)
            follow.stop()

    def unsubscribe_quietly(self, sub_id: str) -> None:
        follow = self._streams.pop(sub_id, None)
        if follow is not None:
            self._remember_ended(sub_id)
            follow.stop()

    def forget(self, follow: "_Follow") -> None:
        if follow.id is not None and self._streams.get(follow.id) is follow:
            del self._streams[follow.id]
            self._remember_ended(follow.id)

    def _remember_ended(self, sub_id: str) -> None:
        # An event stream of this client is over: unsubscribing it succeeds from now on (section 8.5), for
        # the last _MAX_ENDED of them, as many as the reference runtime remembers on a pipe.
        if sub_id in self._ended:
            return
        if len(self._ended) >= _MAX_ENDED:
            del self._ended[next(iter(self._ended))]
        self._ended[sub_id] = None

    def fail(self, cause: Error) -> None:
        if self.error is not None:
            return
        if not isinstance(cause, ConnectionClosed):
            closed = ConnectionClosed(cause.message)
            closed.code, closed.data = cause.code, cause.data
            cause = closed
        self.error = cause
        self.closed.set()
        streams, self._streams = self._streams, {}
        for follow in streams.values():
            follow.stop()
            follow.subscription._finish(cause, False)
        self.endpoint.close()

    async def aclose(self, limit: float) -> None:
        if self.leaser is not None:
            await self.leaser.stop(limit)


class _Follow:
    """A subscription over HTTP: an event stream (section 11.5) reconnected with Last-Event-ID until the run's
    final event, unsubscribe or a failure."""

    def __init__(self, conn: HttpConnection, subscription: Any, run: str, after: int):
        self.conn = conn
        self.subscription = subscription
        self.run = run
        self.last = after
        self.id: str | None = None
        self._task: asyncio.Task[None] | None = None
        self._first: tuple[Any, Any, Any] | None = None
        self._stopped = False
        self._writer: asyncio.StreamWriter | None = None

    async def open_first(self) -> None:
        self._first = await self.conn.endpoint.stream(f"/v1/runs/{segment(self.run)}/events", [("after", str(self.last))], None)

    def begin(self) -> None:
        self._task = asyncio.get_running_loop().create_task(self._follow())

    def stop(self) -> None:
        self._stopped = True
        if self._writer is not None:
            self._writer.transport.abort()
        if self._task is not None:
            self._task.cancel()
        elif self._first is not None:
            self._first[2].transport.abort()

    async def _follow(self) -> None:
        endpoint = self.conn.endpoint
        delay = 1.0
        failing_since: float | None = None
        current = self._first
        self._first = None
        try:
            while True:
                assert current is not None
                headers, body, writer = current
                self._writer = writer
                outcome = await self._read(headers, body)
                endpoint._done(writer)
                self._writer = None
                if outcome.get("retry"):
                    delay = outcome["retry"]
                if outcome.get("done"):
                    return
                if outcome.get("error") is not None:
                    self.subscription._finish(outcome["error"], False)
                    return
                if outcome.get("received"):
                    failing_since = None
                if outcome.get("clean") and not outcome.get("received") and await self._ended():
                    self.subscription._finish(None, True)
                    return
                while True:
                    if failing_since is None:
                        failing_since = time.monotonic()
                    await asyncio.sleep(delay)
                    try:
                        current = await endpoint.stream(f"/v1/runs/{segment(self.run)}/events", [], self.last)
                        break
                    except TransportError as exc:
                        if time.monotonic() - failing_since > self.conn._reconnect_timeout:
                            self.subscription._finish(
                                TransportError(f"the event stream of {self.run} could not be reconnected: {exc.message}"), False
                            )
                            return
                        self.conn.log(f"reins: reconnecting the event stream of {self.run} failed: {exc.message}")
                    except Error as exc:
                        if not isinstance(exc, ConnectionClosed):
                            self.subscription._finish(exc, False)
                        return
        except asyncio.CancelledError:
            pass
        finally:
            if self._writer is not None:
                endpoint._done(self._writer)
            self.conn.forget(self)

    async def _ended(self) -> bool:
        try:
            page = await self.conn.request("events", {"run": self.run, "after": self.last, "limit": 1})
        except Error:
            return False
        return bool(page.get("done")) and not page.get("events")

    async def _read(self, headers: Mapping[str, str], body: _Body) -> dict[str, Any]:
        outcome: dict[str, Any] = {}
        retry = _retry_after(headers)
        if retry is not None:
            outcome["retry"] = retry
        buffer = bytearray()
        scanned = 0  # the bytes of buffer known to hold no line feed
        event_id: str | None = None
        event_type = ""
        data: list[bytes] = []
        data_size = 0
        too_long = Error(Code.INVALID_MESSAGE, f"an event of the stream of {self.run} is longer than {MAX_BODY} bytes")
        while True:
            try:
                part = await asyncio.wait_for(body.read(), self.conn._stream_idle)
            except (asyncio.TimeoutError, TimeoutError, OSError, ConnectionError, ValueError, asyncio.IncompleteReadError):
                return outcome
            if not part:
                outcome["clean"] = True
                return outcome
            buffer += part
            start = 0
            while True:
                end = buffer.find(b"\n", max(start, scanned))
                if end < 0:
                    break
                line = bytes(buffer[start:end]).rstrip(b"\r")
                start = end + 1
                if not line:
                    if data:
                        outcome["received"] = True
                        done, failure = self._dispatch(event_id, event_type, b"\n".join(data))
                        if done or failure is not None:
                            outcome["done"] = done
                            outcome["error"] = failure
                            return outcome
                    event_id, event_type, data, data_size = None, "", [], 0
                    continue
                if line.startswith(b":"):
                    continue
                field, _, value = line.partition(b":")
                if value.startswith(b" "):
                    value = value[1:]
                if field == b"id":
                    event_id = value.decode("utf-8", "replace")
                elif field == b"event":
                    event_type = value.decode("utf-8", "replace")
                elif field == b"data":
                    # One event is one line of JSON (section 11.5): data lines that add up to more than a
                    # message may hold are not buffered without bound.
                    data_size += len(value) + 1
                    if data_size > MAX_BODY + 1:
                        outcome["error"] = too_long
                        return outcome
                    data.append(value)
                elif field == b"retry" and _retry_field(value) is not None:
                    outcome["retry"] = _retry_field(value)
            del buffer[:start]
            scanned = len(buffer)
            if len(buffer) > MAX_BODY + len("data: \r"):
                outcome["error"] = too_long
                return outcome

    def _dispatch(self, event_id: str | None, event_type: str, data: bytes) -> tuple[bool, Error | None]:
        from .events import Event

        def bad(text: str) -> Error:
            return Error(Code.INVALID_MESSAGE, f"an event of the stream of {self.run} {text}")

        try:
            message = _json.parse_line(data)
        except _json.Malformed as exc:
            return False, bad(f"is not a JSON object: {exc}")
        notification = {"v": 1, "op": "event", "sub": "sse", "event": message}
        issues = self.conn.endpoint.validator.issues(_schema.definition("host.schema.json", "EventNotification"), notification)
        if issues:
            first = issues[0]
            return False, _peer.invalid(f"an event of the stream of {self.run} does not validate: {first.path or 'the message'}: {first.reason}", first.path)
        event = Event.from_json(message)
        if message.get("type") != event_type:
            return False, bad(f"has the type {message.get('type')!r} but the message names {event_type!r}")
        if message.get("run") != self.run:
            return False, bad(f"belongs to the run {message.get('run')!r}")
        if message.get("ephemeral") is True:
            if event_id is not None:
                return False, bad(f"is ephemeral but carries the id {event_id!r}")
            self.subscription._push(event, len(data))
            return False, None
        seq = message.get("seq")
        if event_id != str(seq):
            return False, bad(f"has seq {seq} but the message id {event_id!r}")
        if seq <= self.last:
            return False, None  # delivered at least once across reconnections (section 11.5)
        if seq != self.last + 1:
            # Durable events have no gaps (section 8.13): one was lost on the way.
            return False, bad(f"has seq {seq}, but the last durable event delivered has seq {self.last}: the stream skipped durable events")
        self.last = seq
        self.subscription._push(event, len(data))
        if self.subscription._overflowed:
            # The reader fell behind: this stream ends, and the subscription opens another after the last
            # event it holds once the reader caught up.
            return True, None
        if message.get("type") in FINAL_EVENTS:
            self.subscription._finish(None, True)
            return True, None
        return False, None


# -- remote workers (section 11.6) --


class _LeaseTransport(_peer.Transport):
    """What a served half's :class:`reins._peer.Connection` reads and writes: nothing comes in but the end (the
    leaser hands it each request with :meth:`reins._peer.Connection.serve_request` and cancels with
    :meth:`reins._peer.Connection.cancel_inbound`), and deltas and replies go out to the lease of their
    request."""

    def __init__(self, leaser: "Leaser"):
        self._leaser = leaser
        self._input: asyncio.Queue[bytes] = asyncio.Queue()
        self._tail = b""

    def end(self) -> None:
        self._input.put_nowait(b"")

    async def read(self) -> bytes:
        return await self._input.get()

    async def write(self, data: bytes) -> None:
        buffer = self._tail + data
        lines = buffer.split(b"\n")
        self._tail = lines.pop()
        for line in lines:
            if line.strip():
                self._leaser.route(line)

    async def close(self) -> None:
        return None


class _Held:
    """A lease this worker holds. The served half handles its request under the lease ID, which is unique where
    request IDs are not (call IDs are unique within a run only); what is posted to the lease carries the
    request's own id."""

    def __init__(self, lease: str, request: str, run: str, expires_in: float, received: float):
        self.lease = lease
        self.request = request
        self.run = run
        #: The lease's time counts from its answer (received), not from when the answer had been read and checked.
        self.expires = received + expires_in
        #: What waits to be posted, in the order the handler wrote it: (line, whether it is a delta). Deltas only,
        #: and the reply last; bounded by _WAITING_DELTAS and _WAITING_DELTA_BYTES (see Leaser.route).
        self.queue: collections.deque[tuple[bytes, bool]] = collections.deque()
        self.queued = asyncio.Event()
        self.delta_bytes = 0  # of the deltas in queue
        self.dropping = False  # deltas were dropped since the last one the runtime took (logged once)
        self.replied = False
        self.ended = False
        self.tasks: list[asyncio.Task[Any]] = []


_PROVIDE_MEMBER = re.compile(r"(^|/)provides/(controllers/\d+/capabilities|models/\d+/features|context_builders|observers)(/|$)")


def _provide_member(path: Any) -> bool:
    """Whether an error's ``data.path`` points into a member of an announcement that needs the worker capability
    ``provide`` (revision 1.4)."""
    return isinstance(path, str) and _PROVIDE_MEMBER.search(path) is not None


class Leaser:
    """Serves handlers as the remote worker ``worker``: announces them, leases their requests one long poll at
    a time while fewer than ``leases`` are held, and hands each request to a served half that runs the same
    handler code as on a pipe."""

    def __init__(self, endpoint: Endpoint, handlers: _peer.Handlers, *, worker: str, name: str, version: str,
                 capabilities: list[str], log: Callable[[str], None], leases: int = 16, reconnect_log: float = 60.0):
        self.endpoint = endpoint
        self.worker = worker
        self.path = "/v1/workers/" + segment(worker)
        self._name = name
        self._version = version
        self._capabilities = list(capabilities)
        #: The last announcement the runtime took.
        self.announced: dict[str, Any] | None = None
        self._announcing = asyncio.Lock()
        self._log = log
        self._slots = asyncio.Semaphore(leases)
        self._held: dict[str, _Held] = {}  # by lease ID
        self._requests: dict[tuple[str, str], _Held] = {}  # by run and request ID
        self._transport = _LeaseTransport(self)
        self.served = _peer.Connection(self._transport, handlers, role="worker", peer="the runtime", log=log)
        self.served.call_artifacts = self._lease_artifacts
        self._task: asyncio.Task[None] | None = None
        self._stopping = False
        self.hello: dict[str, Any] | None = None
        self.on_announce: Callable[[dict[str, Any]], None] | None = None
        self._reconnect_log = reconnect_log

    def _body(self, policies: bool = False, extended: bool = False) -> dict[str, Any]:
        return announcement(
            self.served.handlers, name=self._name, version=self._version, capabilities=self._capabilities,
            policies=policies, extended=extended,
        )

    async def announce(self) -> dict[str, Any]:
        """Announce the worker. A worker that serves policies announces a second time, with its policies, when
        the response lists the worker capability ``policies`` (section 11.6, revision 1.4); until then, and when
        the runtime does not list it, a policy query is answered ``unsupported_capability``. The same second
        announcement carries what needs the worker capability ``provide`` (controllers' capabilities, models'
        chat features, context builders and observers) once the response lists it."""
        async with self._announcing:
            handlers = self.served.handlers
            handlers.policies_listed = False
            body = self._body()
            result = await self._announce_once(body)
            listed = result.get("capabilities") or []
            policies = bool(handlers.policies) and Capability.POLICIES in listed
            extended = handlers.needs_provide() and Capability.PROVIDE in listed
            if policies or extended:
                body = self._body(policies, extended)
                try:
                    result = await self._announce_once(body)
                except Error as exc:
                    # A runtime that listed provide but refuses its members (or a proxy that strips them): the
                    # worker announces without them and keeps the connection's set (revision 1.4).
                    path = (exc.data or {}).get("path") if isinstance(exc.data, dict) else None
                    if not extended or exc.code != Code.INVALID_MESSAGE or not _provide_member(path):
                        raise
                    self._log(f"reins: the runtime refused the provide members of the remote worker {self.worker} "
                              f"({exc.message}); it is announced without them")
                    body = self._body(policies, False)
                    result = await self._announce_once(body)
            handlers.policies_listed = policies
            self.announced = body
            self.hello = result
            if self.on_announce is not None:
                self.on_announce(result)
            return result

    async def update(self, provision: Any = None, withdrawal: Any = None) -> ProvidedNames:
        """Change what the worker announces (section 11.6, revision 1.4: over HTTP a remote worker announces
        again instead of ``provide``): the served items that ``provision`` names are announced again, the names
        of ``withdrawal`` no longer. The handlers of what ``provision`` names must be served (a name that is not
        is ``not_found``); its items' other members are ignored, the handlers' own are announced. Returns the
        names the worker announces afterwards, per kind (as ``ProvideResult``)."""
        handlers = self.served.handlers
        named = _peer.names_of(provision)
        for kind, names in named.items():
            for name in names:
                if name not in getattr(handlers, kind):
                    raise Error(Code.NOT_FOUND, f"the remote worker serves no {kind} item {name!r}", data={"kind": kind, "name": name})
        handlers.release(named)
        handlers.withhold(_peer._selection(withdrawal))
        try:
            await self.announce()
        except BaseException:
            handlers.withhold(named)  # the runtime may not know them: an agent that needs them announces them again
            raise
        provides = (self.announced or {}).get("provides") or {}
        return ProvidedNames(**{
            kind: sorted(item["name"] for item in provides.get(kind) or []) for kind in _peer.KINDS
        })

    def _lease_artifacts(self, msg_id: str, message: dict[str, Any], create: bool) -> CallArtifacts:
        """The artifacts of a leased request: the lease steps ``artifact_put`` and ``artifact_read`` of its lease
        (section 11.6), whose ID the served half gets as ``msg_id``."""
        run = message.get("run", "") if isinstance(message.get("run"), str) else ""
        steps = f"{self.path}/leases/{segment(msg_id)}/artifacts"

        async def put(params: dict[str, Any]) -> Any:
            what = f"POST {steps}"
            answer = await self.endpoint.send("POST", steps, body=params)
            return self.endpoint.result(what, answer, ("common.schema.json", "ArtifactRef"), False)

        async def read(ref: str, of_run: str | None, offset: int | None, limit: int | None) -> Any:
            query: list[tuple[str, str]] = []
            if offset is not None:
                query.append(("offset", str(int(offset))))
            if limit is not None:
                query.append(("limit", str(int(limit))))
            if of_run is not None:
                query.append(("run", segment(of_run)))
            path = f"{steps}/{segment(ref)}"
            answer = await self.endpoint.send("GET", path, query=query)
            return self.endpoint.result(f"GET {path}", answer, ("host.schema.json", "ArtifactResult"), False)

        return CallArtifacts(msg_id, run, create=create, put=put, read=read, loop=asyncio.get_running_loop())

    async def _announce_once(self, body: dict[str, Any]) -> dict[str, Any]:
        what = f"POST {self.path}/hello"
        answer = await self.endpoint.send("POST", self.path + "/hello", body=body)
        if answer.status != 200:
            raise TransportError(f"{what}: HTTP {answer.status} is not an answer of announce")
        result = self.endpoint.result(what, answer, ("host.schema.json", "HostHelloResult"), False)
        if result.get("protocol") != 1:
            raise Error(Code.UNSUPPORTED_VERSION, f"the runtime chose protocol version {result.get('protocol')} for the remote worker")
        return result

    def start(self) -> None:
        self._task = asyncio.get_running_loop().create_task(self._run())

    async def _run(self) -> None:
        backoff = 0.05
        failing_since: float | None = None
        while not self._stopping:
            await self._slots.acquire()
            try:
                leased = await self._lease_one()
            except asyncio.CancelledError:
                self._slots.release()
                return
            except Error as exc:
                self._slots.release()
                if self._stopping or isinstance(exc, ConnectionClosed):
                    return
                if exc.code == Code.CONFLICT and (exc.data or {}).get("reason") == "hello_required" and type(exc) is Error:
                    try:
                        await self.announce()
                        self._log(f"reins: announced the remote worker {self.worker} again")
                        continue
                    except Error as again:
                        exc = again
                if failing_since is None:
                    failing_since = time.monotonic()
                if time.monotonic() - failing_since > self._reconnect_log:
                    self._log(f"reins: the lease loop of the remote worker {self.worker} keeps failing: {exc.message}")
                    failing_since = time.monotonic()
                await asyncio.sleep(backoff)
                backoff = min(backoff * 2, 2.0)
                continue
            backoff, failing_since = 0.05, None
            if not leased:
                self._slots.release()

    async def _lease_one(self) -> bool:
        answer = await self.endpoint.send("POST", self.path + "/lease", body={"wait_ms": 30000}, wait=30.0, waiting=True)
        if answer.status == 204:
            retry = answer.retry_after()
            if retry:
                await asyncio.sleep(retry)
            return False
        lease = self.endpoint.result(f"POST {self.path}/lease", answer, ("adapter.schema.json", "Lease"), False)
        request = lease["request"]
        held = _Held(lease["lease"], request["id"], request.get("run", ""), lease["expires_in_ms"] / 1000, answer.received)
        previous = self._requests.get((held.run, held.request))
        self._held[held.lease] = held
        self._requests[(held.run, held.request)] = held
        if previous is not None:
            # The request was leased again (its earlier lease expired here unnoticed): the earlier handler stops.
            self._end(previous, answered=False)
        loop = asyncio.get_running_loop()
        held.tasks.append(loop.create_task(self._post(held)))
        held.tasks.append(loop.create_task(self._renew(held, lease["expires_in_ms"] / 1000, answer.received)))
        self.served.serve_request(request, held.lease)
        return True

    def route(self, line: bytes) -> None:
        try:
            message = _json.parse_line(line)
        except _json.Malformed as exc:
            self._log(f"reins: the served handlers wrote a line that is not a message: {exc}")
            return
        held = self._held.get(message.get("id"))  # the served half answers under the lease ID
        if held is None or held.ended or held.replied:
            return
        delta = "delta" in message
        if not delta:
            held.replied = True
        else:
            # While the runtime does not take the deltas, the backlog stays bounded: the oldest waiting deltas
            # make room for this one. Only deltas wait before the reply, which ends what is routed.
            dropped = False
            while held.queue and (len(held.queue) >= _WAITING_DELTAS
                                  or held.delta_bytes + len(line) > _WAITING_DELTA_BYTES):
                oldest, _ = held.queue.popleft()
                held.delta_bytes -= len(oldest)
                dropped = True
            if dropped and not held.dropping:
                held.dropping = True
                self._log(f"reins: the runtime does not take the deltas of {held.request}: the oldest waiting deltas "
                          f"are dropped (at most {_WAITING_DELTAS} deltas or {_WAITING_DELTA_BYTES} bytes wait)")
            held.delta_bytes += len(line)
        held.queue.append((line, delta))
        held.queued.set()

    def _end(self, held: _Held, *, answered: bool) -> None:
        if held.ended:
            return
        held.ended = True
        if self._held.get(held.lease) is held:
            del self._held[held.lease]
        if self._requests.get((held.run, held.request)) is held:
            del self._requests[(held.run, held.request)]
        if not answered and not held.replied:
            self.served.cancel_inbound(held.lease)
        held.queue.clear()
        held.delta_bytes = 0
        current = asyncio.current_task()
        for task in held.tasks:
            if task is not current:
                task.cancel()
        self._slots.release()

    async def _post(self, held: _Held) -> None:
        while True:
            while not held.queue:
                held.queued.clear()
                await held.queued.wait()
            line, delta = held.queue.popleft()
            if delta:
                held.delta_bytes -= len(line)
            step = "/delta" if delta else "/reply"
            path = f"{self.path}/leases/{segment(held.lease)}{step}"
            body = _json.parse_line(line)
            body["id"] = held.request  # the runtime expects the leased request's own id
            pause = _RESEND_FIRST
            while True:
                try:
                    answer = await self.endpoint.send("POST", path, body=body)
                    self.endpoint.result(f"POST {path}", answer, ("common.schema.json", "Empty"), False)
                except TransportError as exc:
                    # The outcome is unknown (the runtime may be restarting): the step is sent again after a
                    # growing pause until the lease would have expired (durable_leases); a duplicate reply is
                    # answered "answered". Deltas stay in order: the next one waits for this one.
                    left = held.expires - time.monotonic()
                    if left <= 0:
                        if delta:
                            self._log(f"reins: a delta of {held.request} was lost: {exc.message}")
                            break
                        self._log(f"reins: the reply to {held.request} could not be delivered before its lease expired: {exc.message}")
                        self._end(held, answered=True)
                        return
                    await asyncio.sleep(min(pause, left))
                    pause = min(pause * 2, _RESEND_MOST)
                    continue
                except ConnectionClosed:
                    return
                except Error as exc:
                    if delta and exc.code == Code.INVALID_MESSAGE:
                        self._log(f"reins: the runtime refused a delta of {held.request}: {exc.message}")
                        break
                    answered = exc.code == Code.LEASE_EXPIRED and (exc.data or {}).get("reason") == "answered"
                    if not answered:
                        self._log(f"reins: the {step[1:]} of {held.request} was not taken: {exc.message}")
                    self._end(held, answered=not delta or answered)
                    return
                if not delta:
                    self._end(held, answered=True)
                    return
                held.dropping = False
                break

    async def _renew(self, held: _Held, expires_in: float, received: float) -> None:
        """Renew the lease when half of its time is left, but at most every :data:`_MIN_RENEW_WAIT` seconds;
        a renewal that has no answer once the lease expired (or within :data:`_MIN_RENEW_TIMEOUT`) is a
        transport failure. After a transport failure the handler keeps working and the renewal is sent again,
        after a pause that grows from :data:`_RESEND_FIRST` to :data:`_RESEND_MOST`, until the lease would have
        expired by its last renewal (``durable_leases``): a runtime that restarted has restored it.

        The lease's time counts from the answer that granted it (``received``) or renewed it last: the first
        renewal is due half a lease after the lease's answer arrived, and at once if reading a large request took
        longer than that."""
        wait = max(max(expires_in / 2, _MIN_RENEW_WAIT) - (time.monotonic() - received), 0.0)
        pause = _RESEND_FIRST
        path = f"{self.path}/leases/{segment(held.lease)}/renew"
        while True:
            await asyncio.sleep(wait)
            try:
                bound = max(held.expires - time.monotonic(), _MIN_RENEW_TIMEOUT)
                answer = await self.endpoint.send("POST", path, body={}, timeout=bound)
                renewal = self.endpoint.result(f"POST {path}", answer, ("adapter.schema.json", "LeaseRenewal"), False)
                expires_in = renewal["expires_in_ms"] / 1000
                held.expires = answer.received + expires_in
                wait = max(expires_in / 2, _MIN_RENEW_WAIT)
                pause = _RESEND_FIRST
                continue
            except TransportError:
                left = held.expires - time.monotonic()
                if left <= 0:
                    if not held.replied:
                        self._end(held, answered=False)
                    return
                wait = min(pause, left)
                pause = min(pause * 2, _RESEND_MOST)
            except ConnectionClosed:
                return
            except Error:
                # cancelled, deadline_exceeded or lease_expired: the request is closed for this worker.
                if not held.replied:
                    self._end(held, answered=False)
                return

    async def stop(self, limit: float) -> bool:
        """Stop leasing and cancel the handlers of leased requests; their leases expire unanswered. Returns
        whether every handler returned within limit seconds."""
        self._stopping = True
        if self._task is not None:
            self._task.cancel()
            try:
                await self._task
            except (asyncio.CancelledError, Exception):
                pass
        for held in list(self._held.values()):
            for task in held.tasks:
                task.cancel()
        self._transport.end()
        self.served.fail(ConnectionClosed("the remote worker stopped"))
        returned = await self.served.wait_handlers(limit)
        await self.served.aclose_io(1.0)
        return returned


def announcement(handlers: _peer.Handlers, *, name: str, version: str, capabilities: list[str],
                 policies: bool = False, extended: bool = False) -> dict[str, Any]:
    """The body of announce: ``capabilities`` and the worker capability ``durable_leases`` (protocol section
    11.6, revision 1.4), which the :class:`Leaser` always honours: it keeps a lease's work through a transport
    failure and sends the step again until the lease would have expired, so a runtime that restarts restores
    the lease and takes the reply. A worker that serves policies also lists the worker capability ``policies``;
    its policies are under ``provides.policies`` only with ``policies`` (the second announcement). A worker
    lists ``provide`` when something it serves needs it (a controller that declares its capabilities, a model
    that declares chat features, a context builder or an observer), which ``provides`` carries only with
    ``extended`` (the second announcement), and ``artifacts`` when it serves a tool or a controller (the lease
    steps ``artifact_put`` and ``artifact_read``). Host capabilities are never listed."""
    provides = handlers.provides(policies, extended=extended)
    left_out = (
        Capability.DURABLE_LEASES, Capability.POLICIES, Capability.PROVIDE, Capability.ARTIFACTS,
        Capability.REMOTE_WORKERS, Capability.WORKER_POLICIES,
    )
    listed = [capability for capability in capabilities if capability not in left_out]
    listed.append(Capability.DURABLE_LEASES)
    if handlers.policies:
        listed.append(Capability.POLICIES)
    if handlers.needs_provide():
        listed.append(Capability.PROVIDE)
    if handlers.tools or handlers.controllers:
        listed.append(Capability.ARTIFACTS)
    return {
        "protocol": {"min": 1, "max": 1},
        "worker": {"name": name, "version": version},
        "capabilities": listed,
        "provides": provides,
    }
