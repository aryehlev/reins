"""How the mini runtime reaches a controller.

Both kinds of controller are driven through the same call: the runtime hands over the
text of one decide request line and gets back the bytes of one reply line, which it then
validates. A native decision function never sees the framing, and a worker process sees
nothing else.

* `FunctionController` calls a Python function `decide(input, state, event)` and frames
  what it returns as a decide reply.
* `WorkerController` runs a worker process and speaks JSON Lines over its standard input
  and output, without a `hello` handshake, so only the base capabilities apply.
"""

from __future__ import annotations

import collections
import json
import os
import queue
import shutil
import subprocess
import sys
import threading
import time
from pathlib import Path
from typing import Callable

from .controllers import CannotDecide
from .errors import make_error
from .wire import MAX_LINE_BYTES, PROTOCOL_VERSION, Rejected, encode, is_blank, to_json_value

WORKER_DIR = Path(__file__).resolve().parent / "workers"
WORKER_LANGUAGES = ("python", "typescript", "perl", "jq")

# Variables a worker inherits (protocol section 9); everything else comes from `env`.
_BASELINE_ENVIRONMENT = ("PATH", "HOME", "LANG", "LC_ALL", "TZ", "TMPDIR", "SystemRoot", "PATHEXT", "TEMP", "TMP", "USERPROFILE")
_STDERR_TAIL_BYTES = 4096


class FunctionController:
    """A decision function linked into the host process."""

    def __init__(self, function: Callable) -> None:
        self._function = function

    def exchange(self, line: str, deadline_ms: int) -> bytes:
        request = json.loads(line)
        try:
            decision = self._function(request["input"], request["state"], request["event"])
            try:
                next_state, action = decision
            except (TypeError, ValueError):
                raise TypeError("a decision function returns the pair (next_state, action)") from None
            reply = to_json_value({"v": PROTOCOL_VERSION, "id": request["id"], "state": next_state, "action": action})
            text = encode(reply)
        except CannotDecide as exc:
            text = encode(_error_reply(request["id"], str(exc)))
        except Exception as exc:  # a failing controller answers with an error object, not with silence
            text = encode(_error_reply(request["id"], f"the decision function failed: {type(exc).__name__}: {exc}"))
        return text.encode("utf-8")

    def close(self) -> None:
        pass


def _error_reply(request_id: str, message: str) -> dict:
    return {"v": PROTOCOL_VERSION, "id": request_id, "error": make_error("internal", message)}


class WorkerController:
    """A controller served by a worker process over JSON Lines.

    The process is started when the first request is sent and stopped by `close`, which
    the runtime calls whenever a run waits for the host or ends. A worker keeps no state
    a run depends on, so stopping it between two requests is always allowed.
    """

    def __init__(self, command: list[str], env: dict[str, str] | None = None) -> None:
        self._command = list(command)
        self._env = dict(env or {})
        self._process: subprocess.Popen | None = None
        self._lines: queue.Queue = queue.Queue()
        self._stderr: collections.deque = collections.deque(maxlen=64)
        self._threads: list[threading.Thread] = []

    # ------------------------------------------------------------------ process

    def _environment(self) -> dict[str, str]:
        environment = {name: os.environ[name] for name in _BASELINE_ENVIRONMENT if name in os.environ}
        environment.update(self._env)
        return environment

    def _start(self) -> None:
        try:
            process = subprocess.Popen(
                self._command,
                env=self._environment(),
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
            )
        except OSError as exc:
            raise Rejected(
                "internal", f"the worker could not be started: {exc.strerror or exc}", {"command": self._command[0]}
            ) from None
        self._process = process
        self._lines = queue.Queue()
        self._stderr = collections.deque(maxlen=64)
        self._threads = [
            threading.Thread(target=_read_lines, args=(process.stdout, self._lines), daemon=True),
            threading.Thread(target=_read_diagnostics, args=(process.stderr, self._stderr), daemon=True),
        ]
        for thread in self._threads:
            thread.start()

    def _diagnostics(self) -> str:
        text = b"".join(self._stderr).decode("utf-8", "replace")
        return text[-_STDERR_TAIL_BYTES:].strip()

    def _exited(self, what: str) -> Rejected:
        process = self._process
        data = {}
        if process is not None:
            try:
                data["exit_status"] = process.wait(timeout=2)
            except subprocess.TimeoutExpired:
                pass
            for thread in self._threads[1:]:
                thread.join(timeout=1)
            diagnostics = self._diagnostics()
            if diagnostics:
                data["stderr"] = diagnostics
        return Rejected("internal", what, data)

    # ------------------------------------------------------------------ exchange

    def exchange(self, line: str, deadline_ms: int) -> bytes:
        """Send one request line and return the next line the worker writes.

        Raises `Rejected` when no acceptable line arrives: `deadline_exceeded` after the
        decide deadline, `mismatched_reply` when the worker wrote something nobody asked
        for, `internal` when it is gone.
        """
        expires = time.monotonic() + deadline_ms / 1000
        for attempt in (1, 2):
            if self._process is not None:
                stray, ended = self._waiting_line()
                if stray is not None:
                    raise Rejected(
                        "mismatched_reply",
                        "the worker wrote a line that answers no request in flight",
                        {"line": stray[:200].decode("utf-8", "replace")},
                    )
                if ended:
                    self.close()  # it ended between two requests; a worker may be started again
            if self._process is None:
                self._start()
            try:
                self._process.stdin.write(line.encode("utf-8") + b"\n")
                self._process.stdin.flush()
                break
            except OSError:
                if attempt == 2:
                    raise self._exited("the worker closed its input before the request was written") from None
                self.close()
        while True:
            remaining = expires - time.monotonic()
            if remaining <= 0:
                self._kill()
                raise Rejected(
                    "deadline_exceeded",
                    f"the controller did not reply within {deadline_ms} ms",
                    {"deadline_ms": deadline_ms},
                )
            try:
                reply = self._lines.get(timeout=remaining)
            except queue.Empty:
                continue
            if reply is None:
                self._lines.put(None)
                raise self._exited("the worker exited before it replied")
            if is_blank(reply):
                continue
            return reply

    def _waiting_line(self) -> tuple[bytes | None, bool]:
        """What the worker wrote unasked: `(line, ended)`. Blank lines are skipped."""
        while True:
            try:
                line = self._lines.get_nowait()
            except queue.Empty:
                return None, False
            if line is None:
                self._lines.put(None)
                return None, True
            if not is_blank(line):
                return line, False

    # ------------------------------------------------------------------ shutdown

    def _kill(self) -> None:
        process = self._process
        if process is not None and process.poll() is None:
            process.kill()

    def close(self) -> None:
        """Stop the worker: close its input, give it a moment to exit, then kill it."""
        process, self._process = self._process, None
        if process is None:
            return
        try:
            process.stdin.close()
        except OSError:
            pass
        try:
            process.wait(timeout=2)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()
        for thread in self._threads:
            thread.join(timeout=2)
        for stream in (process.stdout, process.stderr):
            try:
                stream.close()
            except OSError:
                pass
        self._threads = []


def _read_lines(stream, lines: queue.Queue) -> None:
    """Split the worker's output on the line feed byte only; None marks the end."""
    try:
        while True:
            line = stream.readline(MAX_LINE_BYTES + 1)
            if not line:
                break
            lines.put(line)
    except (OSError, ValueError):
        pass
    finally:
        lines.put(None)


def _read_diagnostics(stream, tail: collections.deque) -> None:
    """Drain standard error so the worker never blocks on it. It is never parsed."""
    try:
        while True:
            chunk = stream.read1(1024)
            if not chunk:
                break
            tail.append(chunk)
    except (OSError, ValueError):
        pass


# --------------------------------------------------------------------------- bundled workers


def worker_command(language: str, controller: str = "repair") -> list[str]:
    """The command line of a bundled controller worker serving one reference controller."""
    if language == "python":
        return [sys.executable or "python3", "-I", str(WORKER_DIR / "controller.py"), controller]
    if language == "typescript":
        return ["node", "--experimental-strip-types", str(WORKER_DIR / "controller.ts"), controller]
    if language == "perl":
        return ["perl", str(WORKER_DIR / "controller.pl"), controller]
    if language == "jq":
        program = str(WORKER_DIR / "controller.jq")
        return ["jq", "--unbuffered", "-c", "-R", "--arg", "controller", controller, "-f", program]
    raise ValueError(f"no bundled worker is written in {language!r}; choose one of {', '.join(WORKER_LANGUAGES)}")


def _version(command: list[str]) -> tuple[int, ...] | None:
    try:
        done = subprocess.run(command, capture_output=True, timeout=20, stdin=subprocess.DEVNULL)
    except (OSError, subprocess.TimeoutExpired):
        return None
    if done.returncode != 0:
        return None
    digits = "".join(c if c.isdigit() else " " for c in done.stdout.decode("utf-8", "replace").split("\n")[0]).split()
    return tuple(int(part) for part in digits[:3])


def worker_unavailable(language: str) -> str | None:
    """Return why the bundled worker in `language` cannot run on this machine, else None."""
    if language not in WORKER_LANGUAGES:
        return f"no bundled worker is written in {language!r}"
    if language == "python":
        return None if sys.executable else "this Python has no executable to start a worker with"
    program = {"typescript": "node", "perl": "perl", "jq": "jq"}[language]
    if shutil.which(program) is None:
        return f"{program} is not installed"
    if language == "typescript":
        version = _version(["node", "--version"])
        if version is None or version < (22, 6):
            found = ".".join(map(str, version)) if version else "an unknown version"
            return f"node 22.6 or later is needed to run TypeScript without a build step; found {found}"
    if language == "jq":
        version = _version(["jq", "--version"])
        if version is None or version < (1, 6):
            found = ".".join(map(str, version)) if version else "an unknown version"
            return f"jq 1.6 or later is needed; found {found}"
    if language == "perl":
        try:
            done = subprocess.run(["perl", "-MJSON::PP", "-e", "1"], capture_output=True, timeout=20, stdin=subprocess.DEVNULL)
        except (OSError, subprocess.TimeoutExpired):
            return "perl could not be run"
        if done.returncode != 0:
            return "perl lacks the core module JSON::PP"
    return None
