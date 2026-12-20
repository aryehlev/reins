"""A thin synchronous wrapper of :mod:`reins.aio`, for scripts.

The wrapper runs the asyncio client on an event loop in a background thread. Every method blocks until the
call returns; ``timeout`` (seconds) abandons the wait, as cancelling an asyncio task does: the run is not
affected. Served handlers run on that loop (coroutine functions) or in threads (plain functions).

A blocking call cannot be made where an event loop runs: it would stop that loop until the call returns,
and on the wrapper's own loop (from a coroutine handler it serves) it would never return. Every method
raises :class:`RuntimeError` there instead; use :mod:`reins.aio`. Plain-function handlers run in threads
of their own and may use the wrapper.
"""

from __future__ import annotations

import asyncio
import concurrent.futures
import threading
from typing import Any, Coroutine, Iterator, Mapping, TypeVar

from . import aio
from .config import RunConfig
from .errors import Error
from .events import Event, EventsPage
from .types import (
    ArtifactChunk,
    ArtifactRef,
    DiffRef,
    HelloResult,
    ResolveResult,
    Response,
    RunResult,
    RunSnapshot,
    SignalReceipt,
    Task,
)
from .vdiff import VerifiedDiff

__all__ = ["Client", "Subscription"]

T = TypeVar("T")


def _refuse_running_loop(loop: asyncio.AbstractEventLoop | None = None) -> None:
    """Raise RuntimeError when the calling thread runs an event loop, which a blocking call would stop."""
    try:
        running = asyncio.get_running_loop()
    except RuntimeError:
        return
    if loop is not None and running is loop:
        raise RuntimeError(
            "reins.Client was called from its own event loop (a coroutine handler it serves): the call would "
            "never return; await the reins.aio client (Client.aio) instead"
        )
    raise RuntimeError(
        "reins.Client cannot be used where an event loop is running: a blocking call would stop that loop; "
        "use reins.aio instead"
    )


def _capped(wait: float | None, timeout: float | None) -> float | None:
    """A long poll's wait, shortened so that the answer can arrive before the call's timeout (over HTTP a
    wait the caller abandoned would otherwise hold one of the principal's waiting requests)."""
    if wait is None or timeout is None:
        return wait
    left = timeout - 0.05
    return min(wait, left) if left > 0.001 else None


class _Loop:
    def __init__(self) -> None:
        self.loop = asyncio.new_event_loop()
        self.thread = threading.Thread(target=self._main, name="reins-loop", daemon=True)
        self.thread.start()

    def _main(self) -> None:
        asyncio.set_event_loop(self.loop)
        self.loop.run_forever()

    def run(self, coroutine: Coroutine[Any, Any, T], timeout: float | None = None) -> T:
        try:
            _refuse_running_loop(self.loop)
            if self.loop.is_closed():
                raise RuntimeError("the reins.Client is closed")
        except RuntimeError:
            coroutine.close()
            raise
        future = asyncio.run_coroutine_threadsafe(coroutine, self.loop)
        try:
            return future.result(timeout)
        except concurrent.futures.TimeoutError:
            future.cancel()
            raise TimeoutError("the call did not return in time; the wait was abandoned") from None
        except BaseException:
            future.cancel()
            raise

    def stop(self) -> None:
        if self.loop.is_closed():
            return
        _refuse_running_loop(self.loop)

        async def drain() -> None:
            tasks = [task for task in asyncio.all_tasks() if task is not asyncio.current_task()]
            for task in tasks:
                task.cancel()
            await asyncio.gather(*tasks, return_exceptions=True)

        try:
            asyncio.run_coroutine_threadsafe(drain(), self.loop).result(5)
        except (concurrent.futures.TimeoutError, RuntimeError):
            pass
        self.loop.call_soon_threadsafe(self.loop.stop)
        self.thread.join(5)
        if not self.thread.is_alive():
            self.loop.close()


class Client:
    """A blocking connection to a runtime it starts. Takes the arguments of :func:`reins.aio.connect`.
    :meth:`connect_http` makes one for a runtime's HTTP endpoint instead."""

    def __init__(self, runtime: Any = None, **options: Any):
        _refuse_running_loop()
        self._loop = _Loop()
        try:
            self._client: aio.Client = self._loop.run(aio.connect(runtime, **options))
        except BaseException:
            self._loop.stop()
            raise

    @classmethod
    def connect_http(cls, url: str, token: str, **options: Any) -> "Client":
        """A blocking client of a runtime's HTTP endpoint. Takes the arguments of
        :func:`reins.aio.connect_http`; :meth:`close` stops the leases of what it serves and closes its
        requests (the runtime goes on)."""
        _refuse_running_loop()
        self = cls.__new__(cls)
        self._loop = _Loop()
        try:
            self._client = self._loop.run(aio.connect_http(url, token, **options))
        except BaseException:
            self._loop.stop()
            raise
        return self

    @property
    def aio(self) -> aio.Client:
        """The asyncio client underneath."""
        return self._client

    @property
    def hello(self) -> HelloResult | None:
        return self._client.hello

    @property
    def capabilities(self) -> list[str]:
        return list(self._client.capabilities)

    @property
    def error(self) -> Error | None:
        return self._client.error

    def has_capability(self, name: str) -> bool:
        return self._client.has_capability(name)

    def start(
        self,
        task: Task | Mapping[str, Any],
        config: RunConfig | Mapping[str, Any],
        *,
        run: str | None = None,
        timeout: float | None = None,
    ) -> RunSnapshot:
        return self._loop.run(self._client.start(task, config, run=run), timeout)

    def events(
        self,
        run: str,
        after: int = 0,
        *,
        limit: int | None = None,
        wait: float | None = None,
        timeout: float | None = None,
    ) -> EventsPage:
        return self._loop.run(self._client.events(run, after, limit=limit, wait=_capped(wait, timeout)), timeout)

    def subscribe(self, run: str, after: int = 0, *, timeout: float | None = None) -> "Subscription":
        return Subscription(self, self._loop.run(self._client.subscribe(run, after), timeout))

    def unsubscribe(self, sub: str, *, timeout: float | None = None) -> None:
        self._loop.run(self._client.unsubscribe(sub), timeout)

    def signal(self, run: str, input: Any, *, timeout: float | None = None) -> SignalReceipt:
        return self._loop.run(self._client.signal(run, input), timeout)

    def resolve(
        self, run: str, request: str, response: Response | Mapping[str, Any], *, timeout: float | None = None
    ) -> ResolveResult:
        return self._loop.run(self._client.resolve(run, request, response), timeout)

    def cancel(self, run: str, *, reason: str | None = None, timeout: float | None = None) -> RunSnapshot:
        return self._loop.run(self._client.cancel(run, reason=reason), timeout)

    def resume(self, run: str, *, timeout: float | None = None) -> RunSnapshot:
        return self._loop.run(self._client.resume(run), timeout)

    def result(self, run: str, *, wait: float | None = None, timeout: float | None = None) -> RunResult:
        return self._loop.run(self._client.result(run, wait=_capped(wait, timeout)), timeout)

    def artifact(
        self, run: str, ref: str, *, offset: int | None = None, limit: int | None = None, timeout: float | None = None
    ) -> ArtifactChunk:
        return self._loop.run(self._client.artifact(run, ref, offset=offset, limit=limit), timeout)

    def read_artifact(self, run: str, ref: str, *, timeout: float | None = None) -> tuple[bytes, ArtifactRef]:
        return self._loop.run(self._client.read_artifact(run, ref), timeout)

    def verified_diff(self, run: str, ref: DiffRef, *, timeout: float | None = None) -> VerifiedDiff:
        """The verified diff of one of the run's results (protocol section 5.6); see
        :meth:`reins.aio.Client.verified_diff`."""
        return self._loop.run(self._client.verified_diff(run, ref), timeout)

    def wait(self, run: str, timeout: float | None = None) -> RunResult:
        """Wait until the run is no longer running; :class:`TimeoutError` after timeout seconds."""
        return self._loop.run(self._client.wait(run, timeout))

    def close(self) -> None:
        """Close the runtime's input, wait for it to exit and stop the background loop (over HTTP: close the
        client's requests and stop the background loop)."""
        if self._loop.loop.is_closed():
            return
        _refuse_running_loop(self._loop.loop)
        try:
            self._loop.run(self._client.close())
        finally:
            self._loop.stop()

    def kill(self) -> None:
        if self._loop.loop.is_closed():
            return
        _refuse_running_loop(self._loop.loop)
        try:
            self._loop.run(self._client.kill())
        finally:
            self._loop.stop()

    def __enter__(self) -> "Client":
        return self

    def __exit__(self, exc_type: Any, exc: Any, traceback: Any) -> None:
        try:
            self.close()
        except Error:
            if exc_type is None:
                raise


class Subscription:
    """A subscription as a blocking iterator of events."""

    def __init__(self, client: Client, subscription: aio.Subscription):
        self._client = client
        self._subscription = subscription

    @property
    def id(self) -> str | None:
        return self._subscription.id

    @property
    def cursor(self) -> int:
        return self._subscription.cursor

    @property
    def dropped(self) -> int:
        return self._subscription.dropped

    @property
    def ended(self) -> bool:
        return self._subscription.ended

    @property
    def error(self) -> Error | None:
        return self._subscription.error

    def __iter__(self) -> Iterator[Event]:
        return self

    def __next__(self) -> Event:
        try:
            return self._client._loop.run(self._subscription.__anext__())
        except StopAsyncIteration:
            raise StopIteration from None

    def next(self, timeout: float | None = None) -> Event:
        """The next event; StopIteration at the end; TimeoutError after timeout seconds."""
        try:
            return self._client._loop.run(self._subscription.__anext__(), timeout)
        except StopAsyncIteration:
            raise StopIteration from None

    def close(self) -> None:
        self._client._loop.run(self._subscription.close())

    def __enter__(self) -> "Subscription":
        return self

    def __exit__(self, *exc: Any) -> None:
        self.close()
