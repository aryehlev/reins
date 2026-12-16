"""The worker SDK: serve controllers, tools and models from a worker process that the runtime starts (a
``workers`` entry of the run configuration) and talks to over standard input and output (protocol
section 13)::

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
"""

from __future__ import annotations

import asyncio
import os
import sys
from typing import Any, Callable, Mapping, Sequence

from . import _peer
from .aio import VERSION, served_capabilities
from .errors import Code, Error

__all__ = ["serve", "serve_async"]

PROTOCOL_VERSION = 1


def _hello_result(name: str, version: str, capabilities: Sequence[str], handlers: _peer.Handlers) -> Callable[[dict[str, Any]], dict[str, Any]]:
    def on_hello(message: dict[str, Any]) -> dict[str, Any]:
        offered = message.get("protocol") or {}
        low, high = offered.get("min", 1), offered.get("max", 1)
        if not (isinstance(low, int) and isinstance(high, int) and low <= PROTOCOL_VERSION <= high):
            raise Error(
                Code.UNSUPPORTED_VERSION,
                f"this worker speaks protocol {PROTOCOL_VERSION}, not {low} to {high}",
                data={"received": offered, "supported": {"min": PROTOCOL_VERSION, "max": PROTOCOL_VERSION}},
            )
        return {
            "protocol": PROTOCOL_VERSION,
            "worker": {"name": name, "version": version},
            "capabilities": list(capabilities),
            "provides": handlers.provides(),
        }

    return on_hello


async def serve_async(
    *,
    controllers: Mapping[str, Any] | None = None,
    tools: Any = None,
    models: Mapping[str, Any] | None = None,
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
    handlers = _peer.Handlers.build(controllers, tools, models, None)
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
    name: str = "reins-python-worker",
    version: str = VERSION,
    capabilities: Sequence[str] | None = None,
    grace: float = 5.0,
    protect_stdout: bool = True,
) -> None:
    """Serve controllers (a mapping of names to controllers, :class:`reins.Script` included), tools (a list
    of :class:`reins.Tool`) and models (a mapping of provider names to model providers) on standard input
    and output until standard input ends.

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
