"""Test support: a runtime serving HTTP (protocol section 11) on a loopback port, with principals whose tokens
are generated for the test and written to files the settings name (the tokens never appear anywhere else).
"""

from __future__ import annotations

import json
import os
import secrets
import signal
import subprocess
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Sequence


def new_token() -> str:
    """An obviously fake token of the test: 66 characters, random."""
    return "test-token-" + secrets.token_hex(28)


@dataclass
class Principal:
    name: str
    host: bool = False
    workers: Sequence[str] = ()
    act_for_others: bool = False
    process_workers: bool = False
    #: The run scope (protocol section 11.2, revision 1.4): None leaves the setting out (every run), "own"
    #: limits the principal to the runs it started.
    runs: str | None = None


@dataclass
class HttpRuntime:
    """A runtime process with ``--http 127.0.0.1:0``. ``endpoint`` is its URL, ``tokens`` the token of each
    principal. :meth:`restart` starts it again on the same port (after a kill), as a crash and a restart
    would."""

    runtime: str
    dir: Path
    principals: Sequence[Principal]
    http: dict[str, Any] = field(default_factory=dict)
    settings: dict[str, Any] = field(default_factory=dict)
    args: Sequence[str] = ()
    #: The runtime's working directory (default: this process's).
    cwd: str | None = None
    endpoint: str = ""
    tokens: dict[str, str] = field(default_factory=dict)
    _process: subprocess.Popen[bytes] | None = None
    _address: str = ""

    def start(self) -> "HttpRuntime":
        self.dir.mkdir(parents=True, exist_ok=True)
        principals: dict[str, Any] = {}
        for principal in self.principals:
            token = new_token()
            self.tokens[principal.name] = token
            path = self.dir / f"{principal.name}.token"
            path.write_text(token + "\n")
            path.chmod(0o600)
            entry: dict[str, Any] = {"tokens": [{"file": str(path)}]}
            if principal.host:
                entry["host"] = True
            if principal.workers:
                entry["workers"] = list(principal.workers)
            if principal.act_for_others:
                entry["act_for_others"] = True
            if principal.process_workers:
                entry["process_workers"] = True
            if principal.runs is not None:
                entry["runs"] = principal.runs
            principals[principal.name] = entry
        settings = {"http": {"principals": principals, **self.http}, **self.settings}
        path = self.dir / "settings.json"
        path.write_text(json.dumps(settings, indent=2))
        path.chmod(0o600)
        self._launch("127.0.0.1:0", ())
        return self

    @property
    def address_file(self) -> Path:
        return self.dir / "address"

    @property
    def stderr_file(self) -> Path:
        return self.dir / "stderr.log"

    def stderr(self) -> str:
        try:
            return self.stderr_file.read_text(errors="replace")
        except OSError:
            return ""

    def _launch(self, listen: str, extra: Sequence[str]) -> None:
        self.address_file.unlink(missing_ok=True)
        # Windows has no SIGTERM: there the runtime also serves a pipe (--stdio), and stops at its end.
        close_input = os.name == "nt"
        argv = [
            self.runtime,
            "--settings",
            str(self.dir / "settings.json"),
            "--http",
            listen,
            "--http-address-file",
            str(self.address_file),
            *(["--stdio"] if close_input else []),
            *self.args,
            *extra,
        ]
        with open(self.stderr_file, "ab") as stderr:
            self._process = subprocess.Popen(
                argv, stdin=subprocess.PIPE if close_input else subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=stderr, cwd=self.cwd
            )
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline:
            try:
                text = self.address_file.read_text()
            except OSError:
                text = ""
            if text.endswith("\n"):
                self._address = text.strip()
                self.endpoint = "http://" + self._address
                return
            if self._process.poll() is not None:
                raise RuntimeError(f"the runtime exited with {self._process.returncode} before it listened:\n{self.stderr()}")
            time.sleep(0.02)
        self._process.kill()
        self._process.wait()
        raise RuntimeError(f"the runtime did not write its address within 30s:\n{self.stderr()}")

    def kill(self) -> None:
        if self._process is not None and self._process.poll() is None:
            self._process.kill()
            self._process.wait()

    def stop(self) -> int:
        """SIGTERM, or on Windows the end of its input; the exit status (the runtime exits 0)."""
        if self._process is None:
            return 0
        if self._process.poll() is None:
            if self._process.stdin is not None:
                self._process.stdin.close()
            else:
                self._process.send_signal(signal.SIGTERM)
            try:
                self._process.wait(10)
            except subprocess.TimeoutExpired:
                self._process.kill()
                self._process.wait()
                raise RuntimeError("the runtime did not exit within 10s of the request to stop") from None
        return self._process.returncode

    def restart(self, *extra: str) -> None:
        """Kill the runtime and start it again on the same address, with extra arguments."""
        self.kill()
        problem: Exception | None = None
        for _ in range(50):
            try:
                self._launch(self._address, extra)
                return
            except RuntimeError as exc:
                problem = exc
                time.sleep(0.1)
        raise RuntimeError(f"the runtime did not start again: {problem}")

    def close(self) -> None:
        self.kill()

    def token_file(self, principal: str) -> str:
        return str(self.dir / f"{principal}.token")
