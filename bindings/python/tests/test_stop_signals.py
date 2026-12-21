"""The console's stop request ends the runtime and the remote workers of every language cleanly, with status 0:
Ctrl-Break on Windows, where there is no SIGTERM, and SIGINT (what Ctrl-C sends) elsewhere.

Each process gets a process group of its own on Windows, so that the request does not reach the tests.
"""

from __future__ import annotations

import json
import os
import shutil
import signal
import subprocess
import sys
from pathlib import Path
from typing import Any, Iterator

import pytest

from reins import worker

from conformance_runner import _build_go_test_workers
from conftest import TESTS
from http_runtime import HttpRuntime, Principal
from test_mixed import TEXT_TOOL, node_for_typescript

WINDOWS = os.name == "nt"


def spawn(argv: list[str], **options: Any) -> subprocess.Popen[bytes]:
    if WINDOWS:
        options["creationflags"] = subprocess.CREATE_NEW_PROCESS_GROUP  # type: ignore[attr-defined]
    return subprocess.Popen(argv, stdout=subprocess.PIPE, stderr=subprocess.PIPE, **options)


def stop(process: subprocess.Popen[bytes]) -> None:
    """Sends the stop request; the process must end with status 0."""
    process.send_signal(signal.CTRL_BREAK_EVENT if WINDOWS else signal.SIGINT)  # type: ignore[attr-defined]
    try:
        status = process.wait(20)
    except subprocess.TimeoutExpired:
        process.kill()
        raise
    assert process.stderr is not None
    assert status == 0, process.stderr.read().decode(errors="replace")


@pytest.fixture
def server(runtime: str, tmp_path: Path) -> Iterator[HttpRuntime]:
    server = HttpRuntime(runtime, tmp_path, [Principal("workers", workers=["w"])]).start()
    yield server
    server.close()


def test_the_runtime_stops(runtime: str) -> None:
    process = spawn([runtime], stdin=subprocess.PIPE)
    try:
        assert process.stdin is not None and process.stdout is not None
        hello = {"protocol": {"min": 1, "max": 1}, "host": {"name": "test-host", "version": "0.0.1"}, "capabilities": []}
        process.stdin.write(json.dumps({"v": 1, "id": "h1", "op": "hello", "params": hello}).encode() + b"\n")
        process.stdin.flush()
        assert json.loads(process.stdout.readline())["id"] == "h1"
        stop(process)
    finally:
        process.kill()
        process.wait()


@pytest.mark.parametrize("language", ["go", "python", "typescript"])
def test_a_remote_worker_stops(server: HttpRuntime, language: str) -> None:
    if language == "go":
        if shutil.which("go") is None:
            pytest.skip("go is not installed: the Go worker cannot be built")
        directory, problem = _build_go_test_workers()
        assert directory is not None, problem
        argv = [os.path.join(directory, "remote.exe" if WINDOWS else "remote")]
    elif language == "python":
        argv = [sys.executable, str(TESTS / "workers" / "text_tool_worker.py")]
    else:
        argv = [node_for_typescript(), str(TEXT_TOOL)]
    env = {
        **os.environ,
        "PYTHONPATH": str(TESTS.parent / "src"),
        worker.URL_ENV: server.endpoint,
        worker.TOKEN_FILE_ENV: server.token_file("workers"),
        worker.WORKER_ENV: "w",
    }
    process = spawn(argv, env=env, stdin=subprocess.DEVNULL)
    try:
        assert process.stdout is not None
        assert process.stdout.readline().rstrip() == b"ready"
        stop(process)
    finally:
        process.kill()
        process.wait()
