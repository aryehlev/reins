"""The worker SDK's process handling per platform (WIN-BINDINGS). Each test injects the platform, the ``signal``
module and the Windows modules, so the Windows branches run on Linux. No test makes a foreign call."""

from __future__ import annotations

import asyncio
import os
import signal
from typing import Any

from reins import worker


class FakeSignal:
    """The parts of the ``signal`` module the stop handlers use; it records registrations."""

    SIGINT = 2
    SIGTERM = 15
    SIGBREAK = 21
    SIG_DFL = 0

    def __init__(self, previous: Any = None, refuse: tuple[int, ...] = ()):
        self.handlers: dict[int, Any] = {}
        self.calls: list[tuple[int, Any]] = []
        self.previous = previous
        self.refuse = refuse

    def signal(self, signum: int, handler: Any) -> Any:
        if signum in self.refuse:
            raise ValueError("signal only works in main thread of the main interpreter")
        self.calls.append((signum, handler))
        old = self.handlers.get(signum, self.previous)
        self.handlers[signum] = handler
        return old


def test_windows_stop_handlers_use_signal_signal() -> None:
    async def main() -> None:
        loop = asyncio.get_running_loop()
        stop = asyncio.Event()
        fake = FakeSignal(previous=signal.default_int_handler)
        remove = worker._install_stop_handlers(loop, stop, platform="win32", signal_module=fake)
        assert sorted(fake.handlers) == [FakeSignal.SIGINT, FakeSignal.SIGBREAK]
        # Ctrl-Break arrives as SIGBREAK: the handler sets stop through the loop, from any thread.
        fake.handlers[FakeSignal.SIGBREAK](FakeSignal.SIGBREAK, None)
        await asyncio.wait_for(stop.wait(), 5)
        stop.clear()
        fake.handlers[FakeSignal.SIGINT](FakeSignal.SIGINT, None)
        await asyncio.wait_for(stop.wait(), 5)
        remove()
        # The previous handlers come back.
        assert fake.handlers == {FakeSignal.SIGINT: signal.default_int_handler, FakeSignal.SIGBREAK: signal.default_int_handler}

    asyncio.run(main())


def test_windows_stop_handlers_restore_the_default_and_skip_what_they_cannot_install() -> None:
    async def main() -> None:
        loop = asyncio.get_running_loop()
        fake = FakeSignal(previous=None, refuse=(FakeSignal.SIGINT,))
        remove = worker._install_stop_handlers(loop, asyncio.Event(), platform="win32", signal_module=fake)
        assert list(fake.handlers) == [FakeSignal.SIGBREAK]
        remove()
        # A handler that was not installed from Python (None) is restored as the default.
        assert fake.handlers == {FakeSignal.SIGBREAK: FakeSignal.SIG_DFL}

    asyncio.run(main())


def test_windows_stop_handler_after_the_loop_closed_does_nothing() -> None:
    loop = asyncio.new_event_loop()
    fake = FakeSignal()
    worker._install_stop_handlers(loop, asyncio.Event(), platform="win32", signal_module=fake)
    loop.close()
    fake.handlers[FakeSignal.SIGBREAK](FakeSignal.SIGBREAK, None)  # no RuntimeError


class FakeLoop:
    def __init__(self, unsupported: bool = False):
        self.added: dict[int, Any] = {}
        self.removed: list[int] = []
        self.unsupported = unsupported

    def add_signal_handler(self, signum: int, callback: Any) -> None:
        if self.unsupported:
            raise NotImplementedError
        self.added[signum] = callback

    def remove_signal_handler(self, signum: int) -> bool:
        self.removed.append(signum)
        return True


def test_posix_stop_handlers_use_the_loop() -> None:
    loop = FakeLoop()
    stop = asyncio.Event()
    fake = FakeSignal()
    remove = worker._install_stop_handlers(loop, stop, platform="linux", signal_module=fake)  # type: ignore[arg-type]
    assert sorted(loop.added) == [FakeSignal.SIGINT, FakeSignal.SIGTERM] and fake.calls == []
    loop.added[FakeSignal.SIGTERM]()
    assert stop.is_set()
    remove()
    assert sorted(loop.removed) == [FakeSignal.SIGINT, FakeSignal.SIGTERM]
    # A loop without signal handlers on a platform that is not Windows: nothing is installed, nothing fails.
    quiet = FakeLoop(unsupported=True)
    worker._install_stop_handlers(quiet, stop, platform="darwin", signal_module=fake)()  # type: ignore[arg-type]
    assert quiet.added == {} and quiet.removed == []


def test_posix_stop_handlers_stop_on_a_real_signal() -> None:
    async def main() -> None:
        loop = asyncio.get_running_loop()
        stop = asyncio.Event()
        remove = worker._install_stop_handlers(loop, stop)
        try:
            signal.raise_signal(signal.SIGINT)
            await asyncio.wait_for(stop.wait(), 5)
        finally:
            remove()

    asyncio.run(main())


class FakeOs:
    def __init__(self) -> None:
        self.calls: list[tuple[str, int, int | None]] = []

    def dup(self, fd: int) -> int:
        self.calls.append(("dup", fd, None))
        return 7

    def dup2(self, fd: int, fd2: int) -> int:
        self.calls.append(("dup2", fd, fd2))
        return fd2


class FakeWinapi:
    STD_OUTPUT_HANDLE = -11

    def __init__(self, handle: int):
        self.handle = handle
        self.asked: list[int] = []

    def GetStdHandle(self, which: int) -> int:  # noqa: N802 - the Win32 name
        self.asked.append(which)
        return self.handle


class FakeMsvcrt:
    def __init__(self, handles: dict[int, int]):
        self.handles = handles

    def get_osfhandle(self, fd: int) -> int:
        if fd not in self.handles:
            raise OSError(9, "Bad file descriptor")
        return self.handles[fd]


def test_windows_protect_stdout_checks_the_std_handle() -> None:
    """The binding cannot call SetStdHandle (a foreign call); the C runtime's dup2 sets the handle of a console
    program. The check reads it back and warns when it does not name descriptor 1."""
    logs: list[str] = []
    os_module = FakeOs()
    # The handle follows descriptor 1 after dup2 (python.exe): no warning.
    winapi = FakeWinapi(handle=0x1A4)
    fd = worker._protect_stdout(platform="win32", os_module=os_module, winapi=winapi, msvcrt_module=FakeMsvcrt({1: 0x1A4}), log=logs.append)
    assert fd == 7 and os_module.calls == [("dup", 1, None), ("dup2", 2, 1)]
    assert winapi.asked == [FakeWinapi.STD_OUTPUT_HANDLE] and logs == []
    # It still names the protocol pipe (pythonw.exe, an embedded interpreter): a warning that says what to do.
    worker._protect_stdout(platform="win32", os_module=FakeOs(), winapi=FakeWinapi(handle=0x0C8), msvcrt_module=FakeMsvcrt({1: 0x1A4}), log=logs.append)
    assert len(logs) == 1 and "stdout=subprocess.DEVNULL" in logs[0] and "could not be checked" not in logs[0]
    # It cannot be told (descriptor 1 has no handle): a warning too.
    worker._protect_stdout(platform="win32", os_module=FakeOs(), winapi=FakeWinapi(handle=0x1A4), msvcrt_module=FakeMsvcrt({}), log=logs.append)
    assert len(logs) == 2 and "could not be checked" in logs[1]


def test_posix_protect_stdout_moves_the_descriptor_only() -> None:
    logs: list[str] = []
    os_module = FakeOs()
    winapi = FakeWinapi(handle=1)
    assert worker._protect_stdout(platform="linux", os_module=os_module, winapi=winapi, log=logs.append) == 7
    assert os_module.calls == [("dup", 1, None), ("dup2", 2, 1)] and winapi.asked == [] and logs == []
    # Without the Windows modules the check answers None (cannot be told).
    if os.name != "nt":
        assert worker._std_output_follows_descriptor() is None
