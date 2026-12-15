#!/usr/bin/env python3
"""Replay recorded decide exchanges against any controller worker.

An exchange file (protocol/fixtures/exchanges/README.md) holds request line, reply line,
request line, reply line, and so on. This program starts a worker, writes each request
line to its standard input exactly as recorded, reads one line from its standard output,
and compares that line with the recorded reply as JSON values. A controller that returns
the recorded reply for every request conforms to the reference controller the file records.

    python3 replay.py [--timeout SECONDS] [--restart] [--controller NAME] EXCHANGE... -- COMMAND...

`{controller}` in COMMAND is replaced by the name of the reference controller: the value
of --controller, or else the one the file name starts with (`one-pass` or `repair`).

    python3 replay.py ../../protocol/fixtures/exchanges/*.jsonl -- python3 workers/controller.py {controller}

--restart starts a fresh worker for every request. A controller keeps everything in
`state`, so it must pass that way too.

The exit status is 0 when every reply matched, 1 when one did not, 2 when the program
could not be run as asked. This file needs nothing but the Python standard library and
nothing from the rest of the example, so it can be copied next to a new controller.
"""

from __future__ import annotations

import argparse
import json
import queue
import subprocess
import sys
import threading
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

REFERENCE_CONTROLLERS = ("one-pass", "repair")
PLACEHOLDER = "{controller}"
DEFAULT_TIMEOUT = 30.0


class ReplayError(Exception):
    """The replay could not be carried out as asked: a bad file, a bad command."""


# ----------------------------------------------------------------------------- JSON


def _unique_members(pairs: list[tuple[str, Any]]) -> dict:
    members: dict[str, Any] = {}
    for name, value in pairs:
        if name in members:
            raise ValueError(f"member {name!r} appears twice")
        members[name] = value
    return members


def _no_constants(name: str) -> Any:
    raise ValueError(f"{name} is not a JSON value")


def parse_message(line: bytes) -> dict:
    """Parse one line strictly; raise ValueError unless it is exactly one JSON object."""
    if line.startswith(b"\xef\xbb\xbf"):
        raise ValueError("the line starts with a byte order mark")
    value = json.loads(line.decode("utf-8"), object_pairs_hook=_unique_members, parse_constant=_no_constants)
    if not isinstance(value, dict):
        raise ValueError("the line is not a JSON object")
    return value


def json_equal(left: Any, right: Any) -> bool:
    """Equality of JSON values: numbers compare numerically, and `true` is not `1`."""
    return first_difference(left, right) is None


def first_difference(expected: Any, received: Any, path: str = "") -> str | None:
    """The JSON Pointer of the first place where two JSON values differ, or None."""
    if isinstance(expected, bool) or isinstance(received, bool):
        same = isinstance(expected, bool) and isinstance(received, bool) and expected == received
        return None if same else path
    if isinstance(expected, (int, float)) and isinstance(received, (int, float)):
        return None if expected == received else path
    if isinstance(expected, dict) and isinstance(received, dict):
        for name in expected:
            step = path + "/" + name.replace("~", "~0").replace("/", "~1")
            if name not in received:
                return step
            found = first_difference(expected[name], received[name], step)
            if found is not None:
                return found
        for name in received:
            if name not in expected:
                return path + "/" + name.replace("~", "~0").replace("/", "~1")
        return None
    if isinstance(expected, list) and isinstance(received, list):
        for index, (a, b) in enumerate(zip(expected, received)):
            found = first_difference(a, b, f"{path}/{index}")
            if found is not None:
                return found
        return None if len(expected) == len(received) else f"{path}/{min(len(expected), len(received))}"
    return None if type(expected) is type(received) and expected == received else path


# ----------------------------------------------------------------------------- exchange files


def read_exchange(path: Path) -> list[tuple[bytes, bytes]]:
    """Read an exchange file as `(request line, reply line)` pairs, without line feeds."""
    try:
        content = Path(path).read_bytes()
    except OSError as exc:
        raise ReplayError(f"{path}: {exc.strerror or exc}") from None
    lines = content.split(b"\n")
    if lines and lines[-1] == b"":
        lines.pop()
    if not lines:
        raise ReplayError(f"{path}: the file holds no exchange")
    if len(lines) % 2:
        raise ReplayError(f"{path}: {len(lines)} lines; an exchange file holds request and reply lines in pairs")
    for number, line in enumerate(lines, 1):
        try:
            message = parse_message(line)
        except ValueError as exc:
            raise ReplayError(f"{path}:{number}: not a message: {exc}") from None
        if not isinstance(message.get("id"), str):
            raise ReplayError(f"{path}:{number}: the message has no string id")
    pairs = list(zip(lines[0::2], lines[1::2]))
    for index, (request, reply) in enumerate(pairs):
        if parse_message(request)["id"] != parse_message(reply)["id"]:
            raise ReplayError(f"{path}:{2 * index + 2}: the reply does not carry the id of the request before it")
    return pairs


def controller_of(path: Path) -> str | None:
    """The reference controller an exchange file records, judged by its file name."""
    name = Path(path).name
    for controller in REFERENCE_CONTROLLERS:
        if name == controller + ".jsonl" or name.startswith(controller + "-"):
            return controller
    return None


def fill_command(command: list[str], controller: str | None, path: Path) -> list[str]:
    if not any(PLACEHOLDER in part for part in command):
        return list(command)
    if controller is None:
        raise ReplayError(f"{path}: the file name does not start with a reference controller name; pass --controller")
    return [part.replace(PLACEHOLDER, controller) for part in command]


# ----------------------------------------------------------------------------- the worker


class Worker:
    """A worker process spoken to in JSON Lines over its standard input and output."""

    def __init__(self, command: list[str]) -> None:
        try:
            self._process = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        except OSError as exc:
            raise ReplayError(f"cannot start {command[0]!r}: {exc.strerror or exc}") from None
        self._lines: queue.Queue = queue.Queue()
        self._reader = threading.Thread(target=self._read, daemon=True)
        self._reader.start()

    def _read(self) -> None:
        try:
            for line in iter(self._process.stdout.readline, b""):  # readline splits on LF only
                self._lines.put(line)
        except (OSError, ValueError):
            pass
        finally:
            self._lines.put(None)

    def ask(self, request: bytes, timeout: float) -> bytes | str:
        """Write one request line; return the reply line, or a sentence saying why none came."""
        try:
            self._process.stdin.write(request + b"\n")
            self._process.stdin.flush()
        except OSError:
            return "the worker closed its input"
        expires = time.monotonic() + timeout
        while True:
            try:
                line = self._lines.get(timeout=max(0.0, expires - time.monotonic()))
            except queue.Empty:
                return f"no reply within {timeout:g} s"
            if line is None:
                self._lines.put(None)
                return "the worker exited without a reply"
            if line.strip(b" \t\r\n"):
                return line.rstrip(b"\n")

    def close(self) -> list[bytes]:
        """Stop the worker and return the non-blank lines it wrote that nobody asked for."""
        try:
            self._process.stdin.close()
        except OSError:
            pass
        try:
            self._process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            self._process.kill()
            self._process.wait()
        self._reader.join(timeout=5)
        self._process.stdout.close()
        extra = []
        while True:
            try:
                line = self._lines.get_nowait()
            except queue.Empty:
                break
            if line is not None and line.strip(b" \t\r\n"):
                extra.append(line.rstrip(b"\n"))
        return extra


# ----------------------------------------------------------------------------- replay


@dataclass
class Report:
    """What replaying one exchange file against one worker command found."""

    path: Path
    command: list[str]
    exchanges: int
    matched: int = 0
    problems: list[str] = field(default_factory=list)

    @property
    def ok(self) -> bool:
        return not self.problems and self.matched == self.exchanges


def _text(line: bytes) -> str:
    return line.decode("utf-8", "replace")


def replay_file(
    path: Path | str,
    command: list[str],
    *,
    controller: str | None = None,
    timeout: float = DEFAULT_TIMEOUT,
    restart: bool = False,
) -> Report:
    """Replay one exchange file against the worker started by `command`."""
    path = Path(path)
    pairs = read_exchange(path)
    filled = fill_command(command, controller or controller_of(path), path)
    report = Report(path=path, command=filled, exchanges=len(pairs))
    worker: Worker | None = None
    try:
        for index, (request, recorded) in enumerate(pairs):
            where = f"{path.name}, exchange {index + 1} (id {parse_message(request)['id']})"
            if worker is None:
                worker = Worker(filled)
            reply = worker.ask(request, timeout)
            if isinstance(reply, str):
                report.problems.append(f"{where}: {reply}")
                break  # the worker is gone or stuck; later requests would say nothing new
            try:
                received = parse_message(reply)
            except ValueError as exc:
                report.problems.append(f"{where}: the reply is not a message ({exc})\n  received: {_text(reply)}")
                break  # a line that cannot be read is a fault of the connection
            at = first_difference(parse_message(recorded), received)
            if at is None:
                report.matched += 1
            else:
                report.problems.append(
                    f"{where}: the reply differs at {at or 'the top level'}\n"
                    f"  recorded: {_text(recorded)}\n  received: {_text(reply)}"
                )
            if restart:
                extra = worker.close()
                worker = None
                if extra:
                    report.problems.append(f"{where}: the worker wrote {len(extra)} line(s) nobody asked for")
    finally:
        if worker is not None:
            extra = worker.close()
            if extra and not report.problems:
                report.problems.append(f"{path.name}: the worker wrote {len(extra)} line(s) nobody asked for")
    return report


def main(argv: list[str] | None = None) -> int:
    arguments = list(sys.argv[1:] if argv is None else argv)
    command: list[str] = []
    if "--" in arguments:
        at = arguments.index("--")
        arguments, command = arguments[:at], arguments[at + 1 :]
    parser = argparse.ArgumentParser(
        prog="replay.py",
        usage="replay.py [--timeout SECONDS] [--restart] [--controller NAME] EXCHANGE... -- COMMAND...",
        description="Replay recorded decide exchanges against a controller worker and compare its replies.",
    )
    parser.add_argument("exchanges", nargs="+", metavar="EXCHANGE", help="an exchange file (.jsonl)")
    parser.add_argument("--timeout", type=float, default=DEFAULT_TIMEOUT, help="seconds to wait for each reply (default 30)")
    parser.add_argument("--restart", action="store_true", help="start a fresh worker for every request")
    parser.add_argument("--controller", help="what {controller} in COMMAND stands for, instead of the file name's prefix")
    options = parser.parse_args(arguments)
    if not command:
        parser.error("no worker command: put it after --")
    if options.timeout <= 0:
        parser.error("--timeout must be positive")

    failed = False
    for name in options.exchanges:
        try:
            report = replay_file(name, command, controller=options.controller, timeout=options.timeout, restart=options.restart)
        except ReplayError as exc:
            print(f"replay.py: {exc}", file=sys.stderr)
            return 2
        verdict = "ok  " if report.ok else "FAIL"
        print(f"{verdict} {report.path.name}: {report.matched} of {report.exchanges} replies match")
        for problem in report.problems:
            print(f"     {problem}")
        failed = failed or not report.ok
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
