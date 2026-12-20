"""The worker SDK: serve controllers, tools, models and policies from a worker process that the runtime starts
(a ``workers`` entry of the run configuration) and talks to over standard input and output (protocol
section 13), or from a remote worker that leases its requests from a runtime's HTTP endpoint (section
11.6, :func:`serve_http`)::

    import reins
    from reins import worker

    @reins.tool("parity", description="Compare with the Go package.", effects=[reins.Effect.FS_READ])
    def parity(call, progress):
        progress({"step": "build"})
        return reins.ToolResult({"passed": True}, [reins.Evidence("parity", True)])

    if __name__ == "__main__":
        worker.serve(tools=[parity], name="parity-worker")

The worker answers ``hello`` with what it serves, then serves every ``decide`` and ``invoke`` request
concurrently: coroutine functions on the event loop, plain functions in threads. A ``cancel`` notification
cancels the handler's task (a plain function sees ``call.cancelled`` set); a request's ``deadline_ms`` ends
the handler with ``deadline_exceeded``; deltas (``progress``, ``delta``) stream until the reply. A line
that is not a request is described on standard error and the worker goes on. When standard input ends the
worker cancels what is in flight and returns (see :func:`serve` for handlers that do not stop).

Standard output carries protocol lines only: :func:`serve` moves file descriptor 1 to a private one and
points 1 at standard error, so ``print`` and the output of subprocesses cannot corrupt the protocol.

:func:`serve_http` runs the same handlers as a remote worker: it announces them to the endpoint, leases
the requests addressed to the worker, streams deltas, renews each lease at half its time (a renewal that
fails tells the worker the request was cancelled, which cancels the handler as a ``cancel`` notification
does) and posts the reply. A run configuration names such a worker with ``{"kind": "remote"}``.
"""

from __future__ import annotations

import asyncio
import os
import signal
import sys
from typing import Any, Callable, Mapping, Sequence

from . import _http, _peer
from .aio import _WORKER_NAME, VERSION, served_capabilities
from .errors import Code, Error
from .types import Capability, HelloResult

__all__ = ["serve", "serve_async", "serve_http", "serve_http_async", "URL_ENV", "TOKEN_FILE_ENV", "TOKEN_ENV", "WORKER_ENV"]

#: The environment variable :func:`serve_http` reads the endpoint from when no url is given.
URL_ENV = "REINS_URL"
#: The environment variable that names a file holding the token, when no token is given.
TOKEN_FILE_ENV = "REINS_TOKEN_FILE"
#: The environment variable that holds the token, when neither a token nor a token file is given.
#: :func:`serve_http` removes it from the environment, so that the processes its handlers start do not get it.
TOKEN_ENV = "REINS_TOKEN"
#: The environment variable that names the remote worker, when no worker is given.
WORKER_ENV = "REINS_WORKER"

PROTOCOL_VERSION = 1


def _hello_result(name: str, version: str, capabilities: Sequence[str], handlers: _peer.Handlers) -> Callable[[dict[str, Any]], dict[str, Any]]:
    """The answer to the runtime's hello. A worker that serves policies lists the worker capability ``policies``
    and its policies only when the runtime's hello offered the capability (sections 7.2 and 13, revision 1.4);
    otherwise it does not provide them on this connection, and a policy query is answered
    ``unsupported_capability``."""
    static = [capability for capability in capabilities if capability != Capability.POLICIES]

    def on_hello(message: dict[str, Any]) -> dict[str, Any]:
        offered = message.get("protocol") or {}
        low, high = offered.get("min", 1), offered.get("max", 1)
        if not (isinstance(low, int) and isinstance(high, int) and low <= PROTOCOL_VERSION <= high):
            raise Error(
                Code.UNSUPPORTED_VERSION,
                f"this worker speaks protocol {PROTOCOL_VERSION}, not {low} to {high}",
                data={"received": offered, "supported": {"min": PROTOCOL_VERSION, "max": PROTOCOL_VERSION}},
            )
        runtime_capabilities = message.get("capabilities")
        listed = bool(handlers.policies) and isinstance(runtime_capabilities, list) and Capability.POLICIES in runtime_capabilities
        handlers.policies_listed = listed
        return {
            "protocol": PROTOCOL_VERSION,
            "worker": {"name": name, "version": version},
            "capabilities": static + [Capability.POLICIES] if listed else list(static),
            "provides": handlers.provides(listed),
        }

    return on_hello


async def serve_async(
    *,
    controllers: Mapping[str, Any] | None = None,
    tools: Any = None,
    models: Mapping[str, Any] | None = None,
    policies: Mapping[str, Any] | None = None,
    name: str = "reins-python-worker",
    version: str = VERSION,
    capabilities: Sequence[str] | None = None,
    read_fd: int = 0,
    write_fd: int = 1,
    log: Callable[[str], None] | None = None,
    grace: float = 5.0,
) -> bool:
    """Serve on the file descriptors until read_fd ends. Returns whether every handler stopped within grace
    seconds of the end: coroutine handlers are cancelled (one may ignore its cancellation), plain functions
    see ``call.cancelled`` set and may return, but a thread cannot be stopped."""
    handlers = _peer.Handlers.build(controllers, tools, models, policies)
    if capabilities is None:
        capabilities = served_capabilities(controllers)
    if log is None:

        def log(text: str) -> None:
            print(f"{name}: {text}", file=sys.stderr, flush=True)

    connection = _peer.Connection(
        _peer.FdTransport(read_fd, write_fd),
        handlers,
        role="worker",
        peer="the runtime",
        log=log,
        on_hello=_hello_result(name, version, capabilities, handlers),
    )
    await connection.closed.wait()
    loop = asyncio.get_running_loop()
    began = loop.time()
    returned = await connection.wait_handlers(grace)
    stopped = await _peer.threads_stopped(grace - (loop.time() - began))
    await connection.aclose_io(1.0)
    if not returned:
        log("reins: a handler did not return within the grace after the end of the input; its reply is not sent")
    return returned and stopped


def serve(
    *,
    controllers: Mapping[str, Any] | None = None,
    tools: Any = None,
    models: Mapping[str, Any] | None = None,
    policies: Mapping[str, Any] | None = None,
    name: str = "reins-python-worker",
    version: str = VERSION,
    capabilities: Sequence[str] | None = None,
    grace: float = 5.0,
    protect_stdout: bool = True,
) -> None:
    """Serve controllers (a mapping of names to controllers, :class:`reins.Script` included), tools (a list
    of :class:`reins.Tool`), models (a mapping of provider names to model providers) and policies (a mapping
    of names to policies: an object with ``decide(query)`` or a callable, returning a
    :class:`reins.PolicyDecision`) on standard input and output until standard input ends.

    Policies (revision 1.4) are served only when the runtime negotiates the worker capability ``policies``:
    the worker lists the capability and its policies in its ``hello`` answer only when the runtime's ``hello``
    offered it (protocol sections 7.2 and 13). A policy query is an ``invoke`` of ``policy:<name>``; the
    handler is cancelled at the query's ``deadline_ms`` or when the runtime cancels it, and an error or no
    answer in time counts as deny. A run names such a policy with :func:`reins.worker_policy`.

    ``capabilities`` are those the worker answers in ``hello``; by default every capability of version 1,
    narrowed by the served controllers that declare theirs (a script does). With ``protect_stdout`` the
    protocol gets a private copy of standard output, and file descriptor 1 (``print``, subprocesses) goes to
    standard error.

    It returns once standard input has ended and the handlers have stopped. A handler that is still running
    ``grace`` seconds after the end (a thread, which cannot be stopped, or a coroutine that ignores its
    cancellation) makes the process exit at once with status 0 (``os._exit``), since nothing it computes can
    be delivered any more.
    """
    write_fd = 1
    if protect_stdout:
        sys.stdout.flush()
        write_fd = os.dup(1)
        os.dup2(2, 1)
    loop = asyncio.new_event_loop()
    try:
        finished = loop.run_until_complete(
            serve_async(
                controllers=controllers,
                tools=tools,
                models=models,
                policies=policies,
                name=name,
                version=version,
                capabilities=capabilities,
                write_fd=write_fd,
                grace=grace,
            )
        )
    except BaseException:
        loop.close()
        raise
    if not finished:
        sys.stderr.flush()
        os._exit(0)
    loop.run_until_complete(loop.shutdown_asyncgens())
    loop.run_until_complete(loop.shutdown_default_executor())
    loop.close()
    if protect_stdout:
        os.close(write_fd)


def _http_settings(url: str | None, token: str | None, token_file: str | os.PathLike[str] | None,
                   worker: str | None) -> tuple[str, str, str]:
    url = url or os.environ.get(URL_ENV)
    if not url:
        raise ValueError(f"serve_http needs the endpoint: url= or ${URL_ENV}")
    if token is None:
        path = token_file if token_file is not None else os.environ.get(TOKEN_FILE_ENV)
        if path:
            with open(path, encoding="utf-8") as handle:
                token = handle.read().strip()
        else:
            token = os.environ.get(TOKEN_ENV)
    # The handlers' child processes must not inherit the token: remove it whether or not it was used.
    os.environ.pop(TOKEN_ENV, None)
    if not token:
        raise ValueError(f"serve_http needs a token: token=, token_file=, ${TOKEN_FILE_ENV} or ${TOKEN_ENV}")
    worker = worker or os.environ.get(WORKER_ENV)
    if not worker or not _WORKER_NAME.fullmatch(worker):
        raise ValueError(f"serve_http needs the remote worker's name (worker= or ${WORKER_ENV}); {worker!r} is not a name")
    return url, token, worker


async def serve_http_async(
    url: str | None = None,
    *,
    token: str | None = None,
    token_file: str | os.PathLike[str] | None = None,
    worker: str | None = None,
    controllers: Mapping[str, Any] | None = None,
    tools: Any = None,
    models: Mapping[str, Any] | None = None,
    policies: Mapping[str, Any] | None = None,
    name: str = "reins-python-worker",
    version: str = VERSION,
    capabilities: Sequence[str] | None = None,
    leases: int = 16,
    request_timeout: float = 120.0,
    ssl_context: Any = None,
    log: Callable[[str], None] | None = None,
    ready: Callable[[HelloResult], None] | None = None,
    stop: asyncio.Event | None = None,
    grace: float = 5.0,
) -> bool:
    """Serve controllers, tools, models and policies as the remote worker ``worker`` of the runtime's HTTP
    endpoint ``url`` (protocol section 11.6) until ``stop`` is set (or the task is cancelled).

    The endpoint, token and worker name come from the arguments, else from ``$REINS_URL``, the file named by
    ``token_file`` or ``$REINS_TOKEN_FILE`` (or ``$REINS_TOKEN``) and ``$REINS_WORKER``. The token's
    principal must be allowed to serve the worker (the runtime's ``http.principals.<p>.workers``); the token
    is never logged, and ``$REINS_TOKEN`` is removed from the environment (whether it was used or not), so
    that the processes the handlers start do not inherit it. The worker is announced before anything is leased (``ready`` then gets the runtime's
    answer); an announcement that fails raises. Afterwards a failing endpoint is retried, the announcement is
    repeated when the runtime asks for it (a restart), and at most ``leases`` requests are handled at once.

    Policies (revision 1.4) are announced only when the runtime lists the worker capability ``policies``: the
    first announcement lists the capability without them, and a second one lists them once the response lists
    the capability; the pair is repeated whenever the runtime asks for an announcement. A policy query is a
    leased ``invoke`` of ``policy:<name>``, served as :func:`serve` serves it.

    Returns whether every handler stopped within ``grace`` seconds of the stop, as :func:`serve_async`
    does.
    """
    url, token, worker = _http_settings(url, token, token_file, worker)
    handlers = _peer.Handlers.build(controllers, tools, models, policies)
    if capabilities is None:
        capabilities = served_capabilities(controllers)
    if log is None:

        def log(text: str) -> None:
            print(f"{name}: {text}", file=sys.stderr, flush=True)

    if leases < 1:
        raise ValueError("leases must be at least 1")
    endpoint = _http.Endpoint(url, token, request_timeout=request_timeout, ssl_context=ssl_context)
    leaser = _http.Leaser(
        endpoint,
        handlers,
        worker=worker,
        announcement=_http.announcement(handlers, name=name, version=version, capabilities=list(capabilities)),
        with_policies=_http.announcement(handlers, name=name, version=version, capabilities=list(capabilities), policies=True),
        log=log,
        leases=leases,
    )
    try:
        answer = await leaser.announce()
        if ready is not None:
            ready(HelloResult.from_json(answer))
        leaser.start()
        await (stop or asyncio.Event()).wait()
    finally:
        loop = asyncio.get_running_loop()
        began = loop.time()
        returned = await leaser.stop(grace)
        endpoint.close()
        stopped = await _peer.threads_stopped(grace - (loop.time() - began))
    if not returned:
        log("reins: a handler did not return within the grace after the stop; its reply is not sent")
    return returned and stopped


def serve_http(
    url: str | None = None,
    *,
    token: str | None = None,
    token_file: str | os.PathLike[str] | None = None,
    worker: str | None = None,
    controllers: Mapping[str, Any] | None = None,
    tools: Any = None,
    models: Mapping[str, Any] | None = None,
    policies: Mapping[str, Any] | None = None,
    name: str = "reins-python-worker",
    version: str = VERSION,
    capabilities: Sequence[str] | None = None,
    leases: int = 16,
    ssl_context: Any = None,
    ready: Callable[[HelloResult], None] | None = None,
    grace: float = 5.0,
) -> None:
    """:func:`serve_http_async` on an event loop of its own, until SIGTERM or SIGINT. A handler that is still
    running ``grace`` seconds after the signal makes the process exit at once with status 0, as for
    :func:`serve`."""
    loop = asyncio.new_event_loop()
    stop = asyncio.Event()
    for signum in (signal.SIGTERM, signal.SIGINT):
        try:
            loop.add_signal_handler(signum, stop.set)
        except (NotImplementedError, RuntimeError):  # pragma: no cover - platforms without signal handlers
            pass
    try:
        finished = loop.run_until_complete(
            serve_http_async(
                url,
                token=token,
                token_file=token_file,
                worker=worker,
                controllers=controllers,
                tools=tools,
                models=models,
                policies=policies,
                name=name,
                version=version,
                capabilities=capabilities,
                leases=leases,
                ssl_context=ssl_context,
                ready=ready,
                stop=stop,
                grace=grace,
            )
        )
    except BaseException:
        loop.close()
        raise
    if not finished:
        sys.stderr.flush()
        os._exit(0)
    loop.run_until_complete(loop.shutdown_asyncgens())
    loop.run_until_complete(loop.shutdown_default_executor())
    loop.close()
