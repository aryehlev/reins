"""The asyncio API: start ``reins-runtime``, drive runs, serve extensions.

::

    client = await reins.aio.connect()
    snapshot = await client.start(reins.Task(goal="Fix the failing test", workspace=reins.disposable(path)), config)
    async with await client.subscribe(snapshot.run) as events:
        async for event in events:
            ...
    result = await client.wait(snapshot.run)
    await client.close()

Cancelling the task that awaits a call, or a timeout around it, abandons the wait: the request stays
answered on the wire and its reply is discarded. Only :meth:`Client.cancel` cancels a run.
"""

from __future__ import annotations

import asyncio
import collections
import hashlib
import os
import re
import shutil
import sys
import time
from typing import Any, AsyncIterator, Callable, Iterable, Mapping, Sequence

from . import _http, _peer, _schema, vdiff
from .config import RunConfig
from .errors import Code, ConnectionClosed, Error
from .events import Event, EventsPage
from .extensions import ProvidedNames, Provision, Withdrawal, provide_params
from .types import (
    ALL_CAPABILITIES,
    BASE_CAPABILITIES,
    HOST_CAPABILITIES,
    Capability,
    ArtifactChunk,
    ArtifactRef,
    DiffRef,
    HelloResult,
    PeerInfo,
    ResolveResult,
    Response,
    RunResult,
    RunSnapshot,
    SignalReceipt,
    Status,
    Task,
)

__all__ = [
    "RUNTIME_ENV",
    "VERSION",
    "PROTOCOL_VERSION",
    "MAX_QUEUED_EPHEMERAL",
    "MAX_QUEUED_EVENTS",
    "MAX_QUEUED_BYTES",
    "find_runtime",
    "runtime_args",
    "connect",
    "connect_http",
    "attach",
    "Client",
    "Subscription",
    "negotiate",
    "served_capabilities",
]

#: The environment variable that names the runtime binary.
RUNTIME_ENV = "REINS_RUNTIME"
#: The version of this package, sent in hello.
VERSION = "0.1.0"
PROTOCOL_VERSION = _peer.PROTOCOL_VERSION
#: A subscription drops ephemeral events while this many events wait to be read, or when they would exceed
#: :data:`MAX_QUEUED_BYTES` of ephemeral events that wait to be read.
MAX_QUEUED_EPHEMERAL = 1024
#: A subscription holds at most this many durable events that wait to be read, and at most
#: :data:`MAX_QUEUED_BYTES` of them (as they arrived on the wire, at least one event). Beyond either it
#: unsubscribes and drops what arrives; once the reader has read what it holds it subscribes again after the
#: last event it holds, and the runtime sends the dropped events again. A slow reader thus loses no durable
#: event, and its subscription never holds more than these bounds.
MAX_QUEUED_EVENTS = 4096
MAX_QUEUED_BYTES = 32 << 20

_LONG_POLL = 60.0
_MARGIN = 0.05
#: A long poll shorter than this is not worth a request near a deadline.
_SHORTEST_WAIT = 0.01


def find_runtime(path: str | os.PathLike[str] | None = None) -> str:
    """The runtime binary: path, else ``$REINS_RUNTIME``, else ``reins-runtime`` on PATH."""
    text = os.fspath(path) if path is not None else ""
    if not text:
        text = os.environ.get(RUNTIME_ENV, "")
    if not text:
        found = shutil.which("reins-runtime")
        if found is None:
            raise FileNotFoundError(
                f"no runtime: the runtime argument and {RUNTIME_ENV} are empty and reins-runtime is not in PATH"
            )
        return found
    if os.sep in text or (os.altsep and os.altsep in text):
        if sys.platform == "win32" and not os.path.exists(text) and os.path.isfile(text + ".exe"):
            text += ".exe"
        if not os.path.exists(text):
            raise FileNotFoundError(f"the runtime {text} does not exist")
        if os.path.isdir(text):
            raise IsADirectoryError(f"the runtime {text} is a directory")
        return text
    found = shutil.which(text)
    if found is None:
        raise FileNotFoundError(f"the runtime {text} is not in PATH")
    return found


def runtime_args(
    *,
    settings: str | os.PathLike[str] | None = None,
    store: str | None = None,
    state_dir: str | os.PathLike[str] | None = None,
    recover: bool = False,
    lease_ms: int | None = None,
    allow_endpoints: Iterable[str] = (),
    allow_endpoint_keys: Mapping[str, str | Iterable[str]] | Iterable[tuple[str, str]] = (),
    allow_key_env: Iterable[str] = (),
    allow_env_from: Iterable[str] = (),
    isolation_claims: str | None = None,
    log: bool = False,
) -> list[str]:
    """The command-line arguments of ``reins-runtime`` for its process settings (docs/reference/runtime.md).

    ``store`` is ``memory`` or ``sqlite:PATH``. The allowlists are the runtime's own: ``allow_endpoints``
    (``--allow-endpoint URL``: an endpoint that receives no credential), ``allow_endpoint_keys``
    (``--allow-endpoint-key NAME=URL``: an endpoint and a credential variable that may be sent to it, given
    as pairs ``(NAME, URL)`` or a mapping ``{NAME: URL}``), ``allow_key_env`` (``--allow-key-env NAME``) and
    ``allow_env_from`` (``--allow-env-from NAME``: a variable that a worker's ``{"from": NAME}`` may copy).
    ``isolation_claims`` (``--isolation-claims accept|refuse``, revision 1.4) says whether the runtime takes
    the isolation level a host- or remote-served tool declares as the peer's claim (``accept``, the runtime's
    default) or disables such a tool with ``isolation_unavailable`` and ``data.reason`` ``not_contained``
    (``refuse``), protocol sections 5.2 and 10.12. The binding passes them through and never works around the
    runtime's refusals.
    """
    args: list[str] = []
    if settings is not None:
        args += ["--settings", os.fspath(settings)]
    if store is not None:
        args += ["--store", store]
    if state_dir is not None:
        args += ["--state-dir", os.fspath(state_dir)]
    if recover:
        args.append("--recover")
    if lease_ms is not None:
        args += ["--lease-ms", str(int(lease_ms))]
    for url in allow_endpoints:
        args += ["--allow-endpoint", url]
    pairs: Iterable[tuple[str, Any]]
    if isinstance(allow_endpoint_keys, Mapping):
        pairs = allow_endpoint_keys.items()
    else:
        pairs = allow_endpoint_keys
    for name, urls in pairs:
        for url in [urls] if isinstance(urls, str) else urls:
            args += ["--allow-endpoint-key", f"{name}={url}"]
    for name in allow_key_env:
        args += ["--allow-key-env", name]
    for name in allow_env_from:
        args += ["--allow-env-from", name]
    if isolation_claims is not None:
        args += ["--isolation-claims", isolation_claims]
    if log:
        args.append("--log")
    return args


def served_capabilities(controllers: Mapping[str, Any] | None) -> list[str]:
    """The capabilities a connection offers by default: all of version 1, narrowed by every served
    controller that declares the ones it handles (attribute ``capabilities``), as a script controller
    does."""
    offered = list(ALL_CAPABILITIES)
    for controller in (controllers or {}).values():
        declared = getattr(controller, "capabilities", None)
        if declared is None or callable(declared):
            declared = declared() if callable(declared) else None
        if declared is None:
            continue
        handled = set(declared)
        offered = [name for name in offered if name in handled]
    return offered


def negotiate(offered: Sequence[str], answered: Sequence[str]) -> list[str]:
    """The negotiated capabilities: the base ones and those both sides named, without the host capabilities,
    which never govern a run (section 3.3)."""
    chosen = set(BASE_CAPABILITIES) | ((set(offered) & set(answered)) - set(HOST_CAPABILITIES))
    out: list[str] = []
    for name in list(ALL_CAPABILITIES) + list(offered):
        if name in chosen and name not in out:
            out.append(name)
    return out


class _Process:
    def __init__(self, process: asyncio.subprocess.Process, stderr: Any):
        self.process = process
        self.tail = bytearray()
        self._stderr = stderr
        self.stderr_task = asyncio.get_running_loop().create_task(self._read_stderr())

    async def _read_stderr(self) -> None:
        assert self.process.stderr is not None
        while True:
            chunk = await self.process.stderr.read(1 << 14)
            if not chunk:
                return
            self.tail += chunk
            if len(self.tail) > 8192:
                del self.tail[: len(self.tail) - 8192]
            if self._stderr is not None:
                try:
                    if callable(self._stderr):
                        self._stderr(chunk.decode("utf-8", "replace"))
                    else:
                        self._stderr.write(chunk.decode("utf-8", "replace"))
                except Exception:  # pragma: no cover - a broken sink must not stop the reading
                    pass

    @property
    def exited(self) -> bool:
        return self.process.returncode is not None

    def note(self) -> str:
        text = self.tail.decode("utf-8", "replace").strip()
        return f"; its last diagnostics: {text}" if text else ""

    def status(self) -> str:
        code = self.process.returncode
        if code is None:
            return "is running"
        if code < 0:
            return f"was killed by signal {-code}"
        return f"exited with status {code}"

    async def wait(self, limit: float) -> bool:
        try:
            await asyncio.wait_for(self.process.wait(), limit)
        except (asyncio.TimeoutError, TimeoutError):
            return False
        try:
            await asyncio.wait_for(asyncio.shield(self.stderr_task), 1)
        except (asyncio.TimeoutError, TimeoutError):
            pass
        return True

    def kill(self) -> None:
        if self.process.returncode is None:
            try:
                self.process.kill()
            except ProcessLookupError:
                pass


async def connect(
    runtime: str | os.PathLike[str] | None = None,
    *,
    args: Sequence[str] = (),
    store: str | None = None,
    settings: str | os.PathLike[str] | None = None,
    state_dir: str | os.PathLike[str] | None = None,
    recover: bool = False,
    lease_ms: int | None = None,
    allow_endpoints: Iterable[str] = (),
    allow_endpoint_keys: Mapping[str, str | Iterable[str]] | Iterable[tuple[str, str]] = (),
    allow_key_env: Iterable[str] = (),
    allow_env_from: Iterable[str] = (),
    isolation_claims: str | None = None,
    log: bool = False,
    env: Mapping[str, str] | None = None,
    cwd: str | os.PathLike[str] | None = None,
    stderr: Any = None,
    shutdown_timeout: float = 10.0,
    host: PeerInfo | None = None,
    capabilities: Sequence[str] | None = None,
    controllers: Mapping[str, Any] | None = None,
    tools: Any = None,
    models: Mapping[str, Any] | None = None,
    policies: Mapping[str, Any] | None = None,
    context_builders: Mapping[str, Any] | None = None,
    observers: Mapping[str, Any] | None = None,
    deferred: Mapping[str, Sequence[str]] | None = None,
    logger: Callable[[str], None] | None = None,
    trace: Callable[[str, bytes], None] | None = None,
) -> "Client":
    """Start the runtime and say hello.

    ``runtime`` is the binary (else ``$REINS_RUNTIME``, else ``reins-runtime`` on PATH). The process
    settings (``store``, ``settings``, ``state_dir``, ``recover``, ``lease_ms``, the allowlists,
    ``isolation_claims`` and ``log``) become its arguments (:func:`runtime_args`), followed by ``args``. ``env`` replaces its environment
    (default: this process's). ``stderr`` receives its diagnostics (a callable taking text, or a file);
    the last 8 KiB are kept to describe an exit.

    ``controllers``, ``tools`` (a list or a mapping of tools), ``models`` and ``policies`` are what this
    host serves (section 8.12); ``context_builders`` and ``observers`` (revision 1.4) are served as
    ``context:<name>`` and ``observer:<name>``. ``capabilities`` are offered in hello; by default every
    capability of version 1 narrowed by the served controllers (:func:`served_capabilities`), and the host
    capabilities ``worker_policies``, ``provide`` and ``artifacts``. When ``provide`` is negotiated and something
    served needs it (a controller that declares its capabilities, a model that declares chat features, a context
    builder or an observer), the handshake ends with a ``provide`` of :meth:`Client.provision` (revision 1.4).
    ``deferred`` names served items per kind (``{"tools": ["note"]}``) that are left out of both until
    :meth:`Client.provide` names them. ``trace`` sees every line (``"send"`` or ``"recv"``, the bytes without the
    line feed); ``logger`` gets diagnostics.
    """
    path = find_runtime(runtime)
    handlers = _peer.Handlers.build(controllers, tools, models, policies, context_builders, observers)
    handlers.withhold(deferred)
    argv = runtime_args(
        settings=settings,
        store=store,
        state_dir=state_dir,
        recover=recover,
        lease_ms=lease_ms,
        allow_endpoints=allow_endpoints,
        allow_endpoint_keys=allow_endpoint_keys,
        allow_key_env=allow_key_env,
        allow_env_from=allow_env_from,
        isolation_claims=isolation_claims,
        log=log,
    ) + list(args)
    process = await asyncio.create_subprocess_exec(
        path,
        *argv,
        stdin=asyncio.subprocess.PIPE,
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.PIPE,
        env=dict(env) if env is not None else None,
        cwd=os.fspath(cwd) if cwd is not None else None,
    )
    assert process.stdout is not None and process.stdin is not None
    proc = _Process(process, stderr)
    transport = _peer.StreamTransport(process.stdout, process.stdin)
    client = Client(
        transport,
        handlers,
        proc=proc,
        shutdown_timeout=shutdown_timeout,
        logger=logger,
        trace=trace,
    )
    await client._handshake(host, capabilities, controllers)
    return client


async def attach(
    reader: asyncio.StreamReader,
    writer: asyncio.StreamWriter,
    *,
    shutdown_timeout: float = 1.0,
    host: PeerInfo | None = None,
    capabilities: Sequence[str] | None = None,
    controllers: Mapping[str, Any] | None = None,
    tools: Any = None,
    models: Mapping[str, Any] | None = None,
    policies: Mapping[str, Any] | None = None,
    context_builders: Mapping[str, Any] | None = None,
    observers: Mapping[str, Any] | None = None,
    deferred: Mapping[str, Sequence[str]] | None = None,
    logger: Callable[[str], None] | None = None,
    trace: Callable[[str, bytes], None] | None = None,
) -> "Client":
    """Say hello to a runtime this process did not start, over existing streams (the handlers, ``capabilities``
    and ``deferred`` as for :func:`connect`)."""
    handlers = _peer.Handlers.build(controllers, tools, models, policies, context_builders, observers)
    handlers.withhold(deferred)
    client = Client(
        _peer.StreamTransport(reader, writer),
        handlers,
        proc=None,
        shutdown_timeout=shutdown_timeout,
        logger=logger,
        trace=trace,
    )
    await client._handshake(host, capabilities, controllers)
    return client


async def connect_http(
    url: str,
    token: str,
    *,
    worker: str | None = None,
    host: PeerInfo | None = None,
    capabilities: Sequence[str] | None = None,
    controllers: Mapping[str, Any] | None = None,
    tools: Any = None,
    models: Mapping[str, Any] | None = None,
    policies: Mapping[str, Any] | None = None,
    context_builders: Mapping[str, Any] | None = None,
    observers: Mapping[str, Any] | None = None,
    deferred: Mapping[str, Sequence[str]] | None = None,
    leases: int = 16,
    request_timeout: float = 120.0,
    stream_idle: float = 45.0,
    reconnect_timeout: float = 60.0,
    shutdown_timeout: float = 10.0,
    ssl_context: Any = None,
    logger: Callable[[str], None] | None = None,
) -> "Client":
    """A client of a runtime's HTTP endpoint (protocol section 11), for example ``http://127.0.0.1:8411``
    (plain HTTP only to a loopback address) or ``https://reins.example`` (``ssl_context`` overrides the
    default TLS settings). Every request carries ``token`` as a bearer token; it is never logged and never
    appears in an error.

    The client has every host operation of :func:`connect`'s. Events long-poll, a subscription is an event
    stream reconnected with ``Last-Event-ID`` (section 11.5) with the same bounded queue, a call keeps the
    error codes of a pipe, and an answer outside the protocol raises :class:`reins.TransportError` (the
    outcome is unknown, as for a lost reply). Cancelling the task that awaits a call closes its request.

    There is no hello for hosts over HTTP, so nothing is sent until the first call, unless ``controllers``,
    ``tools``, ``models`` or ``policies`` are served: they are announced as the remote worker ``worker`` (a
    name the token's principal may serve) before this returns, and a loop leases the requests addressed to
    them and answers each with the same handler code as on a pipe (section 11.6). ``leases`` bounds how many
    are handled at once. :meth:`Client.start` then turns a controller of kind ``host`` that this client serves
    into the remote worker's, and adds ``worker`` to the configuration's ``workers`` (kind ``remote``). With
    a ``worker`` it is announced even when nothing is served; ``hello`` holds the runtime's answer.
    ``policies`` are served only when the runtime lists the worker capability ``policies`` (revision 1.4): the
    first announcement lists the capability without them, and a second one lists them once the response lists
    the capability. A run names such a policy ``worker_policy(worker, name)``; :meth:`Client.start` does not
    rewrite a policy of kind ``host``, which the runtime refuses over HTTP. ``context_builders`` and
    ``observers`` (revision 1.4) are served the same way; what needs the worker capability ``provide``
    (controllers' declared capabilities, models' chat features, context builders and observers) is announced
    the same way as policies. ``deferred`` names served items per kind that are announced only once
    :meth:`Client.provide` names them (over HTTP it announces again).

    ``request_timeout`` bounds a request beyond the wait it asks for; ``stream_idle`` is how long an event
    stream may be silent before it is reconnected; ``reconnect_timeout`` is how long a stream keeps trying
    to reconnect; ``shutdown_timeout`` bounds how long :meth:`Client.close` waits for leased handlers.
    """
    handlers = _peer.Handlers.build(controllers, tools, models, policies, context_builders, observers)
    handlers.withhold(deferred)
    serving = any(getattr(handlers, kind) for kind in _peer.KINDS)
    if (serving or worker is not None) and (not isinstance(worker, str) or not _WORKER_NAME.fullmatch(worker)):
        raise ValueError(
            "serving controllers, tools, models, policies, context builders or observers over HTTP needs worker=, "
            f"a remote worker name the token's principal may serve; {worker!r} is not a name"
        )
    if leases < 1:
        raise ValueError("leases must be at least 1")
    endpoint = _http.Endpoint(url, token, request_timeout=request_timeout, ssl_context=ssl_context)
    conn = _http.HttpConnection(endpoint, handlers, log=logger, stream_idle=stream_idle, reconnect_timeout=reconnect_timeout)
    client = Client(None, handlers, proc=None, shutdown_timeout=shutdown_timeout, logger=logger, trace=None, conn=conn)
    if worker is None:
        return client
    offered = list(capabilities) if capabilities is not None else served_capabilities(controllers)
    peer = host or PeerInfo("reins-python", VERSION)
    leaser = _http.Leaser(
        endpoint,
        handlers,
        worker=worker,
        name=peer.name,
        version=peer.version,
        capabilities=offered,
        log=conn.log,
        leases=leases,
    )

    def announced(result: dict[str, Any]) -> None:
        client.hello = HelloResult.from_json(result)
        client.capabilities = negotiate(offered, client.hello.capabilities)

    leaser.on_announce = announced
    conn.worker = worker
    conn.serving = serving
    conn.leaser = leaser
    try:
        await leaser.announce()
    except BaseException as exc:
        await client._terminate(ConnectionClosed("connecting over HTTP failed"), kill=True, quiet=True)
        raise exc from None
    if serving:
        leaser.start()
    return client


#: A protocol Name (common.schema.json#/$defs/Name).
_WORKER_NAME = re.compile(r"[A-Za-z0-9_][A-Za-z0-9_.-]{0,127}")


class Client:
    """A connection to a runtime. Make one with :func:`connect`, :func:`attach` or :func:`connect_http`."""

    def __init__(
        self,
        transport: _peer.Transport | None,
        handlers: _peer.Handlers,
        *,
        proc: _Process | None,
        shutdown_timeout: float,
        logger: Callable[[str], None] | None,
        trace: Callable[[str, bytes], None] | None,
        conn: Any = None,
    ):
        self._proc = proc
        self._shutdown_timeout = shutdown_timeout
        if conn is None:
            assert transport is not None
            conn = _peer.Connection(transport, handlers, role="host", peer="the runtime", trace=trace, log=logger)
            conn.describe = self._describe
        self._conn = conn
        self._described = False
        self._closing: asyncio.Task[None] | None = None
        self.hello: HelloResult | None = None
        self.capabilities: list[str] = []
        #: The host capabilities the hello negotiated (section 3.3); over HTTP every one is in effect.
        self.host_capabilities: list[str] = []
        # The capabilities each controller declared in a provide the runtime took (revision 1.4).
        # Held while what the connection serves changes: before the runtime took a provide, its handlers are in
        # place, but a run that needs them is refused. An Agent holds it while it looks and adds what is missing.
        self._updates = asyncio.Lock()
        self._declared: dict[str, list[str]] = {}

    # -- lifecycle --

    async def _handshake(self, host: PeerInfo | None, capabilities: Sequence[str] | None, controllers: Any) -> None:
        # By default the host also offers the host capabilities worker_policies, provide and artifacts (revision
        # 1.4): its runs may name a worker policy, the handshake can provide what hello cannot carry, and its
        # tools may put artifacts. Given capabilities are offered as they are.
        offered = (
            list(capabilities)
            if capabilities is not None
            else served_capabilities(controllers) + [Capability.WORKER_POLICIES, Capability.PROVIDE, Capability.ARTIFACTS]
        )
        params: dict[str, Any] = {
            "protocol": {"min": PROTOCOL_VERSION, "max": PROTOCOL_VERSION},
            "host": (host or PeerInfo("reins-python", VERSION)).to_json(),
            "capabilities": offered,
        }
        provides = self._conn.handlers.provides()
        if provides:
            params["provides"] = provides
        try:
            result = await self._conn.request("hello", params)
        except BaseException as exc:
            failure = exc
            if self._proc is not None and isinstance(exc, Error):
                # The runtime may have refused to start: wait briefly so its exit can be described.
                await self._proc.wait(2.0)
                failure = await self._describe(exc)
            await self._terminate(failure if isinstance(failure, Error) else ConnectionClosed(str(failure)), kill=True)
            raise failure from None
        hello = HelloResult.from_json(result)
        if hello.protocol != PROTOCOL_VERSION:
            # The runtime chose a version outside the range this host offered (section 3.2): nothing it sends
            # can be read as version 1, so the connection is not used.
            failure = Error(
                Code.UNSUPPORTED_VERSION,
                f"the runtime chose protocol version {hello.protocol}, outside the offered range "
                f"{PROTOCOL_VERSION}..{PROTOCOL_VERSION}",
                data={"received": hello.protocol, "supported": {"min": PROTOCOL_VERSION, "max": PROTOCOL_VERSION}},
            )
            await self._terminate(failure, kill=True)
            raise failure
        self.hello = hello
        self.capabilities = negotiate(offered, self.hello.capabilities)
        self.host_capabilities = [name for name in HOST_CAPABILITIES if name in offered and name in self.hello.capabilities]
        provision = self._conn.handlers.provision()
        if Capability.PROVIDE in self.host_capabilities and not provision.empty():
            # What hello cannot carry (revision 1.4): the controllers' capabilities, the models' chat features,
            # the context builders and the observers, before anything else is sent.
            try:
                await self.provide(provision)
            except BaseException as exc:
                await self._terminate(exc if isinstance(exc, Error) else ConnectionClosed("the handshake provide failed"), kill=True)
                raise

    async def _describe(self, cause: Error) -> Error:
        """cause, with the runtime's exit and its last diagnostics, once."""
        if self._proc is None or self._described:
            return cause
        if not self._proc.exited:
            await self._proc.wait(2.0)
        if not self._proc.exited:
            return cause
        if isinstance(cause, Error) and "(the runtime " in cause.message:
            return cause
        self._described = True
        described = ConnectionClosed(f"{cause.message} (the runtime {self._proc.status()}{self._proc.note()})")
        described.code = cause.code
        described.data = cause.data
        return described

    @property
    def error(self) -> Error | None:
        """Why the connection ended, or None while it is open."""
        return self._conn.error

    @property
    def closed(self) -> bool:
        return self._conn.error is not None

    async def wait_closed(self) -> Error:
        """Wait until the connection ends; return why."""
        await self._conn.closed.wait()
        assert self._conn.error is not None
        return self._conn.error

    def has_capability(self, name: str) -> bool:
        """Whether the capability was negotiated: one of :attr:`capabilities`, or a host capability
        (``remote_workers``, ``worker_policies``, ``provide``, ``artifacts``) that the hello negotiated. Over HTTP
        every host capability is in effect (section 11.4), though ``provide`` and ``put_artifact`` have no HTTP
        request (they fail with ``unsupported_op``)."""
        if name in HOST_CAPABILITIES:
            return isinstance(self._conn, _http.HttpConnection) or name in self.host_capabilities
        return name in self.capabilities

    async def close(self) -> None:
        """Close the runtime's input and wait for it to exit (killing it after the shutdown timeout).
        Raises :class:`Error` when the runtime exited with a failure status or had to be killed."""
        await self._terminate(ConnectionClosed("the connection to the runtime is closed: close was called"), kill=False)

    async def kill(self) -> None:
        """Kill the runtime at once, as a crash would."""
        await self._terminate(ConnectionClosed("the connection to the runtime is closed: kill was called"), kill=True, quiet=True)

    async def __aenter__(self) -> "Client":
        return self

    async def __aexit__(self, exc_type: Any, exc: Any, traceback: Any) -> None:
        try:
            await self.close()
        except Error:
            # An exception already on its way out is the one to report; how the runtime exited is in
            # the error of the failed call (described once).
            if exc_type is None:
                raise

    async def _terminate(self, cause: Error, *, kill: bool, quiet: bool = False) -> None:
        if self._closing is None:
            self._closing = asyncio.get_running_loop().create_task(self._shutdown(cause, kill, quiet))
        await asyncio.shield(self._closing)

    async def _shutdown(self, cause: Error, kill: bool, quiet: bool) -> None:
        self._described = True  # the cause of a deliberate close needs no description
        self._conn.fail(cause)
        if isinstance(self._conn, _http.HttpConnection):
            await self._conn.aclose(self._shutdown_timeout)
            return
        if self._proc is None:
            await self._conn.aclose_io(self._shutdown_timeout)
            await self._conn.wait_handlers(self._shutdown_timeout)
            return
        if kill:
            self._proc.kill()
        exited = await self._proc.wait(self._shutdown_timeout)
        if not exited:
            self._proc.kill()
            await self._proc.wait(5.0)
            await self._conn.aclose_io(1.0)
            raise Error(
                Code.INTERNAL,
                f"the runtime did not exit within {self._shutdown_timeout}s of the end of its input and was killed",
            )
        await self._conn.aclose_io(1.0)
        await self._conn.wait_handlers(self._shutdown_timeout)
        code = self._proc.process.returncode
        if not quiet and not kill and code not in (0, None):
            raise Error(Code.INTERNAL, f"the runtime {self._proc.status()}{self._proc.note()}")

    # -- host operations --

    async def _call(self, op: str, params: Any, subscription: Any = None) -> Any:
        return await self._conn.request(op, params, subscription)

    async def start(
        self,
        task: Task | Mapping[str, Any],
        config: RunConfig | Mapping[str, Any],
        *,
        run: str | None = None,
    ) -> RunSnapshot:
        """Start a run (section 8.3). ``run`` is a host-chosen run ID; a run with that ID that exists
        already fails with ``conflict`` (``data.reason`` ``run_exists``)."""
        params: dict[str, Any] = {
            "task": task.to_json() if isinstance(task, Task) else dict(task),
            "config": config.to_json() if isinstance(config, RunConfig) else dict(config),
        }
        if run is not None:
            params["run"] = run
        return RunSnapshot.from_json(await self._call("start", params))

    async def events(
        self, run: str, after: int = 0, *, limit: int | None = None, wait: float | None = None
    ) -> EventsPage:
        """Read events after the seq ``after`` (section 8.4). ``wait`` seconds long-polls for the first
        event."""
        params: dict[str, Any] = {"run": run, "after": after}
        if limit is not None:
            params["limit"] = limit
        if wait is not None and wait > 0:
            params["wait_ms"] = max(1, int(wait * 1000))
        return EventsPage.from_json(await self._call("events", params))

    async def subscribe(self, run: str, after: int = 0) -> "Subscription":
        """Subscribe to the run's events after ``after`` (section 8.5): an async iterator of events. It ends
        after the run's final event (``ended`` is then true), and raises the error that ended it otherwise
        (the connection closed, or an invalid notification)."""
        subscription = Subscription(self, run, after)
        await self._call("subscribe", {"run": run, "after": after}, subscription)
        return subscription

    async def unsubscribe(self, sub: str) -> None:
        await self._call("unsubscribe", {"sub": sub})

    async def signal(self, run: str, input: Any) -> SignalReceipt:
        """Send a signal (section 8.6)."""
        from ._record import encode

        return SignalReceipt.from_json(await self._call("signal", {"run": run, "input": encode(input)}))

    async def resolve(self, run: str, request: str, response: Response | Mapping[str, Any]) -> ResolveResult:
        """Answer a pending request (section 8.7): :func:`reins.allow`, :func:`reins.deny` or
        :func:`reins.value`."""
        body = response.to_json() if isinstance(response, Response) else dict(response)
        return ResolveResult.from_json(await self._call("resolve", {"run": run, "request": request, "response": body}))

    async def cancel(self, run: str, *, reason: str | None = None) -> RunSnapshot:
        """Cancel the run (section 8.8)."""
        params: dict[str, Any] = {"run": run}
        if reason is not None:
            params["reason"] = reason
        return RunSnapshot.from_json(await self._call("cancel", params))

    async def resume(self, run: str) -> RunSnapshot:
        """Recover a run from the store (section 8.9)."""
        return RunSnapshot.from_json(await self._call("resume", {"run": run}))

    async def result(self, run: str, *, wait: float | None = None) -> RunResult:
        """The run's result (section 8.10); ``wait`` seconds waits for the run to leave ``running``."""
        params: dict[str, Any] = {"run": run}
        if wait is not None and wait > 0:
            params["wait_ms"] = max(1, int(wait * 1000))
        return RunResult.from_json(await self._call("result", params))

    async def provide(self, provision: Provision | None = None, withdrawal: Withdrawal | None = None) -> ProvidedNames:
        """Change what this host serves on its connection (host operation ``provide``, section 8.15, revision
        1.4): ``provision`` adds or replaces items, ``withdrawal`` removes names; the answer is what the connection
        provides afterwards. It needs the host capability ``provide`` (offered by default). The request is checked
        against the protocol schema before it is sent, so an item that is not well-formed fails here with
        ``invalid_message``; nothing to change is ``invalid_message`` too.

        ``provide`` only tells the runtime: the handlers of what it adds must be served by this client
        (``controllers=``, ``context_builders=``, ..., or :meth:`serve`), or the runtime's requests for them are
        answered ``not_found`` or ``unsupported_capability``. :meth:`provision` is what the served handlers need
        beyond ``hello``; :meth:`provision_for` is the provision of some of them.

        Over HTTP there is no ``provide`` (section 11.6): a client that serves as the remote worker ``worker=``
        announces again instead, with the served items that ``provision`` names (each must be served, else
        ``not_found``; the handlers' own descriptions are announced) and without the names of ``withdrawal``, and
        returns what it announces afterwards. Without a worker it fails with ``unsupported_op``."""
        leaser = getattr(self._conn, "leaser", None)
        if leaser is not None:
            provide_params(provision, withdrawal)  # the same checks of the arguments as on a pipe
            return await leaser.update(provision, withdrawal)
        params = provide_params(provision, withdrawal)
        issues = _schema.default().issues(
            _schema.definition("host.schema.json", "ProvideRequest"), {"v": 1, "id": "h0", "op": "provide", "params": params}
        )
        if issues:
            issue = issues[0]
            raise Error(
                Code.INVALID_MESSAGE,
                f"the provide request does not validate: {issue.path or 'the request'}: {issue.reason}",
                data={"path": issue.path},
            )
        result = await self._call("provide", params)
        provides = result.get("provides") if isinstance(result, dict) else None
        if not isinstance(provides, dict):
            raise Error(Code.INVALID_MESSAGE, "the reply to provide has no provides", data={"path": "/result/provides"})
        handlers = self._conn.handlers
        handlers.release(_peer.names_of(provision))
        handlers.withhold(_peer.names_of(withdrawal))
        for item in (provision.controllers if provision is not None else None) or []:
            if item.capabilities is not None:
                self._declared[item.name] = list(item.capabilities)
            else:
                self._declared.pop(item.name, None)
        for name in (withdrawal.controllers if withdrawal is not None else None) or []:
            self._declared.pop(name, None)
        return ProvidedNames.from_json(provides)

    def controller_capabilities(self, name: str) -> list[str]:
        """The capabilities that govern the runs of the controller ``name`` this client serves (section 3.3,
        revision 1.4): once its own capabilities were provided (on a pipe by a ``provide`` the runtime took, over
        HTTP in the announcement the runtime took), the base capabilities and those it declared that the runtime
        listed; otherwise the connection's :attr:`capabilities`."""
        declared: list[str] | None = None
        if isinstance(self._conn, _http.HttpConnection):
            leaser = self._conn.leaser
            for item in ((leaser.announced or {}).get("provides") or {}).get("controllers") or [] if leaser is not None else []:
                if item.get("name") == name and isinstance(item.get("capabilities"), list):
                    declared = list(item["capabilities"])
        else:
            declared = self._declared.get(name)
        if declared is None or self.hello is None:
            return list(self.capabilities)
        chosen = set(BASE_CAPABILITIES) | (set(declared) & set(self.hello.capabilities))
        out: list[str] = []
        for capability in list(ALL_CAPABILITIES) + declared:
            if capability in chosen and capability not in out:
                out.append(capability)
        return out

    def provision(self) -> Provision:
        """What the handlers this client serves need beyond ``hello`` (revision 1.4): the controllers that
        declare their capabilities, the models that declare chat features, the context builders and the
        observers, without the deferred ones. The handshake provides it when ``provide`` is negotiated."""
        return self._conn.handlers.provision()

    def provision_for(self, selection: Mapping[str, Sequence[str]]) -> Provision:
        """The provision of the served items that ``selection`` names per kind (``{"tools": ["note"]}``), as
        ``hello`` and the handshake's ``provide`` would send them together: a controller with its declared
        capabilities, a tool with its spec, a model with its chat features. A name that is not served is
        ``not_found`` (``data.kind`` and ``data.name``)."""
        return self._conn.handlers.provision_for(selection)

    @property
    def can_serve(self) -> bool:
        """Whether :meth:`serve` (and :meth:`provide`) can change what this client serves: on a pipe when the
        host capability ``provide`` was negotiated, over HTTP when the client serves as a remote worker."""
        if isinstance(self._conn, _http.HttpConnection):
            return self._conn.leaser is not None
        return Capability.PROVIDE in self.host_capabilities

    async def serve(
        self,
        *,
        controllers: Mapping[str, Any] | None = None,
        tools: Any = None,
        models: Mapping[str, Any] | None = None,
        policies: Mapping[str, Any] | None = None,
        context_builders: Mapping[str, Any] | None = None,
        observers: Mapping[str, Any] | None = None,
    ) -> ProvidedNames:
        """Serve more items on this connection after it is made and provide them (revision 1.4): the handlers
        are added (an item of the same kind and name is replaced) and :meth:`provide` tells the runtime with
        their :meth:`provision_for`. It needs the host capability ``provide`` on a pipe, or a remote worker over
        HTTP. When the provide fails, the handlers stay served but not provided."""
        async with self._updates:
            return await self._serve(controllers, tools, models, policies, context_builders, observers)

    async def _serve(
        self, controllers: Any, tools: Any, models: Any, policies: Any, context_builders: Any = None, observers: Any = None
    ) -> ProvidedNames:
        """:meth:`serve` for a caller that holds ``_updates``."""
        added = _peer.Handlers.build(controllers, tools, models, policies, context_builders, observers)
        names = {kind: list(getattr(added, kind)) for kind in _peer.KINDS if getattr(added, kind)}
        if not names:
            raise ValueError("serve needs something to serve")
        if isinstance(self._conn, _http.HttpConnection) and getattr(self._conn, "leaser", None) is None:
            raise Error(Code.UNSUPPORTED_OP, "serving over HTTP needs a remote worker: connect with worker=")
        handlers = self._conn.handlers
        handlers.add(added)
        handlers.withhold(names)
        result = await self.provide(handlers.provision_for(names))
        if isinstance(self._conn, _http.HttpConnection) and self._conn.leaser is not None and not self._conn.serving:
            self._conn.serving = True
            self._conn.leaser.start()
        return result

    async def artifact(self, run: str, ref: str, *, offset: int | None = None, limit: int | None = None) -> ArtifactChunk:
        """Read one chunk of an artifact (section 8.11)."""
        params: dict[str, Any] = {"run": run, "ref": ref}
        if offset is not None:
            params["offset"] = offset
        if limit is not None:
            params["limit"] = limit
        return ArtifactChunk.from_json(await self._call("artifact", params))

    async def read_artifact(self, run: str, ref: str) -> tuple[bytes, ArtifactRef]:
        """Read a whole artifact in 1 MiB chunks, checking every chunk's offset and length and the total
        size and digest against the descriptor. A mismatch is ``internal`` with ``data.reason``
        ``artifact_mismatch``."""

        def mismatch(text: str) -> Error:
            return Error(Code.INTERNAL, f"the artifact {ref} {text}", data={"ref": ref, "reason": "artifact_mismatch"})

        content = bytearray()
        offset = 0
        while True:
            chunk = await self.artifact(run, ref, offset=offset, limit=1 << 20)
            try:
                data = chunk.data()
            except ValueError as exc:
                raise Error(Code.INVALID_MESSAGE, f"the artifact content cannot be decoded: {exc}") from None
            if chunk.offset != offset or len(data) != chunk.next - chunk.offset:
                raise mismatch(
                    f"was read at {offset} with {len(data)} bytes of content, but the chunk says it runs from "
                    f"{chunk.offset} to {chunk.next}"
                )
            content += data
            if chunk.eof:
                if len(content) != chunk.artifact.bytes:
                    raise mismatch(f"has {len(content)} bytes; its descriptor says {chunk.artifact.bytes}")
                if chunk.artifact.digest:
                    got = "sha256:" + hashlib.sha256(content).hexdigest()
                    if got != chunk.artifact.digest:
                        raise mismatch(f"has the digest {got}; its descriptor says {chunk.artifact.digest}")
                return bytes(content), chunk.artifact
            if chunk.next <= offset:
                raise Error(Code.INTERNAL, "the artifact read made no progress")
            offset = chunk.next

    async def verified_diff(self, run: str, ref: DiffRef) -> vdiff.VerifiedDiff:
        """Read the verified diff of one of the run's results (a :class:`DiffRef` of ``RunResult.diffs``)
        with :meth:`read_artifact` and parse it (protocol section 5.6). The content must have the reference's
        digest and size when it states them, and a diff that is not empty must lead from the reference's
        base revision to its revision; otherwise ``validation_failed`` with ``data.reason``
        ``digest_mismatch`` or ``bad_format`` and ``data.ref``. Apply it with
        :meth:`~reins.vdiff.VerifiedDiff.apply_to`."""
        content, _ = await self.read_artifact(run, ref.ref)
        return vdiff.from_artifact(content, ref)

    async def wait(self, run: str, timeout: float | None = None) -> RunResult:
        """Wait until the run is no longer ``running`` (final, or awaiting approval or input) and return its
        result. Long-polls with ``result``; with a timeout, raises :class:`TimeoutError` when it passes
        (the run goes on). Near the deadline it asks once more and then sleeps; it never polls in a loop."""
        deadline = None if timeout is None else time.monotonic() + timeout
        while True:
            wait: float | None = _LONG_POLL
            if deadline is not None:
                wait = min(_LONG_POLL, deadline - time.monotonic() - _MARGIN)
                if wait < _SHORTEST_WAIT:
                    wait = None
            result = await self.result(run, wait=wait)
            if result.status != Status.RUNNING:
                return result
            if deadline is not None:
                left = deadline - time.monotonic()
                if wait is None or left < _MARGIN + _SHORTEST_WAIT:
                    # Another long poll would be too short to be worth a request: sleep out the rest.
                    if left > 0:
                        await asyncio.sleep(left)
                    raise TimeoutError(f"the run {run} is still running")


class Subscription:
    """The events of a subscription, as an async iterator. ``cursor`` is the seq of the last durable event
    read; ``dropped`` counts ephemeral events dropped because the reader was slow.

    Memory is bounded (:data:`MAX_QUEUED_EPHEMERAL`, :data:`MAX_QUEUED_EVENTS`, :data:`MAX_QUEUED_BYTES`): a
    reader that falls behind loses ephemeral events only; for durable ones the subscription unsubscribes and
    later subscribes again after the last event it holds (``id`` then changes), so the runtime sends them
    again (section 8.5)."""

    def __init__(self, client: Client, run: str, after: int):
        self._client = client
        self.run = run
        self.after = after
        self.id: str | None = None
        self.cursor = after
        self.dropped = 0
        self.ended = False
        self.error: Error | None = None
        self._queue: collections.deque[tuple[Event, int]] = collections.deque()
        self._durable = 0
        self._bytes = 0
        self._ephemeral_bytes = 0
        #: The seq of the last durable event queued: where a new subscription continues.
        self._resume = after
        #: The runtime's subscription was dropped because the queue was full; the reader subscribes again.
        self._overflowed = False
        self._wake = asyncio.Event()
        self._resubscribe_lock = asyncio.Lock()
        self._finished = False
        self._closed = False

    def _start(self, sub_id: str) -> None:
        # Called as the reply to subscribe is read, before any notification of the new subscription.
        self.id = sub_id
        self._overflowed = False

    def _push(self, event: Event, size: int = 0) -> None:
        if self._finished or self._closed:
            return
        if self._overflowed:
            if event.is_ephemeral:
                self.dropped += 1
            return
        if event.is_ephemeral:
            if len(self._queue) >= MAX_QUEUED_EPHEMERAL or (
                self._ephemeral_bytes and self._ephemeral_bytes + size > MAX_QUEUED_BYTES
            ):
                self.dropped += 1
                return
            self._ephemeral_bytes += size
        elif self._durable and (self._durable >= MAX_QUEUED_EVENTS or self._bytes + size > MAX_QUEUED_BYTES):
            self._overflow()
            return
        else:
            self._durable += 1
            self._bytes += size
            if isinstance(event.seq, int) and event.seq > self._resume:
                self._resume = event.seq
        self._queue.append((event, size))
        self._wake.set()

    def _overflow(self) -> None:
        """Stop the runtime's subscription: what it sends from now on is dropped and sent again later."""
        self._overflowed = True
        if self.id is not None:
            self._client._conn.drop_subscription(self.id, self)
            self._client._conn.unsubscribe_quietly(self.id)

    def _finish(self, error: Error | None, ended: bool) -> None:
        if self._finished:
            return
        self._finished = True
        self.error = error
        self.ended = ended
        self._wake.set()

    def __aiter__(self) -> AsyncIterator[Event]:
        return self

    async def __anext__(self) -> Event:
        while True:
            if self._queue:
                event, size = self._queue.popleft()
                if event.is_ephemeral:
                    self._ephemeral_bytes -= size
                else:
                    self._durable -= 1
                    self._bytes -= size
                    self.cursor = event.seq
                return event
            if self._closed:
                raise StopAsyncIteration
            if self._finished:
                if self.error is not None:
                    raise self.error
                raise StopAsyncIteration
            if self._overflowed:
                # Readers in other tasks wait for the first one's subscribe: one subscription is enough.
                async with self._resubscribe_lock:
                    if self._overflowed and not self._finished and not self._closed:
                        await self._resubscribe()
                continue
            self._wake.clear()
            await self._wake.wait()

    async def _resubscribe(self) -> None:
        """Subscribe again after the last durable event read, once the reader has read every queued one."""
        try:
            await self._client._call("subscribe", {"run": self.run, "after": self._resume}, self)
        except Error as exc:
            if not self._closed:
                self._finish(exc, False)
            return
        if self._closed and self.id is not None:
            # Closed while subscribing again: the new subscription is not wanted.
            self._client._conn.drop_subscription(self.id, self)
            self._client._conn.unsubscribe_quietly(self.id)

    async def close(self) -> None:
        """Unsubscribe and stop the iteration. Events already queued are dropped."""
        if self._closed:
            return
        self._closed = True
        self._queue.clear()
        self._durable = self._bytes = self._ephemeral_bytes = 0
        self._wake.set()
        if not self._finished and not self._overflowed and self.id is not None:
            self._client._conn.drop_subscription(self.id, self)
            self._finished = True
            try:
                await asyncio.wait_for(self._client.unsubscribe(self.id), 5)
            except Error as exc:
                if exc.code != Code.NOT_FOUND and not self._client.closed:
                    raise
            except (asyncio.TimeoutError, TimeoutError):
                pass
        self._finished = True

    async def __aenter__(self) -> "Subscription":
        return self

    async def __aexit__(self, *exc: Any) -> None:
        await self.close()
