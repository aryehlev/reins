"""Test support: the runtime binary, a tracer that validates every line the binding sends, and helpers.

The runtime is ``$REINS_RUNTIME`` when set (it must exist); otherwise the tests build it once with
``cargo build -p reins-runtime --bin reins-runtime`` in the repository and use
``target/debug/reins-runtime``; without cargo they use that file if it exists. Tests that need the runtime
are skipped only when none of these is available.
"""

from __future__ import annotations

import asyncio
import contextlib
import os
import shutil
import subprocess
import sys
import threading
from pathlib import Path
from typing import Any, AsyncIterator, Awaitable, Callable

import pytest

ROOT = Path(__file__).resolve().parents[3]
PROTOCOL = ROOT / "protocol"
TESTS = Path(__file__).resolve().parent

sys.path.insert(0, str(TESTS.parent / "src"))

from reins import _json, _schema  # noqa: E402

_runtime: str | None = None
_runtime_problem: str | None = None
_lock = threading.Lock()


def _locate_runtime() -> None:
    global _runtime, _runtime_problem
    explicit = os.environ.get("REINS_RUNTIME")
    if explicit:
        if not Path(explicit).is_file():
            raise RuntimeError(f"REINS_RUNTIME={explicit} does not exist")
        _runtime = explicit
        return
    binary = ROOT / "target" / "debug" / ("reins-runtime.exe" if os.name == "nt" else "reins-runtime")
    cargo = shutil.which("cargo")
    if cargo is not None:
        build = subprocess.run(
            [cargo, "build", "--quiet", "-p", "reins-runtime", "--bin", "reins-runtime"],
            cwd=ROOT,
            capture_output=True,
            text=True,
        )
        if build.returncode != 0:
            raise RuntimeError(f"building reins-runtime failed:\n{build.stderr}")
    if binary.is_file():
        _runtime = str(binary)
    else:
        _runtime_problem = "no REINS_RUNTIME, no cargo and no target/debug/reins-runtime"


def runtime_path() -> str:
    """The runtime binary; skips the test when there is none."""
    with _lock:
        if _runtime is None and _runtime_problem is None:
            _locate_runtime()
    if _runtime is None:
        pytest.skip(_runtime_problem or "no runtime")
    return _runtime


@pytest.fixture
def runtime() -> str:
    return runtime_path()


_HOST_REQUESTS = {
    "hello": "HostHelloRequest",
    "start": "StartRequest",
    "events": "EventsRequest",
    "subscribe": "SubscribeRequest",
    "unsubscribe": "UnsubscribeRequest",
    "signal": "SignalRequest",
    "resolve": "ResolveRequest",
    "cancel": "CancelRequest",
    "resume": "ResumeRequest",
    "result": "ResultRequest",
    "artifact": "ArtifactRequest",
    "provide": "ProvideRequest",
    "put_artifact": "PutArtifactRequest",
}


def validate_outbound(line: bytes, worker: bool = False) -> None:
    """Check a line a host (or a worker) sent against the schemas."""
    message = _json.parse_line(line)
    if "op" in message:
        definition = _schema.definition("host.schema.json", _HOST_REQUESTS[message["op"]])
    elif "error" in message:
        definition = _schema.definition("common.schema.json", "ErrorReply")
    elif "action" in message:
        definition = _schema.definition("controller.schema.json", "DecideReply")
    elif "value" in message:
        definition = _schema.definition("adapter.schema.json", "InvokeReply")
    elif "delta" in message:
        definition = _schema.definition("adapter.schema.json", "InvokeDelta")
    elif worker and "result" in message:
        definition = _schema.definition("adapter.schema.json", "WorkerHelloReply")
    else:
        raise AssertionError(f"an outbound message of no known class: {line!r}")
    _schema.default().check(definition, message)


class Tracer:
    """Records the transcript and every outbound line that does not validate."""

    def __init__(self, allow_invalid: tuple[str, ...] = ()):
        self.lines: list[str] = []
        self.bad: list[str] = []
        self.allow_invalid = allow_invalid
        self._lock = threading.Lock()

    def __call__(self, direction: str, line: bytes) -> None:
        with self._lock:
            self.lines.append(f"{direction} {line.decode('utf-8', 'replace')}")
            if direction != "send":
                return
            try:
                validate_outbound(line)
            except Exception as exc:  # noqa: BLE001 - every failure is a finding
                text = line.decode("utf-8", "replace")
                if not any(fragment in text for fragment in self.allow_invalid):
                    self.bad.append(f"{exc}: {text}")

    def check(self) -> None:
        assert not self.bad, "the binding sent lines that do not validate:\n" + "\n".join(self.bad)

    def received(self, fragment: str) -> list[str]:
        with self._lock:
            return [line for line in self.lines if line.startswith("recv ") and fragment in line]

    def sent(self, fragment: str) -> list[str]:
        with self._lock:
            return [line for line in self.lines if line.startswith("send ") and fragment in line]


@pytest.fixture
def tracer() -> Tracer:
    return Tracer()


#: The exit status of a worker that serves over HTTP after ``Popen.terminate``: Windows has no SIGTERM, and the
#: process ends at once with status 1.
TERMINATED = 1 if os.name == "nt" else 0

#: What an error says of a runtime ended by ``os.kill(pid, 9)``: Windows makes the number its exit status.
KILLED = "exited with status 9" if os.name == "nt" else "was killed by signal 9"


if sys.version_info >= (3, 11):
    time_limit = asyncio.timeout
else:

    @contextlib.asynccontextmanager
    async def time_limit(seconds: float) -> AsyncIterator[None]:
        """``asyncio.timeout`` for Python 3.10: the body is cancelled after that long and TimeoutError raised."""
        task = asyncio.current_task()
        assert task is not None
        expired = False

        def expire() -> None:
            nonlocal expired
            expired = True
            task.cancel()

        timer = asyncio.get_running_loop().call_later(seconds, expire)
        try:
            yield
        except asyncio.CancelledError:
            if expired:
                raise TimeoutError from None
            raise
        finally:
            timer.cancel()


def run(coroutine: Awaitable[Any], timeout: float = 60) -> Any:
    """Run a coroutine to completion with a timeout."""

    async def main() -> Any:
        # In this task (asyncio.wait_for uses another one before Python 3.12): tests look at the tasks left.
        async with time_limit(timeout):
            return await coroutine

    return asyncio.run(main())


def lines_of(path: Path) -> list[str]:
    return path.read_text().rstrip("\n").split("\n")


Logger = Callable[[str], None]
