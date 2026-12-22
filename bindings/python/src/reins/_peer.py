"""The connection core shared by the host client (:mod:`reins.aio`) and the worker SDK (:mod:`reins.worker`).

One reader task reads lines and dispatches them; one writer task writes every outbound line in order. The
reader never waits for a handler: served requests run in their own tasks, and their replies and deltas go
through the writer.
"""

from __future__ import annotations

import asyncio
import functools
import inspect
import os
import threading
import time
import traceback
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field
from typing import Any, Awaitable, Callable, Mapping

from . import _json, _schema
from .errors import Code, ConnectionClosed, Error, application_code, describe, describe_repr, registered
from .served import (
    MISSING,
    DecideCall,
    Decision,
    EmitItem,
    ModelCall,
    PolicyDecision,
    PolicyQuery,
    ToolCall,
    ToolResult,
)
from .extensions import CallArtifacts, ContextRequest, ContextValue, ObserverBatch, ProvidedNames, Provision
from .types import Evidence, NamedItem, ProvidedController, ProvidedModel, ToolSpec, WorkspaceHandle

PROTOCOL_VERSION = 1

Trace = Callable[[str, bytes], None]
Log = Callable[[str], None]

_REPLY_DEFINITIONS = {
    "hello": "HostHelloReply",
    "start": "StartReply",
    "events": "EventsReply",
    "subscribe": "SubscribeReply",
    "unsubscribe": "UnsubscribeReply",
    "signal": "SignalReply",
    "resolve": "ResolveReply",
    "cancel": "CancelReply",
    "resume": "ResumeReply",
    "result": "ResultReply",
    "artifact": "ArtifactReply",
    "provide": "ProvideReply",
    "put_artifact": "PutArtifactReply",
}

#: The replies a worker gets to its own requests (section 7.10, revision 1.4).
_WORKER_REPLY_DEFINITIONS = {
    "artifact": "WorkerArtifactReply",
    "put_artifact": "WorkerPutArtifactReply",
}

#: The kinds of what a host or a worker provides, in the order of ``provides``.
KINDS = ("controllers", "tools", "models", "policies", "context_builders", "observers")


# --- transports ----------------------------------------------------------------------------------------------


class Transport:
    """A byte stream in each direction."""

    async def read(self) -> bytes:  # pragma: no cover - interface
        raise NotImplementedError

    async def write(self, data: bytes) -> None:  # pragma: no cover - interface
        raise NotImplementedError

    async def close(self) -> None:  # pragma: no cover - interface
        raise NotImplementedError


class StreamTransport(Transport):
    """asyncio streams, such as the pipes of a child process."""

    def __init__(self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter):
        self._reader = reader
        self._writer = writer

    async def read(self) -> bytes:
        return await self._reader.read(1 << 16)

    async def write(self, data: bytes) -> None:
        self._writer.write(data)
        await self._writer.drain()

    async def close(self) -> None:
        try:
            self._writer.close()
            await self._writer.wait_closed()
        except (OSError, RuntimeError):
            pass


class FdTransport(Transport):
    """Two file descriptors, read and written by threads of their own, so that standard input and output
    work whatever they are (pipes, files, terminals)."""

    def __init__(self, read_fd: int, write_fd: int):
        self._read_fd = read_fd
        self._write_fd = write_fd
        self._reader = ThreadPoolExecutor(1, thread_name_prefix="reins-read")
        self._writer = ThreadPoolExecutor(1, thread_name_prefix="reins-write")

    async def read(self) -> bytes:
        loop = asyncio.get_running_loop()
        return await loop.run_in_executor(self._reader, os.read, self._read_fd, 1 << 16)

    async def write(self, data: bytes) -> None:
        loop = asyncio.get_running_loop()
        await loop.run_in_executor(self._writer, _write_all, self._write_fd, data)

    async def close(self) -> None:
        self._writer.shutdown(wait=False)
        self._reader.shutdown(wait=False)


def _write_all(fd: int, data: bytes) -> None:
    view = memoryview(data)
    while view:
        written = os.write(fd, view)
        view = view[written:]


class _TooLong:
    pass


TOO_LONG = _TooLong()


class LineSplitter:
    """Splits a byte stream into lines on LF only; a line longer than the protocol allows (16 MiB with its
    LF) becomes :data:`TOO_LONG`. A trailing CR is part of the line and is JSON whitespace."""

    def __init__(self) -> None:
        self._buffer = bytearray()
        self._skipping = False

    def feed(self, chunk: bytes) -> list[Any]:
        out: list[Any] = []
        start = 0
        while True:
            index = chunk.find(b"\n", start)
            if index < 0:
                rest = chunk[start:]
                if not self._skipping:
                    if len(self._buffer) + len(rest) >= _json.MAX_LINE:
                        self._skipping = True
                        self._buffer.clear()
                    else:
                        self._buffer += rest
                return out
            piece = chunk[start:index]
            if self._skipping:
                out.append(TOO_LONG)
            elif len(self._buffer) + len(piece) + 1 > _json.MAX_LINE:
                out.append(TOO_LONG)
            else:
                self._buffer += piece
                out.append(bytes(self._buffer))
            self._buffer.clear()
            self._skipping = False
            start = index + 1

    def finish(self) -> list[Any]:
        if self._skipping:
            return [TOO_LONG]
        if self._buffer:
            line = bytes(self._buffer)
            self._buffer.clear()
            return [line]
        return []


# --- helpers -------------------------------------------------------------------------------------------------


def encode_line(message: Any) -> bytes:
    """One message as a line. Raises :class:`Error` (``invalid_message``) when it is longer than a line may
    be, and ValueError or TypeError when it cannot be encoded."""
    data = _json.dumps(message) + b"\n"
    if len(data) > _json.MAX_LINE:
        raise Error(
            Code.INVALID_MESSAGE,
            f"the message needs {len(data)} bytes, more than the {_json.MAX_LINE} a line may hold; "
            "larger content travels as an artifact",
        )
    return data


def version_ok(value: Any) -> bool:
    return value == 1 and not isinstance(value, bool)


def version_error(value: Any) -> Error:
    """The error for a message whose v is not 1 (section 2.7, step 3): another integer is unsupported_version; a
    missing v, or one that is not an integer, is invalid_message at /v (a missing member or one of the wrong type,
    as the runtime reports it)."""
    if value is MISSING or isinstance(value, bool) or not isinstance(value, int):
        what = "missing" if value is MISSING else "not an integer"
        return Error(Code.INVALID_MESSAGE, f"the member `v` is {what}", data={"path": "/v"})
    return Error(
        Code.UNSUPPORTED_VERSION,
        f"protocol version {_json.dumps_text(value) if value is not MISSING else 'absent'} is not supported",
        data={"received": value, "supported": {"min": PROTOCOL_VERSION, "max": PROTOCOL_VERSION}},
    )


def invalid(message: str, path: str | None = None) -> Error:
    return Error(Code.INVALID_MESSAGE, message, data={"path": path} if path is not None else None)


def error_for(exc: BaseException, fallback: str) -> Error:
    """The error object a served handler's exception becomes."""
    if isinstance(exc, Error) and exc.code:
        if registered(exc.code) or application_code(exc.code):
            return exc
        return Error(
            fallback,
            f"{exc.message} (the code {exc.code!r} is neither in the registry nor an application code)",
            retryable=exc.retryable,
            data=exc.data,
        )
    if isinstance(exc, asyncio.CancelledError):
        return Error(Code.CANCELLED, "the call was cancelled")
    text = describe(exc) or type(exc).__name__
    return Error(fallback, text)


def is_async(fn: Any) -> bool:
    if inspect.iscoroutinefunction(fn):
        return True
    call = getattr(fn, "__call__", None)
    return call is not None and inspect.iscoroutinefunction(call)


_threads_lock = threading.Lock()
_threads_idle = threading.Condition(_threads_lock)
_threads_running = 0


def running_threads() -> int:
    """How many plain-function handlers are running in threads (a thread cannot be stopped: a handler
    that was cancelled may still be running)."""
    with _threads_lock:
        return _threads_running


def _thread_ended() -> None:
    """One handler less in a thread; the caller holds the lock."""
    global _threads_running
    _threads_running -= 1
    if _threads_running == 0:
        _threads_idle.notify_all()


class _ThreadCall:
    """One plain-function handler, counted from the moment it is handed to the executor until it returns or is
    given up before a thread took it: an executor drops a cancelled call it has not started, so the call itself
    would never say that it ended."""

    def __init__(self) -> None:
        global _threads_running
        self._started = False
        self._given_up = False
        with _threads_lock:
            _threads_running += 1

    def run(self, fn: Callable[..., Any], *args: Any) -> Any:
        with _threads_lock:
            if self._given_up:
                return None
            self._started = True
        try:
            return fn(*args)
        finally:
            with _threads_idle:
                _thread_ended()

    def give_up(self) -> None:
        """Nobody waits for the handler any more: one that no thread took yet does not run."""
        with _threads_idle:
            if not self._started and not self._given_up:
                self._given_up = True
                _thread_ended()


async def threads_stopped(limit: float) -> bool:
    """Wait at most limit seconds until no plain-function handler runs in a thread; return whether none
    does. The wait happens in a thread of its own, since the executor's threads may all be taken."""
    if running_threads() == 0:
        return True
    loop = asyncio.get_running_loop()
    done: asyncio.Future[bool] = loop.create_future()

    def deliver(stopped: bool) -> None:
        if not done.done():
            done.set_result(stopped)

    def watch() -> None:
        with _threads_idle:
            stopped = _threads_idle.wait_for(lambda: _threads_running == 0, max(limit, 0.0))
        try:
            loop.call_soon_threadsafe(deliver, stopped)
        except RuntimeError:  # the loop is closed: nobody waits any more
            pass

    threading.Thread(target=watch, name="reins-handler-threads", daemon=True).start()
    return await done


async def call_handler(fn: Callable[..., Any], *args: Any) -> Any:
    """Call a handler: coroutine functions on the loop, plain functions in a thread."""
    if is_async(fn):
        result = fn(*args)
    else:
        call = _ThreadCall()
        try:
            result = await asyncio.to_thread(call.run, fn, *args)
        except BaseException:
            call.give_up()
            raise
    if inspect.isawaitable(result):
        result = await result
    return result


def controller_method(controller: Any) -> Callable[[DecideCall], Any]:
    method = getattr(controller, "decide", None)
    if callable(method):
        return method
    if callable(controller):
        return controller
    raise TypeError(f"{controller!r} is not a controller: it has no decide method and is not callable")


def model_method(model: Any) -> Callable[[ModelCall, Any], Any]:
    method = getattr(model, "call", None)
    if callable(method):
        return method
    if callable(model):
        return model
    raise TypeError(f"{model!r} is not a model provider: it has no call method and is not callable")


def policy_method(policy: Any) -> Callable[[PolicyQuery], Any]:
    method = getattr(policy, "decide", None)
    if callable(method):
        return method
    if callable(policy):
        return policy
    raise TypeError(f"{policy!r} is not a policy: it has no decide method and is not callable")


def context_builder_method(builder: Any) -> Callable[[ContextRequest], Any]:
    method = getattr(builder, "assemble", None)
    if callable(method):
        return method
    if callable(builder):
        return builder
    raise TypeError(f"{builder!r} is not a context builder: it has no assemble method and is not callable")


def observer_method(observer: Any) -> Callable[[ObserverBatch], Any]:
    method = getattr(observer, "observe", None)
    if callable(method):
        return method
    if callable(observer):
        return observer
    raise TypeError(f"{observer!r} is not an observer: it has no observe method and is not callable")


def declared(item: Any, attribute: str) -> list[str] | None:
    """The capabilities a controller or the chat features a model declares (an attribute, or a method returning
    them), or None when it declares none."""
    value = getattr(item, attribute, None)
    if callable(value):
        value = value()
    if value is None or isinstance(value, (str, bytes)):
        return None
    return list(dict.fromkeys(value))


def described(items: Mapping[str, Any]) -> list[dict[str, Any]]:
    out = []
    for name in sorted(items):
        item: dict[str, Any] = {"name": name}
        description = getattr(items[name], "description", None)
        if isinstance(description, str) and description:
            item["description"] = description
        out.append(item)
    return out


@dataclass
class Handlers:
    """What a connection serves."""

    controllers: dict[str, Any] = field(default_factory=dict)
    tools: dict[str, Any] = field(default_factory=dict)
    models: dict[str, Any] = field(default_factory=dict)
    policies: dict[str, Any] = field(default_factory=dict)
    #: Context builders served as ``context:<name>`` (section 7.9, revision 1.4).
    context_builders: dict[str, Any] = field(default_factory=dict)
    #: Observers served as ``observer:<name>`` (section 7.9, revision 1.4).
    observers: dict[str, Any] = field(default_factory=dict)
    #: Whether a worker (on a pipe or leased over HTTP) listed its policies: it serves them only once the
    #: runtime negotiated the worker capability ``policies`` (sections 7.2 and 11.6, revision 1.4). A host
    #: serves its policies whenever it has some.
    policies_listed: bool = False
    #: Whether a worker on a pipe negotiated the worker capability ``artifacts`` (section 7.10, revision 1.4): it
    #: may then send ``artifact`` and ``put_artifact``, and a line from the runtime without ``op`` and ``event``
    #: is a reply to one of them.
    artifacts_listed: bool = False
    #: Names served but not provided, per kind (:data:`KINDS`): left out of ``hello``, of the provide that
    #: follows it and of a remote worker's announcement until a ``provide`` names them (``deferred`` of
    #: :func:`reins.aio.connect`), or withdrawn by one.
    withheld: dict[str, set[str]] = field(default_factory=dict)

    @classmethod
    def build(
        cls,
        controllers: Mapping[str, Any] | None = None,
        tools: Any = None,
        models: Mapping[str, Any] | None = None,
        policies: Mapping[str, Any] | None = None,
        context_builders: Mapping[str, Any] | None = None,
        observers: Mapping[str, Any] | None = None,
    ) -> "Handlers":
        handlers = cls()
        for name, controller in (controllers or {}).items():
            controller_method(controller)
            handlers.controllers[name] = controller
        listed = list(tools.values()) if isinstance(tools, Mapping) else list(tools or [])
        for served_tool in listed:
            spec = getattr(served_tool, "spec", None)
            if spec is None or not callable(getattr(served_tool, "invoke", None)):
                raise TypeError(f"{served_tool!r} is not a tool: it needs a spec and an invoke method")
            if spec.name in handlers.tools:
                raise ValueError(f"the tool {spec.name!r} is listed twice")
            handlers.tools[spec.name] = served_tool
        for name, model in (models or {}).items():
            model_method(model)
            handlers.models[name] = model
        for name, policy in (policies or {}).items():
            policy_method(policy)
            handlers.policies[name] = policy
        for name, builder in (context_builders or {}).items():
            context_builder_method(builder)
            handlers.context_builders[name] = builder
        for name, observer in (observers or {}).items():
            observer_method(observer)
            handlers.observers[name] = observer
        return handlers

    def add(self, other: "Handlers") -> None:
        """Serve what ``other`` serves too; an item whose kind and name are served already is replaced."""
        for kind in KINDS:
            getattr(self, kind).update(getattr(other, kind))

    def withhold(self, selection: Mapping[str, Any] | None) -> None:
        """Leave the names of ``selection`` (per kind) out of what is provided."""
        for kind, names in _selection(selection).items():
            self.withheld.setdefault(kind, set()).update(names)

    def release(self, selection: Mapping[str, Any] | None) -> None:
        """Provide the names of ``selection`` (per kind) again."""
        for kind, names in _selection(selection).items():
            self.withheld.get(kind, set()).difference_update(names)

    def _shown(self, kind: str) -> list[str]:
        withheld = self.withheld.get(kind, set())
        return sorted(name for name in getattr(self, kind) if name not in withheld)

    def names(self) -> ProvidedNames:
        """What is provided, per kind, each list sorted (as ``ProvideResult`` reports it)."""
        return ProvidedNames(**{kind: self._shown(kind) for kind in KINDS})

    def provision(self) -> Provision:
        """What a host provides with ``provide`` after ``hello`` (revision 1.4), which ``hello`` cannot carry:
        each controller that declares its capabilities, with them (an empty list too); each model that declares
        chat features (``features``), with them; every context builder and observer. Each list is sorted by
        name; descriptions come from the items' ``description``."""

        def description(item: Any) -> str | None:
            text = getattr(item, "description", None)
            return text if isinstance(text, str) and text else None

        controllers = [
            ProvidedController(name, description(self.controllers[name]), capabilities)
            for name in self._shown("controllers")
            if (capabilities := declared(self.controllers[name], "capabilities")) is not None
        ]
        models = [
            ProvidedModel(name, description(self.models[name]), features)
            for name in self._shown("models")
            if (features := declared(self.models[name], "features"))
        ]
        return Provision(
            controllers=controllers or None,
            models=models or None,
            context_builders=[NamedItem(name, description(self.context_builders[name])) for name in self._shown("context_builders")] or None,
            observers=[NamedItem(name, description(self.observers[name])) for name in self._shown("observers")] or None,
        )

    def provision_for(self, selection: Mapping[str, Any]) -> Provision:
        """The items of the served names of ``selection`` (per kind, :data:`KINDS`) as ``hello`` and the provide
        that follows it would send them together: a controller with its declared capabilities, a tool with its
        spec, a model with its chat features, a policy, a context builder or an observer with its description.
        A name that is not served is ``not_found`` with ``data.kind`` and ``data.name``."""

        def description(item: Any) -> str | None:
            text = getattr(item, "description", None)
            return text if isinstance(text, str) and text else None

        chosen = _selection(selection)
        for kind, names in chosen.items():
            for name in names:
                if name not in getattr(self, kind):
                    raise Error(Code.NOT_FOUND, f"this connection serves no {kind} item {name!r}", data={"kind": kind, "name": name})
        out: dict[str, Any] = {}
        if chosen.get("controllers"):
            out["controllers"] = [
                ProvidedController(name, description(self.controllers[name]), declared(self.controllers[name], "capabilities"))
                for name in sorted(chosen["controllers"])
            ]
        if chosen.get("tools"):
            out["tools"] = [_spec_of(self.tools[name]) for name in sorted(chosen["tools"])]
        if chosen.get("models"):
            out["models"] = [
                ProvidedModel(name, description(self.models[name]), declared(self.models[name], "features") or None)
                for name in sorted(chosen["models"])
            ]
        for kind in ("policies", "context_builders", "observers"):
            if chosen.get(kind):
                items = getattr(self, kind)
                out[kind] = [NamedItem(name, description(items[name])) for name in sorted(chosen[kind])]
        return Provision(**out)

    def provides(self, policies: bool = True, extended: bool = False) -> dict[str, Any]:
        """What is provided, each list only when it is not empty; the policies only with ``policies``. With
        ``extended`` (the worker capability ``provide`` is negotiated, revision 1.4), each controller that declares
        its capabilities lists them, each model that declares chat features lists them, and the context builders
        and observers are listed."""
        out: dict[str, Any] = {}
        controllers = self._shown("controllers")
        if controllers:
            items = described({name: self.controllers[name] for name in controllers})
            if extended:
                for item in items:
                    capabilities = declared(self.controllers[item["name"]], "capabilities")
                    if capabilities is not None:
                        item["capabilities"] = capabilities
            out["controllers"] = items
        withheld_tools = self.withheld.get("tools", set())
        tools = [name for name in self.tools if name not in withheld_tools]
        if tools:
            out["tools"] = [_spec_of(self.tools[name]).to_json() for name in tools]
        models = self._shown("models")
        if models:
            items = described({name: self.models[name] for name in models})
            if extended:
                for item in items:
                    features = declared(self.models[item["name"]], "features")
                    if features:
                        item["features"] = features
            out["models"] = items
        policies_shown = self._shown("policies")
        if policies_shown and policies:
            out["policies"] = described({name: self.policies[name] for name in policies_shown})
        if extended:
            for kind in ("context_builders", "observers"):
                names = self._shown(kind)
                if names:
                    out[kind] = described({name: getattr(self, kind)[name] for name in names})
        return out

    def needs_provide(self) -> bool:
        """Whether something served needs the capability ``provide`` to be provided (revision 1.4)."""
        return not self.provision().empty()


def _spec_of(served_tool: Any) -> ToolSpec:
    return served_tool.spec


def names_of(provision: Any) -> dict[str, list[str]]:
    """The names per kind of a :class:`~reins.Provision` (or a mapping of the same shape): each item's
    ``name``, or the item itself when it is a string."""
    if provision is None:
        return {}
    out: dict[str, list[str]] = {}
    for kind in KINDS:
        items = provision.get(kind) if isinstance(provision, Mapping) else getattr(provision, kind, None)
        if not items:
            continue
        names = []
        for item in items:
            if isinstance(item, str):
                names.append(item)
            elif isinstance(item, Mapping):
                names.append(str(item.get("name")))
            else:
                names.append(str(getattr(item, "name")))
        out[kind] = names
    return out


def _selection(selection: Any) -> dict[str, list[str]]:
    """Names per kind from a mapping, a :class:`~reins.Withdrawal` or a :class:`~reins.ProvidedNames`."""
    if selection is None:
        return {}
    if not isinstance(selection, Mapping):
        selection = {kind: getattr(selection, kind, None) for kind in KINDS}
    out: dict[str, list[str]] = {}
    for kind, names in selection.items():
        if kind not in KINDS:
            raise ValueError(f"{kind!r} is not a kind of provided item ({', '.join(KINDS)})")
        if names is None:
            continue
        if isinstance(names, str):
            raise TypeError(f"the names of {kind} are a list, not a string")
        out[kind] = [str(name) for name in names]
    return out


@dataclass
class _Inbound:
    id: str
    #: The handler's task.
    task: asyncio.Task[Any] | None = None
    #: Whether the request is answered or cancelled: nothing more is sent for it.
    finished: bool = False
    cancelled: threading.Event = field(default_factory=threading.Event)
    #: The timer that answers ``deadline_exceeded`` at the request's deadline.
    timer: asyncio.TimerHandle | None = None


@dataclass
class _Call:
    op: str
    future: asyncio.Future[Any]
    subscription: Any = None
    abandoned: bool = False


# --- the connection ------------------------------------------------------------------------------------------


class Connection:
    """One protocol connection. ``role`` is ``host`` (this side sends host requests and serves decide and
    invoke) or ``worker`` (this side answers hello, decide and invoke)."""

    def __init__(
        self,
        transport: Transport,
        handlers: Handlers,
        *,
        role: str,
        peer: str,
        trace: Trace | None = None,
        log: Log | None = None,
        on_hello: Callable[[dict[str, Any]], dict[str, Any]] | None = None,
    ):
        self.transport = transport
        self.handlers = handlers
        self.role = role
        self.peer = peer
        self._trace = trace
        self._log = log
        self._on_hello = on_hello
        self._validator = _schema.default()
        self._loop = asyncio.get_running_loop()
        self._loop_thread = threading.get_ident()
        self._outbox: asyncio.Queue[bytes | None] = asyncio.Queue()
        self._calls: dict[str, _Call] = {}
        self._subs: dict[str, Any] = {}
        self._inbound: dict[str, _Inbound] = {}
        self._next = 0
        self._faulted = False
        self.error: Error | None = None
        self.closed = asyncio.Event()
        #: The tasks of served handlers that have not returned, those whose request was cancelled or answered
        #: at its deadline included (a coroutine may ignore its cancellation).
        self._handler_tasks: set[asyncio.Task[Any]] = set()
        #: Background requests of the connection itself (unsubscribes), kept so that they are not collected.
        self._background: set[asyncio.Task[Any]] = set()
        self.reader_done = asyncio.Event()
        self.writer_done = asyncio.Event()
        self.describe: Callable[[Error], Awaitable[Error]] | None = None
        #: Makes the artifacts of a request in flight (section 7.10): ``(msg_id, request, create)``. A remote
        #: worker's lease transport replaces it with the lease steps.
        self.call_artifacts: Callable[[str, dict[str, Any], bool], CallArtifacts | None] = self._connection_artifacts
        self._writer_task = self._loop.create_task(self._write_loop())
        self._reader_task = self._loop.create_task(self._read_loop())

    # -- logging --

    def log(self, text: str) -> None:
        if self._log is not None:
            try:
                self._log(text)
            except Exception:  # pragma: no cover - a broken logger must not break the connection
                pass

    # -- writing --

    def send_line(self, line: bytes) -> bool:
        """Queue a line; False when the connection is closed. Call it on the loop's thread."""
        if self._sealed:
            return False
        self._outbox.put_nowait(line)
        return True

    _sealed = False

    def send_threadsafe(self, line: bytes, entry: _Inbound | None = None) -> None:
        def push() -> None:
            if entry is None or not entry.finished:
                self.send_line(line)

        if threading.get_ident() == self._loop_thread:
            push()
        else:
            try:
                self._loop.call_soon_threadsafe(push)
            except RuntimeError:  # the loop is closed
                pass

    async def _write_loop(self) -> None:
        try:
            while True:
                line = await self._outbox.get()
                if line is None:
                    break
                if self._trace is not None:
                    self._trace("send", line.rstrip(b"\n"))
                await self.transport.write(line)
        except (OSError, RuntimeError, ConnectionError) as exc:
            cause: Error = ConnectionClosed(f"writing to {self.peer} failed: {exc}")
            if self.describe is not None:
                cause = await self.describe(cause)
            self.fail(cause)
        finally:
            self._sealed = True
            try:
                await self.transport.close()
            finally:
                self.writer_done.set()

    # -- reading --

    async def _read_loop(self) -> None:
        splitter = LineSplitter()
        cause: Error
        try:
            while True:
                chunk = await self.transport.read()
                if not chunk:
                    break
                for item in splitter.feed(chunk):
                    self._line(item)
            for item in splitter.finish():
                self._line(item)
            cause = ConnectionClosed(f"{self.peer} closed its output")
        except asyncio.CancelledError:
            cause = ConnectionClosed(f"the connection to {self.peer} was closed")
        except (OSError, ValueError) as exc:
            cause = ConnectionClosed(f"reading from {self.peer} failed: {exc}")
        self.reader_done.set()
        if self.describe is not None:
            cause = await self.describe(cause)
        self.fail(cause)

    def _line(self, item: Any) -> None:
        if self._faulted:
            return
        if item is TOO_LONG:
            self._fault(Error(Code.INVALID_MESSAGE, f"{self.peer} sent a line longer than 16 MiB"))
            return
        line: bytes = item
        if self._trace is not None:
            self._trace("recv", line)
        if _json.blank(line):
            return
        try:
            self._handle(line)
        except Exception as exc:  # pragma: no cover - a bug here must not stop the reader silently
            self.log(f"reins: handling a line failed: {describe_repr(exc)}\n{traceback.format_exc()}")

    def _fault(self, error: Error) -> None:
        if self.role == "worker":
            # Section 13: describe on standard error and continue.
            self.log(f"reins: {error.message}")
            return
        self.log(f"reins: connection fault: {error}")
        self._faulted = True
        self.fail(error)

    def _handle(self, line: bytes) -> None:
        try:
            message = _json.parse_line(line)
        except _json.Malformed as exc:
            self._fault(Error(Code.INVALID_MESSAGE, f"{self.peer} sent a malformed line: {exc}"))
            return
        op = message.get("op", MISSING)
        has_op = op is not MISSING
        msg_id = message.get("id")
        id_ok = isinstance(msg_id, str)
        if has_op and op in ("event", "end") and self.role == "host":
            self._notification(message, op, len(line))
            return
        if has_op and op == "cancel":
            if not id_ok:
                self._fault(Error(Code.INVALID_MESSAGE, f"{self.peer} sent a cancel notification without a string id"))
                return
            if not version_ok(message.get("v")):
                self.log(f"reins: discarded a cancel notification with v {message.get('v')!r}")
                return
            self.cancel_inbound(msg_id)
            return
        # A worker that negotiated artifacts sends requests of its own: a line without op and event is a reply
        # to one of them (section 7.10). Without the capability every line from the runtime is a request.
        replies = self.role == "host" or self.handlers.artifacts_listed
        if not replies or has_op or "event" in message:
            if not id_ok:
                self._fault(Error(Code.INVALID_MESSAGE, f"{self.peer} sent a request without a string id"))
                return
            self._request(message, msg_id, op if has_op else MISSING)
            return
        if not id_ok:
            self._fault(Error(Code.INVALID_MESSAGE, f"{self.peer} sent a reply without a string id"))
            return
        self._reply(message, msg_id)

    # -- inbound requests --

    def send_error(self, msg_id: str, error: Error) -> None:
        try:
            line = encode_line({"v": PROTOCOL_VERSION, "id": msg_id, "error": error.to_json()})
        except (Error, TypeError, ValueError) as exc:
            self.log(f"reins: the error reply to {msg_id} cannot be encoded: {exc}")
            line = encode_line(
                {"v": PROTOCOL_VERSION, "id": msg_id, "error": {"code": error.code, "message": "the error cannot be encoded"}}
            )
        self.send_line(line)

    def serve_request(self, message: dict[str, Any], msg_id: str) -> None:
        """Handle a request that did not arrive on this connection's transport, a leased one (section 11.6),
        under ``msg_id``: its replies and deltas carry ``msg_id`` and :meth:`cancel_inbound` takes it, while the
        handlers see the request's own ``id``. Call IDs are unique within a run only, so a remote worker
        passes the lease ID, which is unique."""
        self._request(message, msg_id, message.get("op", MISSING))

    def _request(self, message: dict[str, Any], msg_id: str, op: Any) -> None:
        if not version_ok(message.get("v", MISSING)):
            self.send_error(msg_id, version_error(message.get("v", MISSING)))
            return
        if op is MISSING:
            if "event" not in message:
                self.send_error(msg_id, invalid("a request without op", "/op"))
                return
            op = "decide"
        known = ("hello", "decide", "invoke") if self.role == "worker" else ("decide", "invoke")
        if op not in known:
            self.send_error(
                msg_id,
                Error(
                    Code.UNSUPPORTED_OP,
                    f"a {self.role} does not answer the op {_json.dumps_text(op)}",
                    data={"op": op},
                ),
            )
            return
        definition = {
            "hello": ("adapter.schema.json", "WorkerHelloRequest"),
            "decide": ("controller.schema.json", "DecideRequest"),
            "invoke": ("adapter.schema.json", "InvokeRequest"),
        }[op]
        issues = self._validator.issues(_schema.definition(*definition), message)
        if issues:
            first = issues[0]
            self.send_error(msg_id, invalid(f"{first.path or 'the message'}: {first.reason}", first.path))
            return
        surrogate = _json.unpaired_surrogate(message)
        if surrogate is not None:
            self.send_error(
                msg_id, invalid("a string holds an unpaired surrogate escape, which is not Unicode text", surrogate)
            )
            return
        if op == "hello":
            assert self._on_hello is not None
            try:
                result = self._on_hello(message)
            except Error as exc:
                self.send_error(msg_id, exc)
                return
            self.send_line(encode_line({"v": PROTOCOL_VERSION, "id": msg_id, "result": result}))
        elif op == "decide":
            self._decide(message, msg_id)
        else:
            self._invoke(message, msg_id)

    def _decide(self, message: dict[str, Any], msg_id: str) -> None:
        name = message.get("controller")
        controllers = self.handlers.controllers
        controller = None
        if isinstance(name, str):
            controller = controllers.get(name)
        elif len(controllers) == 1:
            controller = next(iter(controllers.values()))
        if controller is None:
            what = f"no controller {name!r}" if isinstance(name, str) else "no controller" if not controllers else "several controllers; the request names none"
            self.send_error(
                msg_id,
                Error(Code.NOT_FOUND, f"this {self.role} serves {what}", data={"controller": name if isinstance(name, str) else ""}),
            )
            return
        call = DecideCall.from_json(message)
        call.artifacts = self.call_artifacts(msg_id, message, False)
        method = controller_method(controller)

        async def run(entry: _Inbound) -> dict[str, Any]:
            call.cancelled = entry.cancelled
            decision = await call_handler(method, call)
            if not isinstance(decision, Decision):
                raise Error(Code.INTERNAL, f"the controller returned {type(decision).__name__}, not a Decision")
            state = decision.state if decision.state is not None else {}
            state = _json.to_tree(dict(state) if isinstance(state, Mapping) else state)
            if not isinstance(state, dict):
                raise Error(Code.INTERNAL, "the controller state must be a JSON object")
            reply: dict[str, Any] = {
                "v": PROTOCOL_VERSION,
                "id": msg_id,
                "state": state,
                "action": decision.action.to_json(),
            }
            if decision.emit:
                reply["emit"] = [item.to_json() if isinstance(item, EmitItem) else item for item in decision.emit]
            return self._checked(reply, ("controller.schema.json", "DecideReply"), Code.INTERNAL, "the decision")

        # With capability deadline the request carries deadline_ms: the handler's task is cancelled at the
        # deadline and the request answered deadline_exceeded, as for a tool (section 6.1).
        self._serve(msg_id, call.deadline, Code.INTERNAL, "the controller", run)

    def _checked(self, reply: dict[str, Any], definition: tuple[str, str], code: str, what: str) -> dict[str, Any]:
        """The reply when it validates, so that a handler's mistake (an action with a member of the wrong type,
        evidence that is not evidence) is one error reply with its path instead of a line the runtime rejects."""
        issues = self._validator.issues(_schema.definition(*definition), reply)
        if not issues:
            return reply
        issue = issues[0]
        raise Error(code, f"{what} is not valid: {issue.path or 'the reply'}: {issue.reason}", data={"path": issue.path})

    def _invoke(self, message: dict[str, Any], msg_id: str) -> None:
        capability: str = message["capability"]
        kind, _, name = capability.partition(":")
        deadline = time.monotonic() + message["deadline_ms"] / 1000.0
        args = message.get("args") or {}
        handles = message.get("handles") or {}
        workspace = WorkspaceHandle.from_json(handles["workspace"]) if isinstance(handles.get("workspace"), dict) else None

        def unsupported() -> None:
            self.send_error(
                msg_id,
                Error(
                    Code.UNSUPPORTED_CAPABILITY,
                    f"this {self.role} does not provide {capability}",
                    data={"capability": capability},
                ),
            )

        if kind == "tool":
            served_tool = self.handlers.tools.get(name)
            if served_tool is None:
                unsupported()
                return
            call = ToolCall(
                id=message["id"], run=message["run"], tool=name, args=args, deadline=deadline,
                effect=message.get("effect"), workspace=workspace, options=message.get("options"),
            )
            call.artifacts = self.call_artifacts(msg_id, message, True)

            async def run_tool(entry: _Inbound) -> dict[str, Any]:
                call.cancelled = entry.cancelled
                result = await call_handler(served_tool.invoke, call, self._progress(entry))
                if not isinstance(result, ToolResult):
                    result = ToolResult(value=result)
                reply: dict[str, Any] = {"v": PROTOCOL_VERSION, "id": msg_id, "value": _encode_value(result.value, Code.TOOL_FAILED, "the value of the tool")}
                if result.evidence:
                    reply["evidence"] = [
                        (item if isinstance(item, Evidence) else Evidence.from_json(item)).to_json() for item in result.evidence
                    ]
                return self._checked(reply, ("adapter.schema.json", "InvokeReply"), Code.TOOL_FAILED, "the result of the tool")

            self._serve(msg_id, deadline, Code.TOOL_FAILED, f"the tool {name}", run_tool)
        elif kind == "model":
            model = self.handlers.models.get(name)
            if model is None:
                unsupported()
                return
            options = message.get("options") or {}
            model_call = ModelCall(
                id=message["id"], run=message["run"], provider=name, args=args, deadline=deadline,
                effect=message.get("effect"), role=options.get("role"), model=options.get("model"),
                options=options.get("options"),
            )
            method = model_method(model)

            async def run_model(entry: _Inbound) -> dict[str, Any]:
                model_call.cancelled = entry.cancelled
                output = await call_handler(method, model_call, self._progress(entry))
                return {"v": PROTOCOL_VERSION, "id": msg_id, "value": _encode_value(output, Code.MODEL_FAILED, "the output of the model")}

            self._serve(msg_id, deadline, Code.MODEL_FAILED, f"the model {name}", run_model)
        elif kind == "policy":
            policy = self.handlers.policies.get(name)
            if policy is None or (self.role == "worker" and not self.handlers.policies_listed):
                # A worker that did not list its policies does not provide them (section 13).
                unsupported()
                return
            try:
                query = PolicyQuery.from_json(args)
            except (TypeError, KeyError) as exc:
                self.send_error(msg_id, invalid(f"the policy query cannot be read: {exc}", "/args"))
                return
            query.run = message["run"]
            query.deadline = deadline
            method = policy_method(policy)

            async def run_policy(entry: _Inbound) -> dict[str, Any]:
                query.cancelled = entry.cancelled
                decision = await call_handler(method, query)
                if isinstance(decision, str):
                    decision = PolicyDecision(decision)
                if not isinstance(decision, PolicyDecision):
                    raise Error(Code.INTERNAL, f"the policy returned {type(decision).__name__}, not a PolicyDecision")
                return {"v": PROTOCOL_VERSION, "id": msg_id, "value": decision.to_json()}

            self._serve(msg_id, deadline, Code.INTERNAL, f"the policy {name}", run_policy)
        elif kind == "context":
            builder = self.handlers.context_builders.get(name)
            if builder is None:
                unsupported()
                return
            issues = self._validator.issues(_schema.definition("adapter.schema.json", "ContextArgs"), args)
            if issues:
                issue = issues[0]
                self.send_error(msg_id, invalid(f"the context args: {issue.path or 'the args'}: {issue.reason}", "/args" + issue.path))
                return
            request = ContextRequest.from_invoke(message, name, deadline)
            assemble = context_builder_method(builder)

            async def run_context(entry: _Inbound) -> dict[str, Any]:
                request.cancelled = entry.cancelled
                assembled = await call_handler(assemble, request)
                if isinstance(assembled, Mapping) and not isinstance(assembled, ContextValue):
                    assembled = ContextValue.from_json(dict(assembled))
                if not isinstance(assembled, ContextValue):
                    raise Error(Code.INTERNAL, f"the context builder returned {type(assembled).__name__}, not a ContextValue")
                value = _encode_value(assembled, Code.INTERNAL, "the value of the context builder")
                issues = self._validator.issues(_schema.definition("adapter.schema.json", "ContextValue"), value)
                if issues:
                    issue = issues[0]
                    raise Error(
                        Code.INTERNAL,
                        f"the value of the context builder is not valid: {issue.path or 'the value'}: {issue.reason}",
                        data={"path": "/value" + issue.path},
                    )
                return {"v": PROTOCOL_VERSION, "id": msg_id, "value": value}

            self._serve(msg_id, deadline, Code.INTERNAL, f"the context builder {name}", run_context)
        elif kind == "observer":
            observer = self.handlers.observers.get(name)
            if observer is None:
                unsupported()
                return
            issues = self._validator.issues(_schema.definition("adapter.schema.json", "ObserverArgs"), args)
            if issues:
                issue = issues[0]
                self.send_error(msg_id, invalid(f"the observer args: {issue.path or 'the args'}: {issue.reason}", "/args" + issue.path))
                return
            batch = ObserverBatch.from_invoke(message, name, deadline)
            observe = observer_method(observer)

            async def run_observer(entry: _Inbound) -> dict[str, Any]:
                batch.cancelled = entry.cancelled
                await call_handler(observe, batch)
                return {"v": PROTOCOL_VERSION, "id": msg_id, "value": {}}

            self._serve(msg_id, deadline, Code.INTERNAL, f"the observer {name}", run_observer)
        else:
            unsupported()

    def _progress(self, entry: _Inbound) -> Callable[[Any], None]:
        def progress(delta: Any) -> None:
            if entry.finished:
                return
            try:
                line = encode_line({"v": PROTOCOL_VERSION, "id": entry.id, "delta": delta})
            except (Error, TypeError, ValueError, RecursionError) as exc:
                self.log(f"reins: a delta of {entry.id} cannot be sent: {exc}")
                return
            self.send_threadsafe(line, entry)

        return progress

    def _serve(
        self,
        msg_id: str,
        deadline: float | None,
        fallback: str,
        what: str,
        run: Callable[[_Inbound], Awaitable[dict[str, Any]]],
    ) -> None:
        """Run a handler in a task of its own. The request is answered once: with the handler's reply, or
        with ``deadline_exceeded`` at the deadline whether or not the handler stops (a coroutine may ignore
        its cancellation, a thread cannot be stopped), or not at all when it is cancelled."""
        if self.error is not None:
            return
        if msg_id in self._inbound:
            self.log(f"reins: ignored a second request with the id {msg_id!r} while the first is in flight")
            return
        entry = _Inbound(msg_id)
        self._inbound[msg_id] = entry

        async def guarded() -> dict[str, Any]:
            try:
                return await run(entry)
            except SystemExit as exc:
                # It would end the event loop, and with it every other call, without a reply to this one.
                raise RuntimeError(f"{what} called sys.exit({exc.code!r})") from exc

        task = self._loop.create_task(guarded())
        entry.task = task
        self._handler_tasks.add(task)
        task.add_done_callback(functools.partial(self._handler_done, entry, what, fallback))
        if deadline is not None:
            entry.timer = self._loop.call_later(max(0.0, deadline - time.monotonic()), self._expire, entry, what)

    def _expire(self, entry: _Inbound, what: str) -> None:
        entry.timer = None
        if entry.finished:
            return
        entry.cancelled.set()
        if entry.task is not None:
            entry.task.cancel()
        self._respond(entry, what, None, Error(Code.DEADLINE_EXCEEDED, f"the deadline of {what} passed"), Code.INTERNAL)

    def _handler_done(self, entry: _Inbound, what: str, fallback: str, task: asyncio.Task[Any]) -> None:
        try:
            self._handler_outcome(entry, what, fallback, task)
        except Exception as exc:  # noqa: BLE001 - the request is answered whatever went wrong
            # _respond guards every step it knows can fail; this keeps anything else from leaving the
            # request without a reply.
            self.log(f"reins: answering the request {entry.id!r} of {what} failed: {describe_repr(exc)}\n{traceback.format_exc()}")
            if not entry.finished:
                self._respond(entry, what, None, Error(fallback, f"{what} failed and its reply cannot be sent"), fallback)

    def _handler_outcome(self, entry: _Inbound, what: str, fallback: str, task: asyncio.Task[Any]) -> None:
        self._handler_tasks.discard(task)
        if entry.timer is not None:
            entry.timer.cancel()
            entry.timer = None
        exc: BaseException | None = None if task.cancelled() else task.exception()
        if entry.finished:
            # Cancelled, answered at its deadline, or the connection ended: the outcome is dropped.
            if exc is not None and not isinstance(exc, Error):
                self.log(f"reins: {what} raised {describe_repr(exc)} after its request was over")
            return
        reply: dict[str, Any] | None = None
        failure: Error | None = None
        if task.cancelled():
            if self.error is not None:
                return
            failure = Error(Code.CANCELLED, f"{what} was cancelled")
        elif exc is None:
            reply = task.result()
        elif isinstance(exc, Error):
            failure = error_for(exc, fallback)
        else:
            trace = "".join(traceback.format_exception(type(exc), exc, exc.__traceback__))
            self.log(f"reins: {what} raised {describe_repr(exc)}\n{trace}")
            failure = error_for(exc, fallback)
        self._respond(entry, what, reply, failure, fallback)

    def _respond(self, entry: _Inbound, what: str, reply: dict[str, Any] | None, failure: Error | None, fallback: str) -> None:
        line: bytes | None = None
        if failure is None and reply is not None:
            try:
                line = encode_line(reply)
            except Error as exc:
                failure = Error(fallback, f"the reply of {what} cannot be sent: {exc.message}")
            except (TypeError, ValueError, RecursionError) as exc:
                failure = Error(fallback, f"the reply of {what} cannot be sent: {exc}")
        if line is None:
            assert failure is not None
            try:
                line = encode_line({"v": PROTOCOL_VERSION, "id": entry.id, "error": failure.to_json()})
            except (Error, TypeError, ValueError, RecursionError) as exc:
                plain = Error(failure.code, f"{failure.message} (its data cannot be encoded: {exc})", retryable=failure.retryable)
                try:
                    line = encode_line({"v": PROTOCOL_VERSION, "id": entry.id, "error": plain.to_json()})
                except (Error, TypeError, ValueError, RecursionError):
                    line = encode_line(
                        {"v": PROTOCOL_VERSION, "id": entry.id, "error": {"code": fallback, "message": f"{what} failed and its error cannot be encoded"}}
                    )
        if entry.finished:
            return
        entry.finished = True
        if self._inbound.get(entry.id) is entry:
            del self._inbound[entry.id]
        self.send_line(line)

    def cancel_inbound(self, msg_id: str) -> None:
        entry = self._inbound.pop(msg_id, None)
        if entry is None:
            return
        entry.finished = True
        entry.cancelled.set()
        if entry.timer is not None:
            entry.timer.cancel()
            entry.timer = None
        if entry.task is not None:
            entry.task.cancel()

    # -- outbound requests (host) --

    def next_id(self) -> str:
        self._next += 1
        return f"{'w' if self.role == 'worker' else 'h'}{self._next}"

    def _connection_artifacts(self, msg_id: str, message: dict[str, Any], create: bool) -> CallArtifacts:
        """The artifacts of a request that arrived on this connection: host operations on the host connection,
        worker requests on a worker's (section 7.10)."""
        run = message.get("run", "") if isinstance(message.get("run"), str) else ""
        host = self.role == "host"

        def check() -> None:
            if not host and not self.handlers.artifacts_listed:
                raise Error(
                    Code.UNSUPPORTED_CAPABILITY,
                    "the worker capability artifacts was not negotiated with the runtime",
                    data={"capability": "artifacts"},
                )

        async def put(params: dict[str, Any]) -> Any:
            check()
            return await self.request("put_artifact", {"invoke": msg_id, **params})

        async def read(ref: str, of_run: str | None, offset: int | None, limit: int | None) -> Any:
            check()
            params: dict[str, Any] = {"run": of_run or run, "ref": ref} if host else {"invoke": msg_id, "ref": ref}
            if not host and of_run is not None:
                params["run"] = of_run
            if offset is not None:
                params["offset"] = offset
            if limit is not None:
                params["limit"] = limit
            return await self.request("artifact", params)

        return CallArtifacts(msg_id, run, create=create, put=put, read=read, loop=self._loop)

    async def request(self, op: str, params: Any, subscription: Any = None) -> Any:
        if self.error is not None:
            raise self.error
        msg_id = self.next_id()
        line = encode_line({"v": PROTOCOL_VERSION, "id": msg_id, "op": op, "params": params})
        future: asyncio.Future[Any] = self._loop.create_future()
        call = _Call(op, future, subscription)
        self._calls[msg_id] = call
        self.send_line(line)
        try:
            return await future
        except asyncio.CancelledError:
            call.abandoned = True
            raise

    def _reply(self, message: dict[str, Any], msg_id: str) -> None:
        call = self._calls.pop(msg_id, None)
        if call is None:
            self.log(f"reins: discarded a reply whose id {msg_id!r} matches no request in flight")
            return
        result, error = self._check_reply(message, call.op)
        if call.abandoned or call.future.done():
            if call.subscription is not None and error is None and isinstance(result, dict):
                self._unsubscribe_abandoned(result.get("sub"))
            return
        if call.subscription is not None and error is None:
            sub_id = result.get("sub") if isinstance(result, dict) else None
            call.subscription._start(sub_id)
            if self.error is None:
                self._subs[sub_id] = call.subscription
            else:
                call.subscription._finish(self.error, False)
        if error is not None:
            call.future.set_exception(error)
        else:
            call.future.set_result(result)

    def _check_reply(self, message: dict[str, Any], op: str) -> tuple[Any, Error | None]:
        if not version_ok(message.get("v", MISSING)):
            return None, version_error(message.get("v", MISSING))
        if "error" in message:
            issues = self._validator.issues(_schema.definition("common.schema.json", "ErrorReply"), message)
            if issues:
                first = issues[0]
                return None, invalid(f"the error reply to {op} does not validate: {first.path or 'the message'}: {first.reason}", first.path)
            return None, Error.from_json(message["error"])
        if self.role == "worker":
            definition = _schema.definition("adapter.schema.json", _WORKER_REPLY_DEFINITIONS[op])
        else:
            definition = _schema.definition("host.schema.json", _REPLY_DEFINITIONS[op])
        issues = self._validator.issues(definition, message)
        if issues:
            first = issues[0]
            return None, invalid(f"the reply to {op} does not validate: {first.path or 'the message'}: {first.reason}", first.path)
        surrogate = _json.unpaired_surrogate(message)
        if surrogate is not None:
            return None, invalid(f"the reply to {op} holds an unpaired surrogate escape", surrogate)
        return message["result"], None

    def _unsubscribe_abandoned(self, sub_id: Any) -> None:
        if not isinstance(sub_id, str) or self.error is not None:
            return
        msg_id = self.next_id()
        future: asyncio.Future[Any] = self._loop.create_future()
        self._calls[msg_id] = _Call("unsubscribe", future, abandoned=True)
        self.send_line(encode_line({"v": PROTOCOL_VERSION, "id": msg_id, "op": "unsubscribe", "params": {"sub": sub_id}}))

    def _notification(self, message: dict[str, Any], op: str, size: int) -> None:
        sub_id = message.get("sub")
        subscription = self._subs.get(sub_id) if isinstance(sub_id, str) else None
        if subscription is None:
            return
        definition = "EventNotification" if op == "event" else "EndNotification"
        problem: Error | None = None
        if not version_ok(message.get("v", MISSING)):
            problem = version_error(message.get("v", MISSING))
        else:
            issues = self._validator.issues(_schema.definition("host.schema.json", definition), message)
            if issues:
                first = issues[0]
                problem = invalid(
                    f"an {op} notification of subscription {sub_id} does not validate: {first.path or 'the message'}: {first.reason}",
                    first.path,
                )
        if problem is not None:
            self.log(f"reins: {problem}")
            self.drop_subscription(sub_id, subscription)
            subscription._finish(problem, False)
            self.unsubscribe_quietly(sub_id)
            return
        if op == "end":
            self.drop_subscription(sub_id, subscription)
            subscription._finish(None, True)
            return
        from .events import Event

        subscription._push(Event.from_json(message["event"]), size)

    def unsubscribe_quietly(self, sub_id: str) -> None:
        """Unsubscribe in the background; the outcome does not matter (the subscription may be over)."""
        if self.error is not None:
            return

        async def unsubscribe() -> None:
            try:
                await asyncio.wait_for(self.request("unsubscribe", {"sub": sub_id}), 5)
            except (Error, asyncio.TimeoutError, TimeoutError):
                pass

        task = self._loop.create_task(unsubscribe())
        self._background.add(task)
        task.add_done_callback(self._background.discard)

    def drop_subscription(self, sub_id: str, subscription: Any) -> None:
        if self._subs.get(sub_id) is subscription:
            del self._subs[sub_id]

    # -- the end --

    def fail(self, cause: Error) -> None:
        """End the connection with cause: pending calls fail with it, subscriptions end, served handlers are
        cancelled and the output is closed once every queued line is written."""
        if self.error is not None:
            return
        if not isinstance(cause, ConnectionClosed):
            closed = ConnectionClosed(cause.message)
            closed.code = cause.code
            closed.data = cause.data
            cause = closed
        self.error = cause
        self.closed.set()
        calls, self._calls = self._calls, {}
        for call in calls.values():
            if not call.future.done():
                call.future.set_exception(cause)
                # Retrieved or not, the exception must not be reported as unhandled.
                call.future.exception()
        subs, self._subs = self._subs, {}
        for subscription in subs.values():
            subscription._finish(cause, False)
        inbound, self._inbound = self._inbound, {}
        for entry in inbound.values():
            entry.finished = True
            entry.cancelled.set()
            if entry.timer is not None:
                entry.timer.cancel()
                entry.timer = None
            if entry.task is not None:
                entry.task.cancel()
        if not self._sealed:
            self._sealed = True
            self._outbox.put_nowait(None)

    async def wait_handlers(self, limit: float) -> bool:
        """Wait at most limit seconds for the tasks of served handlers, those cancelled by :meth:`fail` or
        answered at their deadline included; return whether every one has returned."""
        tasks = [task for task in self._handler_tasks if not task.done()]
        if not tasks:
            return True
        _, pending = await asyncio.wait(tasks, timeout=max(limit, 0.1))
        return not pending

    async def aclose_io(self, limit: float) -> None:
        """Wait for the writer to flush and the reader to end; stop them after limit seconds."""
        try:
            await asyncio.wait_for(self.writer_done.wait(), max(limit, 0.1))
        except (asyncio.TimeoutError, TimeoutError):
            self._writer_task.cancel()
        try:
            await asyncio.wait_for(self.reader_done.wait(), max(limit, 0.1))
        except (asyncio.TimeoutError, TimeoutError):
            self._reader_task.cancel()


def _encode_value(value: Any, fallback: str, what: str) -> Any:
    try:
        return _json.to_tree(value)
    except (TypeError, ValueError) as exc:
        raise Error(fallback, f"{what} cannot be encoded: {exc}") from None
